//! Ghostscript/PostScript-style VM (default engine for `/FunctionType 4`
//! fallback evaluation).
//!
//! The legacy tree interpreter (`PostScriptMode::Interp`) is deprecated and
//! only compiled when the non-default `interp` feature is enabled (otherwise
//! the old evaluator is fully stripped).  Execution consumes the shared,
//! binary-encodable [`crate::ps_ir::PsProgram`] IR; the same IR is consumed by
//! the wasm JIT.  The VM keeps explicit operand/execution/dictionary/save
//! stacks, a host state slot `G`, page-boundary checkpoints, and control/debug
//! registers.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use super::interp::PsToken;
use crate::interp::{image_xobject_data, DefaultColorSpaces};
use crate::ps_ir::{self, Inst, InstKind, OpCode, PsProgram, SourceSpan, TokenSpan};
use torcular_display::{Bpc, ImageRasterizer};
use torcular_syntax::lopdf::{
    Dictionary as LopdfDictionary, Object as LopdfObject, Stream as LopdfStream,
    StringFormat as LopdfStringFormat,
};

mod annotations;
mod color_metadata;
mod output;
mod pdf;
pub mod pdf_resources;
pub use color_metadata::{
    VmIccProfile, VmImageMetadata, VmPageMetadata, VmShadingMetadata, VmShadingSource,
};
pub use output::{display_list_from_page_content, layout_page_from_page_content};
use pdf_resources::{
    decode_image_request, resolve_inline_color_space, CcittParams, ImageDecodeRequest,
    ImageMaskSpec, MaskStencilSpec, PdfColorSpace, SoftMaskSpec,
};
#[cfg(test)]
mod file_tests;
mod snapshot;
pub use pdf::{
    compile_pdf_content, compile_pdf_content_with_fonts, compile_pdf_content_with_resources,
    lower_pdf_content_to_ps, lower_pdf_content_with_fonts, lower_pdf_content_with_resources,
    pdf_page_content, pdf_page_content_with_rasterizer,
};
pub use snapshot::{JitPageState, PageContent, PageSnapshot, PageTarget, ProgramDigest};

/// Execution mode for the VM.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VmMode {
    /// Strict PostScript-like VM.
    #[default]
    PostScript,
    /// Compatibility mode for PDF `/FunctionType 4` programs: numeric
    /// underflow/type errors read as zero, unknown names are ignored, and
    /// `and`/`or`/`bitshift`/`not` keep the legacy boolean result.
    Type4,
}

/// Result of one `run` call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunOutcome {
    /// The execution stack ran out.
    Completed,
    /// A `showpage` operator was executed and stopped at the page boundary.
    PageBoundary,
    /// A host breakpoint was reached before the instruction executed.
    Breakpoint,
}

/// Result of one single-step call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepOutcome {
    Executed,
    PageBoundary,
    Completed,
    /// A watched context/host register changed during the step.
    Breakpoint,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VmError {
    StackUnderflow(String),
    TypeMismatch(String),
    Undefined(String),
    Unsupported(String),
    InvalidAccess(String),
    UndefinedFilename(String),
    RangeError(String),
    IoError(String),
    RestoreMismatch,
    ExitOutsideLoop,
    LimitExceeded,
}

impl fmt::Display for VmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StackUnderflow(op) => write!(f, "vm stack underflow in {op}"),
            Self::TypeMismatch(op) => write!(f, "vm type mismatch in {op}"),
            Self::Undefined(name) => write!(f, "vm undefined name {name:?}"),
            Self::Unsupported(message) => write!(f, "vm unsupported: {message}"),
            Self::InvalidAccess(message) => write!(f, "vm invalidaccess: {message}"),
            Self::UndefinedFilename(name) => write!(f, "vm undefinedfilename: {name:?}"),
            Self::RangeError(op) => write!(f, "vm rangecheck in {op}"),
            Self::IoError(message) => write!(f, "vm ioerror: {message}"),
            Self::RestoreMismatch => f.write_str("vm restore without matching save"),
            Self::ExitOutsideLoop => f.write_str("vm exit outside loop"),
            Self::LimitExceeded => f.write_str("vm execution limit exceeded"),
        }
    }
}

impl std::error::Error for VmError {}

/// Control registers exposed to the host/debugger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlRegister {
    /// Maximum instructions per `run` (0 = unlimited).
    StepLimit,
    /// Enables step/stack/opcode debug counters.
    DebugEnabled,
    /// Sampling period in instructions (0 = off; requires DebugEnabled).
    SamplePeriod,
    /// Pending numeric host commands (read-only count).
    HostCommandCount,
    /// Numeric device flags bitfield (read/write).
    DeviceFlags,
}

/// Read-only debug registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DebugRegister {
    Steps,
    StackDepth,
    StackPeak,
    ExecutionDepth,
    DictDepth,
    DictBindings,
    PagesEmitted,
    LastOpcode,
    DictionaryLookups,
    ProceduresEntered,
    Errors,
    CurrentProc,
    CurrentPc,
    TraceCount,
    SampleCount,
    BreakpointHits,
}

/// Page-rendering context register names.  These registers are part of the
/// VM execution context, travel with checkpoints/page snapshots, and give a
/// page renderer a compact fixed-size place for state that is needed to resume
/// a page without serializing an opaque host blob.  Hosts may still use
/// [`Vm::read_context`]/[`Vm::write_context`] for the named slots below.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum ContextRegister {
    /// Zero-based page number being rendered.
    PageIndex = 0,
    PageWidth,
    PageHeight,
    DeviceWidth,
    DeviceHeight,
    DeviceScale,
    OriginX,
    OriginY,
    MatrixA,
    MatrixB,
    MatrixC,
    MatrixD,
    MatrixE,
    MatrixF,
    LineWidth,
    MiterLimit,
    DashPhase,
    FillAlpha,
    StrokeAlpha,
    FillRed,
    FillGreen,
    FillBlue,
    StrokeRed,
    StrokeGreen,
    StrokeBlue,
}

/// Number of context registers in the fixed bank.
pub const CONTEXT_REGISTER_COUNT: usize = 25;

impl ContextRegister {
    /// All registers in serialization order.
    pub const ALL: [Self; CONTEXT_REGISTER_COUNT] = [
        Self::PageIndex,
        Self::PageWidth,
        Self::PageHeight,
        Self::DeviceWidth,
        Self::DeviceHeight,
        Self::DeviceScale,
        Self::OriginX,
        Self::OriginY,
        Self::MatrixA,
        Self::MatrixB,
        Self::MatrixC,
        Self::MatrixD,
        Self::MatrixE,
        Self::MatrixF,
        Self::LineWidth,
        Self::MiterLimit,
        Self::DashPhase,
        Self::FillAlpha,
        Self::StrokeAlpha,
        Self::FillRed,
        Self::FillGreen,
        Self::FillBlue,
        Self::StrokeRed,
        Self::StrokeGreen,
        Self::StrokeBlue,
    ];

    #[must_use]
    pub const fn index(self) -> usize {
        self as usize
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::PageIndex => "page_index",
            Self::PageWidth => "page_width",
            Self::PageHeight => "page_height",
            Self::DeviceWidth => "device_width",
            Self::DeviceHeight => "device_height",
            Self::DeviceScale => "device_scale",
            Self::OriginX => "origin_x",
            Self::OriginY => "origin_y",
            Self::MatrixA => "matrix_a",
            Self::MatrixB => "matrix_b",
            Self::MatrixC => "matrix_c",
            Self::MatrixD => "matrix_d",
            Self::MatrixE => "matrix_e",
            Self::MatrixF => "matrix_f",
            Self::LineWidth => "line_width",
            Self::MiterLimit => "miter_limit",
            Self::DashPhase => "dash_phase",
            Self::FillAlpha => "fill_alpha",
            Self::StrokeAlpha => "stroke_alpha",
            Self::FillRed => "fill_red",
            Self::FillGreen => "fill_green",
            Self::FillBlue => "fill_blue",
            Self::StrokeRed => "stroke_red",
            Self::StrokeGreen => "stroke_green",
            Self::StrokeBlue => "stroke_blue",
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|register| register.name() == name)
    }
}

/// Fixed-size page-rendering context register bank.  A presence mask lets
/// snapshots omit untouched registers, so a resumed page pays only for the
/// context it actually uses.
#[derive(Clone, Debug, PartialEq)]
pub struct ContextRegisters {
    values: [f32; CONTEXT_REGISTER_COUNT],
    present: u32,
}

impl Default for ContextRegisters {
    fn default() -> Self {
        let mut values = [0.0; CONTEXT_REGISTER_COUNT];
        // An unwritten CTM is the identity matrix, matching a fresh page.
        values[ContextRegister::MatrixA.index()] = 1.0;
        values[ContextRegister::MatrixD.index()] = 1.0;
        Self { values, present: 0 }
    }
}

impl ContextRegisters {
    #[must_use]
    pub fn read(&self, register: ContextRegister) -> f32 {
        self.values[register.index()]
    }

    pub fn write(&mut self, register: ContextRegister, value: f32) {
        self.values[register.index()] = value;
        self.present |= 1u32 << register.index();
    }

    #[must_use]
    pub fn is_set(&self, register: ContextRegister) -> bool {
        self.present & (1u32 << register.index()) != 0
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Bitmask of slots written at least once.
    #[must_use]
    pub fn present_mask(&self) -> u32 {
        self.present
    }

    /// Iterates set registers in enum/serialization order.
    pub fn iter_set(&self) -> impl Iterator<Item = (ContextRegister, f32)> + '_ {
        ContextRegister::ALL
            .into_iter()
            .filter(|register| self.is_set(*register))
            .map(|register| (register, self.read(register)))
    }

    fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
    }

    fn encode(&self, out: &mut Vec<u8>) {
        put_var_u32(out, self.present);
        for (_, value) in self.iter_set() {
            put_u32(out, value.to_bits());
        }
    }

    fn decode(reader: &mut CpReader<'_>) -> Result<Self, CheckpointError> {
        let present = reader.var_u32()?;
        let allowed = (1u32 << CONTEXT_REGISTER_COUNT) - 1;
        if present & !allowed != 0 {
            return Err(CheckpointError(
                "context register mask has unknown bits".to_string(),
            ));
        }
        let mut registers = Self {
            values: Self::default().values,
            present,
        };
        for register in ContextRegister::ALL {
            if registers.is_set(register) {
                registers.values[register.index()] = f32::from_bits(reader.u32()?);
            }
        }
        Ok(registers)
    }
}

/// Numeric host/device register names.  These slots hold page-rendering state
/// that is not part of the small page/device [`ContextRegister`] bank.  Hosts
/// interact through numeric values only; no host struct or trait is required.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum HostRegister {
    LineCap = 0,
    LineJoin,
    DashCount,
    Dash0,
    Dash1,
    Dash2,
    Dash3,
    Dash4,
    Dash5,
    Dash6,
    Dash7,
    FillColorSpace,
    StrokeColorSpace,
    TextFont,
    TextSize,
    TextLeading,
    TextRise,
    TextRenderMode,
    TextCharSpacing,
    TextWordSpacing,
    TextHorizontalScale,
    TextMatrixA,
    TextMatrixB,
    TextMatrixC,
    TextMatrixD,
    TextMatrixE,
    TextMatrixF,
    PathX,
    PathY,
    PathStartX,
    PathStartY,
    PathSubpathCount,
    ClipX,
    ClipY,
    ClipWidth,
    ClipHeight,
    BlendMode,
    SoftMask,
    Overprint,
    Flatness,
    StrokeAdjust,
    PageRotation,
    DeviceDpi,
    PageBoxX,
    PageBoxY,
    PageBoxWidth,
    PageBoxHeight,
    OutputIntent,
    FillCyan,
    FillMagenta,
    FillYellow,
    FillBlack,
    StrokeCyan,
    StrokeMagenta,
    StrokeYellow,
    StrokeBlack,
    /// ICC profile id for the current fill colour space (0 = device space).
    FillProfile,
    /// ICC profile id for the current stroke colour space (0 = device space).
    StrokeProfile,
    /// Rendering intent index from `ri` or ExtGState `/RI` (0 = perceptual).
    RenderIntent,
    /// Black point compensation state: 0 = default, 1 = off, 2 = on.
    BlackPoint,
}

/// Number of slots in the numeric host/device register bank.
pub const HOST_REGISTER_COUNT: usize = 60;

/// Numeric colour-space codes stored in `fill_color_space`/`stroke_color_space`
/// (matching PDF device-space component counts).
pub const COLOR_SPACE_GRAY: f32 = 1.0;
pub const COLOR_SPACE_RGB: f32 = 3.0;
pub const COLOR_SPACE_CMYK: f32 = 4.0;

/// Maps a PDF `/BM` blend-mode name to the numeric code stored in
/// [`HostRegister::BlendMode`].  Codes follow `torcular_display::BlendMode`.
#[must_use]
pub fn blend_mode_code(name: &[u8]) -> f32 {
    torcular_display::BlendMode::from_pdf_name(name) as u8 as f32
}

/// Encodes a black-point-compensation policy into the numeric host register:
/// 0 = engine default, 1 = explicitly off, 2 = explicitly on.
#[must_use]
pub fn black_point_code(value: Option<bool>) -> f32 {
    match value {
        None => 0.0,
        Some(false) => 1.0,
        Some(true) => 2.0,
    }
}

/// Decodes a black-point-compensation host register.
#[must_use]
pub fn black_point_from_code(value: f32) -> Option<bool> {
    match value.round() as i32 {
        1 => Some(false),
        2 => Some(true),
        _ => None,
    }
}

impl HostRegister {
    pub const ALL: [Self; HOST_REGISTER_COUNT] = [
        Self::LineCap,
        Self::LineJoin,
        Self::DashCount,
        Self::Dash0,
        Self::Dash1,
        Self::Dash2,
        Self::Dash3,
        Self::Dash4,
        Self::Dash5,
        Self::Dash6,
        Self::Dash7,
        Self::FillColorSpace,
        Self::StrokeColorSpace,
        Self::TextFont,
        Self::TextSize,
        Self::TextLeading,
        Self::TextRise,
        Self::TextRenderMode,
        Self::TextCharSpacing,
        Self::TextWordSpacing,
        Self::TextHorizontalScale,
        Self::TextMatrixA,
        Self::TextMatrixB,
        Self::TextMatrixC,
        Self::TextMatrixD,
        Self::TextMatrixE,
        Self::TextMatrixF,
        Self::PathX,
        Self::PathY,
        Self::PathStartX,
        Self::PathStartY,
        Self::PathSubpathCount,
        Self::ClipX,
        Self::ClipY,
        Self::ClipWidth,
        Self::ClipHeight,
        Self::BlendMode,
        Self::SoftMask,
        Self::Overprint,
        Self::Flatness,
        Self::StrokeAdjust,
        Self::PageRotation,
        Self::DeviceDpi,
        Self::PageBoxX,
        Self::PageBoxY,
        Self::PageBoxWidth,
        Self::PageBoxHeight,
        Self::OutputIntent,
        Self::FillCyan,
        Self::FillMagenta,
        Self::FillYellow,
        Self::FillBlack,
        Self::StrokeCyan,
        Self::StrokeMagenta,
        Self::StrokeYellow,
        Self::StrokeBlack,
        Self::FillProfile,
        Self::StrokeProfile,
        Self::RenderIntent,
        Self::BlackPoint,
    ];

    #[must_use]
    pub const fn index(self) -> usize {
        self as usize
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::LineCap => "line_cap",
            Self::LineJoin => "line_join",
            Self::DashCount => "dash_count",
            Self::Dash0 => "dash_0",
            Self::Dash1 => "dash_1",
            Self::Dash2 => "dash_2",
            Self::Dash3 => "dash_3",
            Self::Dash4 => "dash_4",
            Self::Dash5 => "dash_5",
            Self::Dash6 => "dash_6",
            Self::Dash7 => "dash_7",
            Self::FillColorSpace => "fill_color_space",
            Self::StrokeColorSpace => "stroke_color_space",
            Self::TextFont => "text_font",
            Self::TextSize => "text_size",
            Self::TextLeading => "text_leading",
            Self::TextRise => "text_rise",
            Self::TextRenderMode => "text_render_mode",
            Self::TextCharSpacing => "text_char_spacing",
            Self::TextWordSpacing => "text_word_spacing",
            Self::TextHorizontalScale => "text_horizontal_scale",
            Self::TextMatrixA => "text_matrix_a",
            Self::TextMatrixB => "text_matrix_b",
            Self::TextMatrixC => "text_matrix_c",
            Self::TextMatrixD => "text_matrix_d",
            Self::TextMatrixE => "text_matrix_e",
            Self::TextMatrixF => "text_matrix_f",
            Self::PathX => "path_x",
            Self::PathY => "path_y",
            Self::PathStartX => "path_start_x",
            Self::PathStartY => "path_start_y",
            Self::PathSubpathCount => "path_subpath_count",
            Self::ClipX => "clip_x",
            Self::ClipY => "clip_y",
            Self::ClipWidth => "clip_width",
            Self::ClipHeight => "clip_height",
            Self::BlendMode => "blend_mode",
            Self::SoftMask => "soft_mask",
            Self::Overprint => "overprint",
            Self::Flatness => "flatness",
            Self::StrokeAdjust => "stroke_adjust",
            Self::PageRotation => "page_rotation",
            Self::DeviceDpi => "device_dpi",
            Self::PageBoxX => "page_box_x",
            Self::PageBoxY => "page_box_y",
            Self::PageBoxWidth => "page_box_width",
            Self::PageBoxHeight => "page_box_height",
            Self::OutputIntent => "output_intent",
            Self::FillCyan => "fill_cyan",
            Self::FillMagenta => "fill_magenta",
            Self::FillYellow => "fill_yellow",
            Self::FillBlack => "fill_black",
            Self::StrokeCyan => "stroke_cyan",
            Self::StrokeMagenta => "stroke_magenta",
            Self::StrokeYellow => "stroke_yellow",
            Self::StrokeBlack => "stroke_black",
            Self::FillProfile => "fill_profile",
            Self::StrokeProfile => "stroke_profile",
            Self::RenderIntent => "render_intent",
            Self::BlackPoint => "black_point",
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|register| register.name() == name)
    }
}

/// Fixed-size numeric host/device register bank with a presence mask.  Only
/// written slots are serialized, matching [`ContextRegisters`].
#[derive(Clone, Debug, PartialEq)]
pub struct HostRegisters {
    values: [f32; HOST_REGISTER_COUNT],
    present: u64,
}

impl Default for HostRegisters {
    fn default() -> Self {
        Self {
            values: [0.0; HOST_REGISTER_COUNT],
            present: 0,
        }
    }
}

impl HostRegisters {
    #[must_use]
    pub fn read(&self, register: HostRegister) -> f32 {
        self.values[register.index()]
    }

    pub fn write(&mut self, register: HostRegister, value: f32) {
        self.values[register.index()] = value;
        self.present |= 1u64 << register.index();
    }

    #[must_use]
    pub fn is_set(&self, register: HostRegister) -> bool {
        self.present & (1u64 << register.index()) != 0
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    #[must_use]
    pub fn present_mask(&self) -> u64 {
        self.present
    }

    pub fn iter_set(&self) -> impl Iterator<Item = (HostRegister, f32)> + '_ {
        HostRegister::ALL
            .into_iter()
            .filter(|register| self.is_set(*register))
            .map(|register| (register, self.read(register)))
    }

    fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
    }

    fn encode(&self, out: &mut Vec<u8>) {
        put_var_u64(out, self.present);
        for (_, value) in self.iter_set() {
            put_u32(out, value.to_bits());
        }
    }

    fn decode(reader: &mut CpReader<'_>) -> Result<Self, CheckpointError> {
        let present = reader.var_u64()?;
        let allowed = if HOST_REGISTER_COUNT == 64 {
            u64::MAX
        } else {
            (1u64 << HOST_REGISTER_COUNT) - 1
        };
        if present & !allowed != 0 {
            return Err(CheckpointError(
                "host register mask has unknown bits".to_string(),
            ));
        }
        let mut registers = Self {
            values: [0.0; HOST_REGISTER_COUNT],
            present,
        };
        for register in HostRegister::ALL {
            if registers.is_set(register) {
                registers.values[register.index()] = f32::from_bits(reader.u32()?);
            }
        }
        Ok(registers)
    }
}

/// Numeric opcode IDs for the host-command protocol.  Values are part of the
/// serialized command stream; append new opcodes at the end.
#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HostCommandOpcode {
    MoveTo = 0,
    LineTo,
    CurveTo,
    ClosePath,
    Rect,
    NewPath,
    Fill,
    Eofill,
    Stroke,
    Clip,
    BeginText,
    EndText,
    ShowText,
    ShowImage,
    SetFont,
    SetTextMatrix,
    SetPageDevice,
    ShowPage,
    Concat,
    Eoclip,
    SaveState,
    RestoreState,
    SetFillColorSpace,
    SetStrokeColorSpace,
    SetFillColor,
    SetStrokeColor,
    SetLineWidth,
    SetLineCap,
    SetLineJoin,
    SetMiterLimit,
    SetDash,
    SetFlat,
    SetStrokeAdjust,
    SetOverprint,
    ShowShading,
    SetFillShading,
    SetStrokeShading,
    ShowTextWide,
    SetFillPattern,
    SetStrokePattern,
    SetSoftMask,
    ClearSoftMask,
    FillStroke,
    EofillStroke,
    BeginGroup,
    EndGroup,
}

impl HostCommandOpcode {
    pub const ALL: [Self; 46] = [
        Self::MoveTo,
        Self::LineTo,
        Self::CurveTo,
        Self::ClosePath,
        Self::Rect,
        Self::NewPath,
        Self::Fill,
        Self::Eofill,
        Self::Stroke,
        Self::Clip,
        Self::BeginText,
        Self::EndText,
        Self::ShowText,
        Self::ShowImage,
        Self::SetFont,
        Self::SetTextMatrix,
        Self::SetPageDevice,
        Self::ShowPage,
        Self::Concat,
        Self::Eoclip,
        Self::SaveState,
        Self::RestoreState,
        Self::SetFillColorSpace,
        Self::SetStrokeColorSpace,
        Self::SetFillColor,
        Self::SetStrokeColor,
        Self::SetLineWidth,
        Self::SetLineCap,
        Self::SetLineJoin,
        Self::SetMiterLimit,
        Self::SetDash,
        Self::SetFlat,
        Self::SetStrokeAdjust,
        Self::SetOverprint,
        Self::ShowShading,
        Self::SetFillShading,
        Self::SetStrokeShading,
        Self::ShowTextWide,
        Self::SetFillPattern,
        Self::SetStrokePattern,
        Self::SetSoftMask,
        Self::ClearSoftMask,
        Self::FillStroke,
        Self::EofillStroke,
        Self::BeginGroup,
        Self::EndGroup,
    ];

    pub fn from_u16(value: u16) -> Option<Self> {
        Some(match value {
            0 => Self::MoveTo,
            1 => Self::LineTo,
            2 => Self::CurveTo,
            3 => Self::ClosePath,
            4 => Self::Rect,
            5 => Self::NewPath,
            6 => Self::Fill,
            7 => Self::Eofill,
            8 => Self::Stroke,
            9 => Self::Clip,
            10 => Self::BeginText,
            11 => Self::EndText,
            12 => Self::ShowText,
            13 => Self::ShowImage,
            14 => Self::SetFont,
            15 => Self::SetTextMatrix,
            16 => Self::SetPageDevice,
            17 => Self::ShowPage,
            18 => Self::Concat,
            19 => Self::Eoclip,
            20 => Self::SaveState,
            21 => Self::RestoreState,
            22 => Self::SetFillColorSpace,
            23 => Self::SetStrokeColorSpace,
            24 => Self::SetFillColor,
            25 => Self::SetStrokeColor,
            26 => Self::SetLineWidth,
            27 => Self::SetLineCap,
            28 => Self::SetLineJoin,
            29 => Self::SetMiterLimit,
            30 => Self::SetDash,
            31 => Self::SetFlat,
            32 => Self::SetStrokeAdjust,
            33 => Self::SetOverprint,
            34 => Self::ShowShading,
            35 => Self::SetFillShading,
            36 => Self::SetStrokeShading,
            37 => Self::ShowTextWide,
            38 => Self::SetFillPattern,
            39 => Self::SetStrokePattern,
            40 => Self::SetSoftMask,
            41 => Self::ClearSoftMask,
            42 => Self::FillStroke,
            43 => Self::EofillStroke,
            44 => Self::BeginGroup,
            45 => Self::EndGroup,
            _ => return None,
        })
    }
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::MoveTo => "moveto",
            Self::LineTo => "lineto",
            Self::CurveTo => "curveto",
            Self::ClosePath => "closepath",
            Self::Rect => "rect",
            Self::NewPath => "newpath",
            Self::Fill => "fill",
            Self::Eofill => "eofill",
            Self::Stroke => "stroke",
            Self::Clip => "clip",
            Self::BeginText => "begin_text",
            Self::EndText => "end_text",
            Self::ShowText => "show_text",
            Self::ShowImage => "show_image",
            Self::SetFont => "set_font",
            Self::SetTextMatrix => "set_text_matrix",
            Self::SetPageDevice => "set_page_device",
            Self::ShowPage => "showpage",
            Self::Concat => "concat",
            Self::Eoclip => "eoclip",
            Self::SaveState => "save_state",
            Self::RestoreState => "restore_state",
            Self::SetFillColorSpace => "set_fill_color_space",
            Self::SetStrokeColorSpace => "set_stroke_color_space",
            Self::SetFillColor => "set_fill_color",
            Self::SetStrokeColor => "set_stroke_color",
            Self::SetLineWidth => "set_line_width",
            Self::SetLineCap => "set_line_cap",
            Self::SetLineJoin => "set_line_join",
            Self::SetMiterLimit => "set_miter_limit",
            Self::SetDash => "set_dash",
            Self::SetFlat => "set_flat",
            Self::SetStrokeAdjust => "set_stroke_adjust",
            Self::SetOverprint => "set_overprint",
            Self::ShowShading => "show_shading",
            Self::SetFillShading => "set_fill_shading",
            Self::SetStrokeShading => "set_stroke_shading",
            Self::ShowTextWide => "show_text_wide",
            Self::SetFillPattern => "set_fill_pattern",
            Self::SetStrokePattern => "set_stroke_pattern",
            Self::SetSoftMask => "set_soft_mask",
            Self::ClearSoftMask => "clear_soft_mask",
            Self::FillStroke => "fill_stroke",
            Self::EofillStroke => "eofill_stroke",
            Self::BeginGroup => "begin_group",
            Self::EndGroup => "end_group",
        }
    }
}

/// Numeric command slots carried by a host command.  Unused trailing slots are
/// zero.
pub const HOST_COMMAND_ARGS: usize = 8;

/// One numeric host command (opcode + fixed argument slots).  The VM emits a
/// bounded queue of these instead of calling host code; the host drains and
/// interprets them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HostCommand {
    pub opcode: u16,
    pub args: [f32; HOST_COMMAND_ARGS],
}

impl HostCommand {
    #[must_use]
    pub fn new(opcode: HostCommandOpcode, args: &[f32]) -> Self {
        let mut slots = [0.0; HOST_COMMAND_ARGS];
        for (index, value) in args.iter().take(HOST_COMMAND_ARGS).enumerate() {
            slots[index] = *value;
        }
        Self {
            opcode: opcode as u16,
            args: slots,
        }
    }

    #[must_use]
    pub fn from_raw(opcode: u16, args: [f32; HOST_COMMAND_ARGS]) -> Self {
        Self { opcode, args }
    }

    #[must_use]
    pub fn opcode_name(&self) -> Option<&'static str> {
        HostCommandOpcode::from_u16(self.opcode).map(HostCommandOpcode::name)
    }
}

/// Maximum queued host commands before the VM reports a limit error.
pub const HOST_COMMAND_LIMIT: usize = 65_536;

/// Maximum retained execution-trace entries (fixed ring buffer, no hot-path
/// allocation).
pub const TRACE_CAPACITY: usize = 64;
pub const SAMPLE_CAPACITY: usize = 128;
const OPCODE_COUNT: usize = 153;

/// One entry of the optional execution trace ring.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TraceFrame {
    pub step: u64,
    pub proc: u32,
    pub pc: u32,
    pub opcode: u8,
    pub stack_depth: u16,
}

/// Captured last unhandled/stopped error location.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VmErrorReport {
    pub error: VmError,
    pub proc: u32,
    pub pc: u32,
    pub step: u64,
    pub stack_depth: u32,
    pub execution_depth: u32,
    pub source: Option<crate::ps_ir::SourceSpan>,
}

/// Debug counters; updated only while `DebugEnabled` is set except for the
/// cheap step count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DebugRegisters {
    pub steps: u64,
    pub stack_peak: u32,
    pub dictionary_lookups: u64,
    pub procedures_entered: u64,
    pub showpages: u64,
    pub errors: u64,
    pub last_opcode: u8,
    pub opcode_counts: [u64; OPCODE_COUNT],
    pub trace: [TraceFrame; TRACE_CAPACITY],
    pub trace_next: usize,
    pub trace_total: u64,
    pub current_proc: u32,
    pub current_pc: u32,
    pub last_error: Option<VmErrorReport>,
    pub samples: [TraceFrame; SAMPLE_CAPACITY],
    pub sample_next: usize,
    pub sample_total: u64,
    pub breakpoint_hits: u64,
}

impl Default for DebugRegisters {
    fn default() -> Self {
        Self {
            steps: 0,
            stack_peak: 0,
            dictionary_lookups: 0,
            procedures_entered: 0,
            showpages: 0,
            errors: 0,
            last_opcode: 0,
            opcode_counts: [0; OPCODE_COUNT],
            trace: [TraceFrame::default(); TRACE_CAPACITY],
            trace_next: 0,
            trace_total: 0,
            current_proc: 0,
            current_pc: 0,
            last_error: None,
            samples: [TraceFrame::default(); SAMPLE_CAPACITY],
            sample_next: 0,
            sample_total: 0,
            breakpoint_hits: 0,
        }
    }
}

/// A dictionary handle.  PostScript dictionaries are mutable reference objects,
/// so cloning a `Value::Dict` shares the same map; checkpoints/save snapshots
/// use [`PsDict::snapshot`] to detach the map.
#[derive(Clone, Debug)]
pub struct PsDict(Arc<RefCell<BTreeMap<String, Value>>>, usize);

impl Default for PsDict {
    fn default() -> Self {
        Self(Arc::new(RefCell::new(BTreeMap::new())), 0)
    }
}

impl PartialEq for PsDict {
    fn eq(&self, other: &Self) -> bool {
        *self.0.borrow() == *other.0.borrow()
    }
}

impl PsDict {
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self(Arc::new(RefCell::new(BTreeMap::new())), capacity)
    }

    #[must_use]
    pub fn capacity(&self) -> usize {
        self.1
    }

    pub fn len(&self) -> usize {
        self.0.borrow().len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.borrow().is_empty()
    }

    pub fn get(&self, key: &str) -> Option<Value> {
        self.0.borrow().get(key).cloned()
    }

    pub fn insert(&mut self, key: String, value: Value) {
        self.0.borrow_mut().insert(key, value);
    }

    pub fn remove(&mut self, key: &str) -> Option<Value> {
        self.0.borrow_mut().remove(key)
    }

    /// Deep snapshot for a checkpoint/save frame: mutable value containers
    /// inside the map are copied so later mutations do not change the snapshot.
    pub fn snapshot(&self) -> Self {
        let copy = self
            .0
            .borrow()
            .iter()
            .map(|(key, value)| (key.clone(), value.snapshot()))
            .collect();
        Self(Arc::new(RefCell::new(copy)), self.1)
    }

    /// Stable identity of the shared map, used by the graph page snapshot.
    fn identity(&self) -> usize {
        Arc::as_ptr(&self.0) as usize
    }

    fn estimated_bytes(&self) -> usize {
        let map = self.0.borrow();
        std::mem::size_of::<Self>()
            + map
                .iter()
                .map(|(key, value)| key.len() + 16 + value.estimated_bytes())
                .sum::<usize>()
    }
}

/// A PostScript value held by the VM.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Number(f32),
    Bool(bool),
    Name(Arc<str>),
    String(Arc<RefCell<Vec<u8>>>),
    Exec(u32),
    Array(Arc<RefCell<Vec<Value>>>),
    Dict(PsDict),
    Mark,
    Save(u32),
    Null,
}

impl Value {
    pub fn as_number(&self) -> Option<f32> {
        match self {
            Self::Number(value) => Some(*value),
            Self::Bool(value) => Some(if *value { 1.0 } else { 0.0 }),
            _ => None,
        }
    }

    fn truthy(&self) -> bool {
        match self {
            Self::Bool(value) => *value,
            Self::Number(value) => *value != 0.0,
            Self::Mark | Self::Null => false,
            _ => true,
        }
    }

    pub fn string(bytes: Vec<u8>) -> Self {
        Self::String(Arc::new(RefCell::new(bytes)))
    }

    pub fn array(values: Vec<Value>) -> Self {
        Self::Array(Arc::new(RefCell::new(values)))
    }

    fn estimated_bytes(&self) -> usize {
        match self {
            Self::Number(_)
            | Self::Bool(_)
            | Self::Exec(_)
            | Self::Mark
            | Self::Save(_)
            | Self::Null => std::mem::size_of::<Self>(),
            Self::Name(name) => std::mem::size_of::<Self>() + name.len(),
            Self::String(bytes) => std::mem::size_of::<Self>() + bytes.borrow().len(),
            Self::Array(values) => {
                std::mem::size_of::<Self>()
                    + values
                        .borrow()
                        .iter()
                        .map(Value::estimated_bytes)
                        .sum::<usize>()
            }
            Self::Dict(dict) => std::mem::size_of::<Self>() + dict.estimated_bytes(),
        }
    }

    fn snapshot(&self) -> Self {
        match self {
            Self::String(bytes) => Self::String(Arc::new(RefCell::new(bytes.borrow().clone()))),
            Self::Array(values) => Self::Array(Arc::new(RefCell::new(
                values.borrow().iter().map(Value::snapshot).collect(),
            ))),
            Self::Dict(dict) => Self::Dict(dict.snapshot()),
            Self::Number(value) => Self::Number(*value),
            Self::Bool(value) => Self::Bool(*value),
            Self::Name(name) => Self::Name(Arc::clone(name)),
            Self::Exec(proc) => Self::Exec(*proc),
            Self::Mark => Self::Mark,
            Self::Save(id) => Self::Save(*id),
            Self::Null => Self::Null,
        }
    }
}

const STDIN_NAME: &str = "%stdin";
const STDOUT_NAME: &str = "%stdout";
const STDERR_NAME: &str = "%stderr";
const FILE_HANDLE_KEY: &str = "__torcular_file_handle__";
pub(crate) const MAX_FILE_HANDLE_ID: u32 = 1 << 24;
/// Maximum size of one sandboxed virtual file in bytes.
pub const MAX_VIRTUAL_FILE_BYTES: usize = 64 * 1024 * 1024;
/// Maximum number of virtual files (including `%stdin`/`%stdout`/`%stderr`).
pub const MAX_VIRTUAL_FILES: usize = 4096;
/// Maximum number of open/closed file handles retained in one table.
pub const MAX_FILE_HANDLES: usize = 65_536;
/// Maximum offset accepted by `setfileposition` and positioned host writes.
pub const MAX_VIRTUAL_FILE_POSITION: usize = MAX_VIRTUAL_FILE_BYTES;
const FILE_TABLE_MAGIC: &[u8; 4] = b"PSFT";
const FILE_TABLE_VERSION: u8 = 1;

#[derive(Clone, Debug, PartialEq, Eq)]
struct VirtualFile {
    data: Vec<u8>,
    readable: bool,
    writable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OpenFile {
    path: String,
    readable: bool,
    writable: bool,
    append: bool,
    position: usize,
    open: bool,
}

/// Borrowed view of one virtual file in a [`FileTable`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileEntry<'a> {
    pub name: &'a str,
    pub data: &'a [u8],
    pub readable: bool,
    pub writable: bool,
}

/// Borrowed view of one open or closed handle in a [`FileTable`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileHandleView<'a> {
    pub id: u32,
    pub path: &'a str,
    pub readable: bool,
    pub writable: bool,
    pub append: bool,
    pub position: u64,
    pub open: bool,
}

/// Sandboxed host-owned virtual file table.  PostScript `file` only resolves
/// names registered here; no host filesystem path is ever opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileTable {
    files: Vec<(String, VirtualFile)>,
    handles: Vec<OpenFile>,
    current_input: Option<u32>,
}

impl Default for FileTable {
    fn default() -> Self {
        Self::new()
    }
}

fn file_entry<'a>(files: &'a [(String, VirtualFile)], name: &str) -> Option<&'a VirtualFile> {
    let index = files
        .binary_search_by(|(key, _)| key.as_str().cmp(name))
        .ok()?;
    Some(&files[index].1)
}

fn file_entry_mut<'a>(
    files: &'a mut [(String, VirtualFile)],
    name: &str,
) -> Option<&'a mut VirtualFile> {
    let index = files
        .binary_search_by(|(key, _)| key.as_str().cmp(name))
        .ok()?;
    Some(&mut files[index].1)
}

fn file_index(files: &[(String, VirtualFile)], name: &str) -> Option<usize> {
    files
        .binary_search_by(|(key, _)| key.as_str().cmp(name))
        .ok()
}

fn handle_index(id: u32) -> Option<usize> {
    id.checked_sub(1).map(|index| index as usize)
}

fn is_standard_stream(name: &str) -> bool {
    matches!(name, STDIN_NAME | STDOUT_NAME | STDERR_NAME)
}

impl FileTable {
    /// Creates a table holding the three standard streams (`%stdin`,
    /// `%stdout`, `%stderr`) and no host files.
    #[must_use]
    pub fn new() -> Self {
        let mut table = Self {
            files: Vec::new(),
            handles: Vec::new(),
            current_input: None,
        };
        table.insert_file(
            STDIN_NAME,
            VirtualFile {
                data: Vec::new(),
                readable: true,
                writable: false,
            },
        );
        table.insert_file(
            STDOUT_NAME,
            VirtualFile {
                data: Vec::new(),
                readable: false,
                writable: true,
            },
        );
        table.insert_file(
            STDERR_NAME,
            VirtualFile {
                data: Vec::new(),
                readable: false,
                writable: true,
            },
        );
        table
    }

    fn insert_file(&mut self, name: &str, file: VirtualFile) {
        match self
            .files
            .binary_search_by(|(key, _)| key.as_str().cmp(name))
        {
            Ok(index) => self.files[index].1 = file,
            Err(index) => self.files.insert(index, (name.to_string(), file)),
        }
    }

    /// Registers or replaces a virtual file with host-supplied bytes.  Names
    /// are UTF-8 strings; contents are arbitrary bytes.  A new file past the
    /// table count limit or any file larger than [`MAX_VIRTUAL_FILE_BYTES`]
    /// is rejected with [`VmError::LimitExceeded`].
    pub fn define_file(
        &mut self,
        name: &str,
        bytes: impl AsRef<[u8]>,
        readable: bool,
        writable: bool,
    ) -> Result<(), VmError> {
        let data = bytes.as_ref();
        if data.len() > MAX_VIRTUAL_FILE_BYTES {
            return Err(VmError::LimitExceeded);
        }
        if !self.file_exists(name) && self.files.len() >= MAX_VIRTUAL_FILES {
            return Err(VmError::LimitExceeded);
        }
        self.insert_file(
            name,
            VirtualFile {
                data: data.to_vec(),
                readable,
                writable,
            },
        );
        for handle in &mut self.handles {
            if handle.path == name
                && ((handle.readable && !readable) || (handle.writable && !writable))
            {
                handle.open = false;
            }
        }
        Ok(())
    }

    /// Returns the registered virtual file names in sorted order.
    #[must_use]
    pub fn file_names(&self) -> Vec<&str> {
        self.files.iter().map(|(name, _)| name.as_str()).collect()
    }

    /// Iterates over the registered files with borrowed byte slices.
    pub fn entries(&self) -> impl Iterator<Item = FileEntry<'_>> + '_ {
        self.files.iter().map(|(name, file)| FileEntry {
            name: name.as_str(),
            data: file.data.as_slice(),
            readable: file.readable,
            writable: file.writable,
        })
    }

    /// Returns the current bytes of a registered virtual file.
    #[must_use]
    pub fn file_contents(&self, name: &str) -> Option<&[u8]> {
        self.lookup_file(name).map(|file| file.data.as_slice())
    }

    /// Returns the current byte length of a registered virtual file.
    #[must_use]
    pub fn file_len(&self, name: &str) -> Option<usize> {
        self.lookup_file(name).map(|file| file.data.len())
    }

    /// Returns whether a virtual file name is registered.
    #[must_use]
    pub fn file_exists(&self, name: &str) -> bool {
        self.lookup_file(name).is_some()
    }

    /// Returns whether a registered virtual file grants read access.
    #[must_use]
    pub fn file_readable(&self, name: &str) -> bool {
        self.lookup_file(name).is_some_and(|file| file.readable)
    }

    /// Returns whether a registered virtual file grants write access.
    #[must_use]
    pub fn file_writable(&self, name: &str) -> bool {
        self.lookup_file(name).is_some_and(|file| file.writable)
    }

    /// Removes a virtual file and closes all open handles that refer to it.
    pub fn remove_file(&mut self, name: &str) -> bool {
        if self.remove_file_entry(name).is_none() {
            return false;
        }
        for handle in &mut self.handles {
            if handle.path == name {
                handle.open = false;
            }
        }
        true
    }

    /// Iterates over every handle (open or closed) in numeric id order.
    pub fn handles(&self) -> impl Iterator<Item = FileHandleView<'_>> + '_ {
        self.handles
            .iter()
            .enumerate()
            .map(|(index, handle)| FileHandleView {
                id: index as u32 + 1,
                path: handle.path.as_str(),
                readable: handle.readable,
                writable: handle.writable,
                append: handle.append,
                position: handle.position as u64,
                open: handle.open,
            })
    }

    /// Looks up one handle by its numeric id.
    #[must_use]
    pub fn handle_info(&self, id: u32) -> Option<FileHandleView<'_>> {
        let handle = self.handle(id)?;
        Some(FileHandleView {
            id,
            path: handle.path.as_str(),
            readable: handle.readable,
            writable: handle.writable,
            append: handle.append,
            position: handle.position as u64,
            open: handle.open,
        })
    }

    /// Currently selected input handle, if `currentfile` has opened one.
    #[must_use]
    pub fn current_input_id(&self) -> Option<u32> {
        self.current_input
    }

    /// Opens a handle on a registered file using PostScript access strings
    /// (`r`, `w`, `a`, `r+`, `w+`, `a+`).
    pub fn open_file(&mut self, name: &str, access: &str) -> Result<u32, VmError> {
        self.open_handle(name.to_string(), access)
    }

    /// Closes a handle by numeric id.
    pub fn close_file(&mut self, id: u32) -> Result<(), VmError> {
        self.close_handle(id)
    }

    /// Returns whether a handle exists and is open.
    #[must_use]
    pub fn handle_open(&self, id: u32) -> bool {
        self.status_handle(id)
    }

    /// Returns the current byte offset of an open handle.
    pub fn handle_position(&self, id: u32) -> Result<u64, VmError> {
        self.position(id).map(|position| position as u64)
    }

    /// Sets the current byte offset of an open handle.
    pub fn set_handle_position(&mut self, id: u32, position: u64) -> Result<(), VmError> {
        let position = usize::try_from(position).map_err(|_| VmError::LimitExceeded)?;
        self.set_position(id, position)
    }

    /// Reads up to `max_len` bytes from an open handle at its current offset.
    pub fn read_handle(&mut self, id: u32, max_len: usize) -> Result<Vec<u8>, VmError> {
        if max_len > MAX_VIRTUAL_FILE_BYTES {
            return Err(VmError::LimitExceeded);
        }
        self.read_upto(id, max_len)
    }

    /// Writes bytes to an open handle at its current offset and advances it.
    pub fn write_handle(&mut self, id: u32, bytes: &[u8]) -> Result<(), VmError> {
        self.write_bytes(id, bytes)
    }

    /// Returns the id of the current input handle, opening `%stdin` if
    /// needed.
    pub fn current_input_handle(&mut self) -> Result<u32, VmError> {
        self.current_input()
    }

    /// Reads up to `max_len` bytes from a registered file starting at
    /// `offset` without touching any handle.  Reading at or past EOF yields
    /// an empty vector; an unknown file yields
    /// [`VmError::UndefinedFilename`].
    pub fn read_at(&self, name: &str, offset: u64, max_len: usize) -> Result<Vec<u8>, VmError> {
        let file = self
            .lookup_file(name)
            .ok_or_else(|| VmError::UndefinedFilename(name.to_string()))?;
        let offset = usize::try_from(offset).map_err(|_| VmError::LimitExceeded)?;
        if offset > MAX_VIRTUAL_FILE_POSITION || max_len > MAX_VIRTUAL_FILE_BYTES {
            return Err(VmError::LimitExceeded);
        }
        let start = offset.min(file.data.len());
        let end = start.saturating_add(max_len).min(file.data.len());
        Ok(file.data[start..end].to_vec())
    }

    /// Writes bytes into a registered writable file at `offset`, zero-filling
    /// any gap, without touching any handle.  The write is bounded by
    /// [`MAX_VIRTUAL_FILE_BYTES`].
    pub fn write_at(&mut self, name: &str, offset: u64, bytes: &[u8]) -> Result<(), VmError> {
        let file = self
            .files
            .iter_mut()
            .find(|(candidate, _)| candidate == name)
            .map(|(_, file)| file)
            .ok_or_else(|| VmError::UndefinedFilename(name.to_string()))?;
        if !file.writable {
            return Err(VmError::InvalidAccess(format!(
                "file {name:?} is not writable"
            )));
        }
        let position = usize::try_from(offset).map_err(|_| VmError::LimitExceeded)?;
        if position > MAX_VIRTUAL_FILE_POSITION {
            return Err(VmError::LimitExceeded);
        }
        write_virtual_file(file, position, bytes)?;
        Ok(())
    }

    /// Checks the table invariants (sorted unique names, per-file size,
    /// handle/offset limits and open-handle references).
    pub fn validate(&self) -> Result<(), VmError> {
        if self.files.len() > MAX_VIRTUAL_FILES || self.handles.len() > MAX_FILE_HANDLES {
            return Err(VmError::LimitExceeded);
        }
        if self.files.windows(2).any(|pair| pair[0].0 >= pair[1].0) {
            return Err(VmError::InvalidAccess(
                "file table entries are not sorted and unique".to_string(),
            ));
        }
        for (_, file) in &self.files {
            if file.data.len() > MAX_VIRTUAL_FILE_BYTES {
                return Err(VmError::LimitExceeded);
            }
        }
        for handle in &self.handles {
            if handle.position > MAX_VIRTUAL_FILE_POSITION {
                return Err(VmError::LimitExceeded);
            }
            if handle.open {
                let Some(file) = file_entry(&self.files, &handle.path) else {
                    return Err(VmError::InvalidAccess(
                        "open file handle references a missing file".to_string(),
                    ));
                };
                if handle.readable && !file.readable {
                    return Err(VmError::InvalidAccess(
                        "open file handle has unsupported read access".to_string(),
                    ));
                }
                if handle.writable && !file.writable {
                    return Err(VmError::InvalidAccess(
                        "open file handle has unsupported write access".to_string(),
                    ));
                }
            }
        }
        if let Some(id) = self.current_input {
            if handle_index(id)
                .and_then(|index| self.handles.get(index))
                .is_none()
            {
                return Err(VmError::InvalidAccess(
                    "current input handle is invalid".to_string(),
                ));
            }
        }
        Ok(())
    }

    /// Encodes this table with a standalone `PSFT` v1 header (bytes-safe for
    /// hosts and wasm bridges).
    pub fn encode(&self) -> Result<Vec<u8>, CheckpointError> {
        let mut out = Vec::new();
        out.extend_from_slice(FILE_TABLE_MAGIC);
        out.push(FILE_TABLE_VERSION);
        put_file_table(self, &mut out)?;
        Ok(out)
    }

    /// Decodes a standalone `PSFT` v1 file table, validating all bounds and
    /// references.
    pub fn decode(bytes: &[u8]) -> Result<Self, CheckpointError> {
        let mut reader = CpReader { bytes, pos: 0 };
        if reader.take(4)? != FILE_TABLE_MAGIC {
            return Err(CheckpointError("bad file table magic".to_string()));
        }
        if reader.u8()? != FILE_TABLE_VERSION {
            return Err(CheckpointError(
                "unsupported file table version".to_string(),
            ));
        }
        let table = get_file_table(&mut reader)?;
        if reader.pos != bytes.len() {
            return Err(CheckpointError("trailing bytes in file table".to_string()));
        }
        Ok(table)
    }

    fn lookup_file(&self, name: &str) -> Option<&VirtualFile> {
        file_entry(&self.files, name)
    }

    fn remove_file_entry(&mut self, name: &str) -> Option<VirtualFile> {
        let index = file_index(&self.files, name)?;
        let (_, file) = self.files.remove(index);
        Some(file)
    }

    fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self
                .files
                .iter()
                .map(|(name, file)| {
                    name.len() + file.data.len() + std::mem::size_of::<VirtualFile>() + 16
                })
                .sum::<usize>()
            + self
                .handles
                .iter()
                .map(|handle| handle.path.len() + std::mem::size_of::<OpenFile>())
                .sum::<usize>()
    }

    fn open_handle(&mut self, name: String, access: &str) -> Result<u32, VmError> {
        let (readable, writable, append, truncate) = match access {
            "r" => (true, false, false, false),
            "w" => (false, true, false, true),
            "a" => (false, true, true, false),
            "r+" => (true, true, false, false),
            "w+" => (true, true, false, true),
            "a+" => (true, true, true, false),
            _ => {
                return Err(VmError::InvalidAccess(format!(
                    "invalid file access {access:?}"
                )))
            }
        };
        let position = {
            let Some(file) = file_entry_mut(&mut self.files, &name) else {
                return Err(VmError::UndefinedFilename(name));
            };
            if readable && !file.readable {
                return Err(VmError::InvalidAccess(format!(
                    "file {name:?} is not readable"
                )));
            }
            if writable && !file.writable {
                return Err(VmError::InvalidAccess(format!(
                    "file {name:?} is not writable"
                )));
            }
            if truncate {
                file.data.clear();
            }
            if append {
                file.data.len()
            } else {
                0
            }
        };
        if self.handles.len() >= MAX_FILE_HANDLES {
            return Err(VmError::LimitExceeded);
        }
        let next = u32::try_from(self.handles.len().saturating_add(1))
            .map_err(|_| VmError::LimitExceeded)?;
        self.handles.push(OpenFile {
            path: name,
            readable,
            writable,
            append,
            position,
            open: true,
        });
        Ok(next)
    }

    fn handle(&self, id: u32) -> Option<&OpenFile> {
        let index = handle_index(id)?;
        self.handles.get(index)
    }

    fn handle_mut(&mut self, id: u32) -> Option<&mut OpenFile> {
        let index = handle_index(id)?;
        self.handles.get_mut(index)
    }

    fn require_open_handle(&mut self, id: u32, operator: &str) -> Result<&mut OpenFile, VmError> {
        let Some(handle) = self.handle_mut(id) else {
            return Err(VmError::InvalidAccess(format!(
                "{operator}: unknown file handle"
            )));
        };
        if !handle.open {
            return Err(VmError::InvalidAccess(format!(
                "{operator}: file is closed"
            )));
        }
        Ok(handle)
    }

    fn close_handle(&mut self, id: u32) -> Result<(), VmError> {
        let Some(handle) = self.handle_mut(id) else {
            return Err(VmError::InvalidAccess(
                "closefile: unknown file handle".to_string(),
            ));
        };
        handle.open = false;
        Ok(())
    }

    pub(crate) fn read_byte(&mut self, id: u32) -> Result<Option<u8>, VmError> {
        let Self { files, handles, .. } = self;
        let index = handle_index(id)
            .ok_or_else(|| VmError::InvalidAccess("read: unknown file handle".to_string()))?;
        let handle = handles
            .get_mut(index)
            .ok_or_else(|| VmError::InvalidAccess("read: unknown file handle".to_string()))?;
        if !handle.open {
            return Err(VmError::InvalidAccess("read: file is closed".to_string()));
        }
        if !handle.readable {
            return Err(VmError::InvalidAccess(
                "read: file is not open for reading".to_string(),
            ));
        }
        let Some(file) = file_entry(files, &handle.path) else {
            return Err(VmError::InvalidAccess(
                "read: file no longer exists".to_string(),
            ));
        };
        let position = handle.position;
        let Some(byte) = file.data.get(position).copied() else {
            return Ok(None);
        };
        handle.position = position + 1;
        Ok(Some(byte))
    }

    pub(crate) fn read_upto(&mut self, id: u32, max: usize) -> Result<Vec<u8>, VmError> {
        let mut bytes = Vec::with_capacity(max.min(1024));
        for _ in 0..max {
            match self.read_byte(id)? {
                Some(byte) => bytes.push(byte),
                None => break,
            }
        }
        Ok(bytes)
    }

    pub(crate) fn read_line(
        &mut self,
        id: u32,
        max_len: usize,
    ) -> Result<(Vec<u8>, bool), VmError> {
        let Self { files, handles, .. } = self;
        let index = handle_index(id)
            .ok_or_else(|| VmError::InvalidAccess("readline: unknown file handle".to_string()))?;
        let handle = handles
            .get_mut(index)
            .ok_or_else(|| VmError::InvalidAccess("readline: unknown file handle".to_string()))?;
        if !handle.open {
            return Err(VmError::InvalidAccess(
                "readline: file is closed".to_string(),
            ));
        }
        if !handle.readable {
            return Err(VmError::InvalidAccess(
                "readline: file is not open for reading".to_string(),
            ));
        }
        let Some(file) = file_entry(files, &handle.path) else {
            return Err(VmError::InvalidAccess(
                "readline: file no longer exists".to_string(),
            ));
        };
        let start = handle.position;
        let rest = file.data.get(start..).unwrap_or(&[]);
        if let Some(offset) = rest.iter().position(|byte| *byte == b'\n') {
            if offset > max_len {
                return Err(VmError::RangeError("readline".to_string()));
            }
            let line = rest[..offset].to_vec();
            handle.position = start + offset + 1;
            Ok((line, true))
        } else {
            if rest.len() > max_len {
                return Err(VmError::RangeError("readline".to_string()));
            }
            let line = rest.to_vec();
            handle.position = start + rest.len();
            Ok((line, false))
        }
    }

    pub(crate) fn read_hex(&mut self, id: u32, max_len: usize) -> Result<(Vec<u8>, bool), VmError> {
        let mut bytes = Vec::with_capacity(max_len.min(1024));
        let mut high: Option<u8> = None;
        while bytes.len() < max_len {
            let Some(byte) = self.read_byte(id)? else {
                break;
            };
            let Some(nibble) = hex_nibble(byte) else {
                continue;
            };
            if let Some(high_nibble) = high.take() {
                bytes.push((high_nibble << 4) | nibble);
            } else {
                high = Some(nibble);
            }
        }
        let filled = bytes.len() == max_len;
        Ok((bytes, filled))
    }

    pub(crate) fn write_bytes(&mut self, id: u32, bytes: &[u8]) -> Result<(), VmError> {
        let Self { files, handles, .. } = self;
        let index = handle_index(id)
            .ok_or_else(|| VmError::InvalidAccess("write: unknown file handle".to_string()))?;
        let handle = handles
            .get_mut(index)
            .ok_or_else(|| VmError::InvalidAccess("write: unknown file handle".to_string()))?;
        if !handle.open {
            return Err(VmError::InvalidAccess("write: file is closed".to_string()));
        }
        if !handle.writable {
            return Err(VmError::InvalidAccess(
                "write: file is not open for writing".to_string(),
            ));
        }
        let Some(file) = file_entry_mut(files, &handle.path) else {
            return Err(VmError::InvalidAccess(
                "write: file no longer exists".to_string(),
            ));
        };
        if handle.append {
            handle.position = file.data.len();
        }
        if bytes.is_empty() {
            return Ok(());
        }
        handle.position = write_virtual_file(file, handle.position, bytes)?;
        Ok(())
    }

    fn position(&self, id: u32) -> Result<usize, VmError> {
        let handle = self.handle(id).ok_or_else(|| {
            VmError::InvalidAccess("fileposition: unknown file handle".to_string())
        })?;
        if !handle.open {
            return Err(VmError::InvalidAccess(
                "fileposition: file is closed".to_string(),
            ));
        }
        Ok(handle.position)
    }

    fn set_position(&mut self, id: u32, position: usize) -> Result<(), VmError> {
        if position > MAX_VIRTUAL_FILE_POSITION {
            return Err(VmError::LimitExceeded);
        }
        let handle = self.require_open_handle(id, "setfileposition")?;
        handle.position = position;
        Ok(())
    }

    fn status_handle(&self, id: u32) -> bool {
        self.handle(id).is_some_and(|handle| handle.open)
    }

    fn current_input(&mut self) -> Result<u32, VmError> {
        if let Some(id) = self.current_input {
            if self.handle(id).is_some() {
                return Ok(id);
            }
        }
        let id = self.open_handle(STDIN_NAME.to_string(), "r")?;
        self.current_input = Some(id);
        Ok(id)
    }

    /// Deletes a non-standard virtual file and closes its handles.
    pub fn delete_file(&mut self, name: &str) -> Result<(), VmError> {
        if is_standard_stream(name) {
            return Err(VmError::InvalidAccess(format!(
                "deletefile: standard stream {name:?} is protected"
            )));
        }
        let Some(index) = file_index(&self.files, name) else {
            return Err(VmError::UndefinedFilename(name.to_string()));
        };
        if !self.files[index].1.writable {
            return Err(VmError::InvalidAccess(format!(
                "deletefile: file {name:?} is not writable"
            )));
        }
        self.files.remove(index);
        for handle in &mut self.handles {
            if handle.path == name {
                handle.open = false;
            }
        }
        Ok(())
    }

    /// Renames a non-standard virtual file and retargets its handles.
    pub fn rename_file(&mut self, old: &str, new: &str) -> Result<(), VmError> {
        if is_standard_stream(old) || is_standard_stream(new) {
            return Err(VmError::InvalidAccess(
                "renamefile: standard stream is protected".to_string(),
            ));
        }
        let Some(index) = file_index(&self.files, old) else {
            return Err(VmError::UndefinedFilename(old.to_string()));
        };
        if !self.files[index].1.writable {
            return Err(VmError::InvalidAccess(format!(
                "renamefile: file {old:?} is not writable"
            )));
        }
        if old == new {
            return Ok(());
        }
        if file_index(&self.files, new).is_some() {
            return Err(VmError::InvalidAccess(format!(
                "renamefile: target {new:?} already exists"
            )));
        }
        let (_, file) = self.files.remove(index);
        self.insert_file(new, file);
        for handle in &mut self.handles {
            if handle.path == old {
                handle.path = new.to_string();
            }
        }
        Ok(())
    }
}

fn write_virtual_file(
    file: &mut VirtualFile,
    position: usize,
    bytes: &[u8],
) -> Result<usize, VmError> {
    if bytes.is_empty() {
        return Ok(position);
    }
    let end = position
        .checked_add(bytes.len())
        .ok_or(VmError::LimitExceeded)?;
    if end > MAX_VIRTUAL_FILE_BYTES {
        return Err(VmError::LimitExceeded);
    }
    if position > file.data.len() {
        file.data.resize(position, 0);
    }
    if end > file.data.len() {
        file.data.resize(end, 0);
    }
    file.data[position..end].copy_from_slice(bytes);
    Ok(end)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn is_file_operator(name: &str) -> bool {
    matches!(
        name,
        "file"
            | "closefile"
            | "read"
            | "readline"
            | "readstring"
            | "readhexstring"
            | "write"
            | "writestring"
            | "writehexstring"
            | "flushfile"
            | "fileposition"
            | "setfileposition"
            | "status"
            | "currentfile"
            | "deletefile"
            | "renamefile"
    )
}

fn file_handle_value(id: u32) -> Value {
    let dict = PsDict::new();
    dict.0
        .borrow_mut()
        .insert(FILE_HANDLE_KEY.to_string(), Value::Number(id as f32));
    Value::Dict(dict)
}

fn file_handle_id(value: &Value) -> Option<u32> {
    let Value::Dict(dict) = value else {
        return None;
    };
    let marker = dict.get(FILE_HANDLE_KEY)?;
    let Value::Number(number) = marker else {
        return None;
    };
    if !number.is_finite()
        || number.fract() != 0.0
        || number < 1.0
        || number > MAX_FILE_HANDLE_ID as f32
    {
        return None;
    }
    Some(number as u32)
}

fn put_file_table(table: &FileTable, out: &mut Vec<u8>) -> Result<(), CheckpointError> {
    put_var_len(out, table.files.len())?;
    for (name, file) in &table.files {
        put_bytes(out, name.as_bytes())?;
        put_bytes(out, &file.data)?;
        out.push(u8::from(file.readable) | (u8::from(file.writable) << 1));
    }
    put_var_len(out, table.handles.len())?;
    for handle in &table.handles {
        put_bytes(out, handle.path.as_bytes())?;
        let flags = u8::from(handle.readable)
            | (u8::from(handle.writable) << 1)
            | (u8::from(handle.append) << 2)
            | (u8::from(handle.open) << 3);
        out.push(flags);
        put_var_u64(out, handle.position as u64);
    }
    match table.current_input {
        Some(id) => {
            out.push(1);
            put_var_u32(out, id);
        }
        None => out.push(0),
    }
    Ok(())
}

fn get_file_table(reader: &mut CpReader<'_>) -> Result<FileTable, CheckpointError> {
    let file_count = reader.var_len()?;
    if file_count > MAX_VIRTUAL_FILES || file_count > reader.bytes.len() {
        return Err(CheckpointError("file table is invalid".to_string()));
    }
    let mut files = Vec::with_capacity(file_count.min(1024));
    for _ in 0..file_count {
        let name = String::from_utf8(reader.bytes()?)
            .map_err(|_| CheckpointError("file name is not UTF-8".to_string()))?;
        let data = reader.bytes()?;
        if data.len() > MAX_VIRTUAL_FILE_BYTES {
            return Err(CheckpointError("file data is too large".to_string()));
        }
        let flags = reader.u8()?;
        if flags & !0b11 != 0 {
            return Err(CheckpointError("file flags are invalid".to_string()));
        }
        files.push((
            name,
            VirtualFile {
                data,
                readable: flags & 1 != 0,
                writable: flags & 2 != 0,
            },
        ));
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));
    if files.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err(CheckpointError("duplicate file name".to_string()));
    }
    let handle_count = reader.var_len()?;
    if handle_count > MAX_FILE_HANDLES || handle_count > reader.bytes.len() {
        return Err(CheckpointError("file handle table is invalid".to_string()));
    }
    let mut handles = Vec::with_capacity(handle_count);
    for _ in 0..handle_count {
        let path = String::from_utf8(reader.bytes()?)
            .map_err(|_| CheckpointError("file handle path is not UTF-8".to_string()))?;
        let flags = reader.u8()?;
        if flags & !0b1111 != 0 {
            return Err(CheckpointError("file handle flags are invalid".to_string()));
        }
        let position = usize::try_from(reader.var_u64()?)
            .map_err(|_| CheckpointError("file position overflow".to_string()))?;
        if position > MAX_VIRTUAL_FILE_POSITION {
            return Err(CheckpointError("file position is out of range".to_string()));
        }
        handles.push(OpenFile {
            path,
            readable: flags & 1 != 0,
            writable: flags & 2 != 0,
            append: flags & 4 != 0,
            position,
            open: flags & 8 != 0,
        });
    }
    let current_input = match reader.u8()? {
        0 => None,
        1 => {
            let id = reader.var_u32()?;
            if id == 0 || id as usize > handles.len() {
                return Err(CheckpointError(
                    "current input handle is invalid".to_string(),
                ));
            }
            Some(id)
        }
        _ => return Err(CheckpointError("current input flag is invalid".to_string())),
    };
    let table = FileTable {
        files,
        handles,
        current_input,
    };
    table
        .validate()
        .map_err(|error| CheckpointError(format!("file table is invalid: {error}")))?;
    Ok(table)
}

const EMPTY_PROC: u32 = u32::MAX;

#[derive(Clone, Debug)]
enum ExecFrame {
    Proc {
        proc: u32,
        pc: u32,
        remaining: u32,
    },
    Loop {
        proc: u32,
        pc: u32,
    },
    Forall {
        items: Arc<Vec<Value>>,
        stride: u32,
        next: u32,
        proc: u32,
    },
    For {
        current: f32,
        step: f32,
        limit: f32,
        proc: u32,
    },
    Stopped,
}

#[derive(Clone, Debug)]
enum Undo {
    Dict {
        dict: PsDict,
        key: String,
        old: Option<Value>,
    },
    Array {
        array: Arc<RefCell<Vec<Value>>>,
        index: usize,
        old: Value,
    },
    String {
        bytes: Arc<RefCell<Vec<u8>>>,
        index: usize,
        old: u8,
    },
}

impl Undo {
    fn snapshot(&self) -> Self {
        match self {
            Self::Dict { dict, key, old } => Self::Dict {
                dict: dict.snapshot(),
                key: key.clone(),
                old: old.as_ref().map(Value::snapshot),
            },
            Self::Array { array, index, old } => Self::Array {
                array: Arc::new(RefCell::new(
                    array.borrow().iter().map(Value::snapshot).collect(),
                )),
                index: *index,
                old: old.snapshot(),
            },
            Self::String { bytes, index, old } => Self::String {
                bytes: Arc::new(RefCell::new(bytes.borrow().clone())),
                index: *index,
                old: *old,
            },
        }
    }

    fn apply(&self) {
        match self {
            Self::Dict { dict, key, old } => {
                if let Some(old) = old {
                    dict.0.borrow_mut().insert(key.clone(), old.snapshot());
                } else {
                    dict.0.borrow_mut().remove(key);
                }
            }
            Self::Array { array, index, old } => {
                if let Some(slot) = array.borrow_mut().get_mut(*index) {
                    *slot = old.snapshot();
                }
            }
            Self::String { bytes, index, old } => {
                if let Some(slot) = bytes.borrow_mut().get_mut(*index) {
                    *slot = *old;
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
struct SaveFrame {
    id: u32,
    dicts: Vec<PsDict>,
    files: FileTable,
    undo: Vec<Undo>,
}

/// A complete resumable VM snapshot.  Capturing one is O(stack depth + dict
/// root count); mutable containers are deep-snapshotted so restoring resumes
/// independent state.
#[derive(Debug)]
pub struct VmCheckpoint<G = ()> {
    mode: VmMode,
    program: Arc<PsProgram>,
    operands: Vec<Value>,
    exec: Vec<ExecFrame>,
    dicts: Vec<PsDict>,
    dict_bindings: usize,
    saves: Vec<SaveFrame>,
    next_save: u32,
    host: G,
    gstates: Vec<G>,
    context: ContextRegisters,
    host_registers: HostRegisters,
    device_flags: u64,
    numeric_gstates: Vec<NumericGState>,
    host_commands: Vec<HostCommand>,
    fonts: Vec<(u32, FontMetrics)>,
    images: Vec<(u32, ImageSpec)>,
    shadings: Vec<(u32, VmShading)>,
    patterns: Vec<(u32, VmPattern)>,
    soft_masks: Vec<(u32, VmSoftMask)>,
    metadata: VmPageMetadata,
    files: FileTable,
    pages_emitted: u32,
    step_limit: u64,
    debug_enabled: bool,
    sample_period: u32,
    breakpoints: Vec<u64>,
    debug: DebugRegisters,
}

impl<G: Clone> Clone for VmCheckpoint<G> {
    fn clone(&self) -> Self {
        Self {
            mode: self.mode,
            program: Arc::clone(&self.program),
            operands: self.operands.iter().map(Value::snapshot).collect(),
            exec: self.exec.clone(),
            dicts: self.dicts.iter().map(PsDict::snapshot).collect(),
            dict_bindings: self.dict_bindings,
            saves: self
                .saves
                .iter()
                .map(|frame| SaveFrame {
                    id: frame.id,
                    dicts: frame.dicts.iter().map(PsDict::snapshot).collect(),
                    files: frame.files.clone(),
                    undo: frame.undo.iter().map(Undo::snapshot).collect(),
                })
                .collect(),
            next_save: self.next_save,
            host: self.host.clone(),
            gstates: self.gstates.clone(),
            context: self.context.clone(),
            host_registers: self.host_registers.clone(),
            device_flags: self.device_flags,
            numeric_gstates: self.numeric_gstates.clone(),
            host_commands: self.host_commands.clone(),
            fonts: self.fonts.clone(),
            images: self.images.clone(),
            shadings: self.shadings.clone(),
            patterns: self.patterns.clone(),
            soft_masks: self.soft_masks.clone(),
            metadata: self.metadata.clone(),
            files: self.files.clone(),
            pages_emitted: self.pages_emitted,
            step_limit: self.step_limit,
            debug_enabled: self.debug_enabled,
            sample_period: self.sample_period,
            breakpoints: self.breakpoints.clone(),
            debug: self.debug.clone(),
        }
    }
}

impl<G: Clone> VmCheckpoint<G> {
    pub fn page_count(&self) -> u32 {
        self.pages_emitted
    }

    pub fn host(&self) -> G {
        self.host.clone()
    }

    pub fn operand_len(&self) -> usize {
        self.operands.len()
    }
}

impl<G: Clone> VmCheckpoint<G> {
    /// Approximate owned bytes (excluding the shared `PsProgram`).  Checkpoints
    /// are deep snapshots, so this estimates their standalone heap payload.
    pub fn estimated_bytes(&self) -> usize {
        let operands = self
            .operands
            .iter()
            .map(Value::estimated_bytes)
            .sum::<usize>();
        let frames = self.exec.len() * std::mem::size_of::<ExecFrame>();
        let dicts = self
            .dicts
            .iter()
            .map(PsDict::estimated_bytes)
            .sum::<usize>();
        let saves = self
            .saves
            .iter()
            .map(|frame| {
                std::mem::size_of::<SaveFrame>()
                    + frame
                        .dicts
                        .iter()
                        .map(PsDict::estimated_bytes)
                        .sum::<usize>()
                    + frame.files.estimated_bytes()
                    + frame.undo.len() * std::mem::size_of::<Undo>()
            })
            .sum::<usize>();
        std::mem::size_of::<Self>()
            + operands
            + frames
            + dicts
            + saves
            + self.context.estimated_bytes()
            + self.host_registers.estimated_bytes()
            + self
                .numeric_gstates
                .len()
                .saturating_mul(std::mem::size_of::<NumericGState>())
            + self
                .host_commands
                .len()
                .saturating_mul(std::mem::size_of::<HostCommand>())
            + self
                .fonts
                .iter()
                .map(|(_, metrics)| {
                    std::mem::size_of::<(u32, FontMetrics)>()
                        + metrics.widths.len() * std::mem::size_of::<f32>()
                        + metrics.codespaces.len() * 9
                        + metrics.width_overrides.len() * 8
                        + metrics.vertical_origins.len() * 12
                        + metrics.horizontal_width_overrides.len() * 8
                        + metrics
                            .text_map
                            .iter()
                            .map(|(_, text)| 8 + text.len())
                            .sum::<usize>()
                        + metrics
                            .font_program
                            .as_ref()
                            .map_or(0, |program| 16 + program.data.len())
                        + metrics.base_name.len()
                        + metrics
                            .glyph_names
                            .iter()
                            .map(|(_, name)| 8 + name.len())
                            .sum::<usize>()
                        + metrics
                            .cid_from_code
                            .as_ref()
                            .map_or(0, |entries| entries.len() * 12)
                        + metrics
                            .embedded_cmap
                            .as_ref()
                            .map_or(0, |entries| entries.len() * 12)
                        + metrics.cid_to_gid.as_ref().map_or(0, |map| map.len() * 2)
                        + metrics
                            .cid_ordering
                            .as_ref()
                            .map_or(0, |ordering| ordering.len())
                })
                .sum::<usize>()
            + self
                .images
                .iter()
                .map(|(_, image)| std::mem::size_of::<(u32, ImageSpec)>() + image.data.len())
                .sum::<usize>()
            + self
                .shadings
                .iter()
                .map(|(_, shading)| {
                    std::mem::size_of::<(u32, VmShading)>()
                        + shading.stops.len() * std::mem::size_of::<(f32, [f32; 4])>()
                })
                .sum::<usize>()
            + self
                .patterns
                .iter()
                .map(|(_, pattern)| pattern.estimated_bytes())
                .sum::<usize>()
            + self
                .soft_masks
                .iter()
                .map(|(_, mask)| mask.estimated_bytes())
                .sum::<usize>()
            + self.metadata.estimated_bytes()
            + self.files.estimated_bytes()
            + (self.debug.trace.len() * std::mem::size_of::<TraceFrame>())
    }
}

/// Bounded LRU cache of page-boundary checkpoints.  The host supplies the
/// key (for example document revision + side + page).  Actual serialization is
/// host/transport-specific; this budget covers the in-memory deep snapshots.
#[derive(Clone, Debug)]
pub struct CheckpointCache<G = ()> {
    entries: Vec<(u64, VmCheckpoint<G>, usize)>,
    bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl<G: Clone> CheckpointCache<G> {
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: Vec::new(),
            bytes: 0,
            max_entries: max_entries.max(1),
            max_bytes,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn set_limits(&mut self, max_entries: usize, max_bytes: usize) {
        self.max_entries = max_entries.max(1);
        self.max_bytes = max_bytes;
        while !self.entries.is_empty()
            && (self.entries.len() > self.max_entries
                || (self.max_bytes > 0 && self.bytes > self.max_bytes))
        {
            let evicted = self.entries.remove(0);
            self.bytes = self.bytes.saturating_sub(evicted.2);
        }
    }

    /// Inserts a checkpoint; returns false if it exceeds the byte budget by
    /// itself.  Existing entries are evicted LRU-first.
    pub fn insert(&mut self, key: u64, checkpoint: VmCheckpoint<G>) -> bool {
        let bytes = checkpoint.estimated_bytes();
        if self.max_bytes > 0 && bytes > self.max_bytes {
            return false;
        }
        if let Some(position) = self
            .entries
            .iter()
            .position(|(cached, _, _)| *cached == key)
        {
            let evicted = self.entries.remove(position);
            self.bytes = self.bytes.saturating_sub(evicted.2);
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= self.max_entries
                || (self.max_bytes > 0 && self.bytes.saturating_add(bytes) > self.max_bytes))
        {
            let evicted = self.entries.remove(0);
            self.bytes = self.bytes.saturating_sub(evicted.2);
        }
        self.bytes = self.bytes.saturating_add(bytes);
        self.entries.push((key, checkpoint, bytes));
        true
    }

    /// Fetches and marks as most-recently-used.
    pub fn get(&mut self, key: u64) -> Option<&VmCheckpoint<G>> {
        let position = self
            .entries
            .iter()
            .position(|(cached, _, _)| *cached == key)?;
        let entry = self.entries.remove(position);
        self.entries.push(entry);
        self.entries.last().map(|(_, checkpoint, _)| checkpoint)
    }

    pub fn remove(&mut self, key: u64) -> Option<VmCheckpoint<G>> {
        let position = self
            .entries
            .iter()
            .position(|(cached, _, _)| *cached == key)?;
        let (_, checkpoint, bytes) = self.entries.remove(position);
        self.bytes = self.bytes.saturating_sub(bytes);
        Some(checkpoint)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
}

impl<G: Clone> Default for CheckpointCache<G> {
    fn default() -> Self {
        Self::new(32, 8 * 1024 * 1024)
    }
}

/// Numeric part of one gsave entry (context registers + host registers +
/// device flags).  Kept separate from the opaque `G` host payload so numeric
/// state survives without host coupling.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NumericGState {
    pub context: ContextRegisters,
    pub host_registers: HostRegisters,
    pub device_flags: u64,
}

/// Largest source code that can travel exactly in a `ShowText` host command
/// argument.  Arguments are `f32`, whose integer range is exact through 2^24;
/// three-byte CMap codes stop at `0xFF_FFFF`.  Codes above this range use the
/// exact 32-bit `ShowTextWide` command.
pub const MAX_SHOW_TEXT_CODE: u32 = 1 << 24;

/// One source-code codespace range `(low, high, bytes)` from an embedded CMap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodespaceRange {
    pub low: u32,
    pub high: u32,
    pub bytes: u8,
}

impl CodespaceRange {
    #[must_use]
    pub const fn new(low: u32, high: u32, bytes: u8) -> Self {
        Self { low, high, bytes }
    }

    /// A range can drive VM/PDF splitting when its byte width is 1..=4 and its
    /// bounds fit that width.  Four-byte codes use `ShowTextWide` when they do
    /// not fit the exact `f32` `ShowText` code range.
    #[must_use]
    pub const fn is_supported(&self) -> bool {
        let max_value = match self.bytes {
            1 => 0xff,
            2 => 0xffff,
            3 => 0x00ff_ffff,
            4 => u32::MAX,
            _ => return false,
        };
        self.low <= self.high && self.high <= max_value
    }
}

/// Glyph advance metrics for one host-registered font.  Advances are in text
/// space units at font size 1; [`Self::width`] returns `default_width` for
/// codes outside the table.  `code_bytes` is the legacy source-code shape:
/// `1` fixed one-byte, `2` fixed two-byte big-endian, `3` Shift-JIS-style
/// mixed one/two-byte, `4` GBK-style mixed one/two-byte.  `vertical` selects
/// the vertical-writing advance/origin convention.
///
/// When `codespaces` is non-empty it overrides `code_bytes` for source-code
/// splitting (arbitrary embedded CMaps over 1..=4 byte codes).
/// `widths`
/// remains the dense table for codes `0..widths.len()`; `width_overrides`
/// holds sparse codes outside it.  Vertical origins are explicit text-space
/// `(x, y)` at font size 1 in `vertical_origins`; other codes fall back to
/// `(horizontal_width(code) / 2, default_vertical_origin_y)`.
#[derive(Clone, Debug, PartialEq)]
pub struct FontProgram {
    /// 1 TrueType, 2 OpenType, 3 Type 1, 4 CFF.
    pub format: u8,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FontMetrics {
    pub widths: Vec<f32>,
    pub default_width: f32,
    pub code_bytes: u8,
    pub vertical: bool,
    pub codespaces: Vec<CodespaceRange>,
    pub width_overrides: Vec<(u32, f32)>,
    pub vertical_origins: Vec<(u32, f32, f32)>,
    pub default_vertical_origin_y: f32,
    pub default_horizontal_width: f32,
    pub horizontal_width_overrides: Vec<(u32, f32)>,
    /// Sparse per-code text overrides (source code → decoded text) collected
    /// from the PDF font's encoding/ToUnicode tables for host text painting.
    pub text_map: Vec<(u32, String)>,
    pub font_program: Option<FontProgram>,
    /// PDF `/BaseFont` name (empty when lowered without a PDF font).
    pub base_name: String,
    /// Whether the PDF font dictionary carried a `/FontDescriptor`.
    pub has_descriptor: bool,
    /// `/FontDescriptor /Flags` for substitute selection (0 when absent).
    pub flags: u32,
    pub font_weight: Option<f64>,
    pub italic_angle: Option<f64>,
    /// The simple font dictionary carried a `/Widths` array.
    pub has_widths: bool,
    /// Sparse simple-font `/Differences` code → glyph name map.
    pub glyph_names: Vec<(u32, String)>,
    /// Predefined CMap source code → CID mapping (non-identity CMap only).
    pub cid_from_code: Option<Vec<(u32, u32)>>,
    /// Embedded CMap stream source code → CID mapping.
    pub embedded_cmap: Option<Vec<(u32, u32)>>,
    /// `/CIDToGIDMap` stream values, when the stream is present.
    pub cid_to_gid: Option<Vec<u16>>,
    /// The font's Encoding named Identity-H/V.
    pub identity_encoding: bool,
    /// A predefined Uni* CMap carries UTF-16BE code units directly.
    pub unicode_utf16: bool,
    /// Descendant `/CIDSystemInfo /Ordering`, when present.
    pub cid_ordering: Option<String>,
    /// Unembedded standard font Identity CMap uses the standard glyph order.
    pub standard_font_cid: bool,
}

impl FontMetrics {
    #[must_use]
    pub fn new(widths: Vec<f32>, default_width: f32) -> Self {
        Self::new_with_code_bytes(widths, default_width, 1)
    }

    #[must_use]
    pub fn new_with_code_bytes(widths: Vec<f32>, default_width: f32, code_bytes: u8) -> Self {
        Self {
            widths,
            default_width,
            code_bytes: code_bytes.clamp(1, 2),
            vertical: false,
            ..Self::default()
        }
    }

    /// Builds a variable-length/vertical font metric.  `code_bytes` is
    /// clamped to the supported shapes 1..=4.
    #[must_use]
    pub fn new_with_encoding(
        widths: Vec<f32>,
        default_width: f32,
        code_bytes: u8,
        vertical: bool,
    ) -> Self {
        Self {
            widths,
            default_width,
            code_bytes: code_bytes.clamp(1, 4),
            vertical,
            ..Self::default()
        }
    }

    /// Installs arbitrary embedded-CMap codespace ranges.  Invalid ranges
    /// (unknown byte widths or bounds beyond the width) are rejected as a
    /// group, leaving the legacy shape splitter active.
    #[must_use]
    pub fn with_codespaces(mut self, codespaces: Vec<CodespaceRange>) -> Self {
        if !codespaces.is_empty() && codespaces.iter().all(CodespaceRange::is_supported) {
            self.codespaces = codespaces;
        } else {
            self.codespaces.clear();
        }
        self
    }

    #[must_use]
    pub fn with_width_overrides(mut self, mut overrides: Vec<(u32, f32)>) -> Self {
        overrides.sort_by_key(|(code, _)| *code);
        overrides.dedup_by_key(|(code, _)| *code);
        self.width_overrides = overrides;
        self
    }

    #[must_use]
    pub fn with_vertical_origins(
        mut self,
        mut origins: Vec<(u32, f32, f32)>,
        default_vertical_origin_y: f32,
        default_horizontal_width: f32,
        mut horizontal_width_overrides: Vec<(u32, f32)>,
    ) -> Self {
        origins.sort_by_key(|(code, _, _)| *code);
        origins.dedup_by_key(|(code, _, _)| *code);
        horizontal_width_overrides.sort_by_key(|(code, _)| *code);
        horizontal_width_overrides.dedup_by_key(|(code, _)| *code);
        self.vertical_origins = origins;
        self.default_vertical_origin_y = default_vertical_origin_y;
        self.default_horizontal_width = default_horizontal_width;
        self.horizontal_width_overrides = horizontal_width_overrides;
        self
    }

    #[must_use]
    pub fn with_text_map(mut self, mut entries: Vec<(u32, String)>) -> Self {
        entries.sort_by_key(|(code, _)| *code);
        entries.dedup_by_key(|(code, _)| *code);
        self.text_map = entries;
        self
    }

    #[must_use]
    pub fn with_font_program(mut self, format: u8, data: Vec<u8>) -> Self {
        self.font_program = Some(FontProgram { format, data });
        self
    }

    #[must_use]
    pub fn with_base_name(mut self, base_name: impl Into<String>) -> Self {
        self.base_name = base_name.into();
        self
    }

    #[must_use]
    pub fn with_glyph_names(mut self, mut entries: Vec<(u32, String)>) -> Self {
        entries.sort_by_key(|(code, _)| *code);
        entries.dedup_by_key(|(code, _)| *code);
        self.glyph_names = entries;
        self
    }

    #[must_use]
    pub fn with_cid_mapping(
        mut self,
        cid_from_code: Option<Vec<(u32, u32)>>,
        embedded_cmap: Option<Vec<(u32, u32)>>,
        cid_to_gid: Option<Vec<u16>>,
    ) -> Self {
        self.cid_from_code = cid_from_code.map(|mut entries| {
            entries.sort_by_key(|(code, _)| *code);
            entries.dedup_by_key(|(code, _)| *code);
            entries
        });
        self.embedded_cmap = embedded_cmap.map(|mut entries| {
            entries.sort_by_key(|(code, _)| *code);
            entries.dedup_by_key(|(code, _)| *code);
            entries
        });
        self.cid_to_gid = cid_to_gid;
        self
    }

    #[must_use]
    pub fn text_for_code(&self, code: u32) -> Option<&str> {
        self.text_map
            .binary_search_by_key(&code, |(candidate, _)| *candidate)
            .ok()
            .map(|index| self.text_map[index].1.as_str())
    }

    /// The legacy source-code shape (1..=4).  When [`Self::has_codespaces`]
    /// is true, `codespaces` drives splitting instead.
    #[must_use]
    pub fn code_bytes(&self) -> u8 {
        self.code_bytes.clamp(1, 4)
    }

    /// Byte length of one source code under the font's codespaces or legacy
    /// code shape.  Mixed Shift-JIS/GBK codes are one or two bytes; fixed
    /// two-byte shapes are always two.
    #[must_use]
    pub(crate) fn code_len_for(&self, code: u32) -> u8 {
        if self.has_codespaces() {
            let mut length = None;
            for range in &self.codespaces {
                if range.low <= code && code <= range.high {
                    length =
                        Some(length.map_or(range.bytes, |current: u8| current.max(range.bytes)));
                }
            }
            if let Some(length) = length {
                return length;
            }
        }
        match self.code_bytes() {
            2 => 2,
            3 | 4 => {
                if code > 0xff {
                    2
                } else {
                    1
                }
            }
            _ => 1,
        }
    }

    #[must_use]
    pub fn is_vertical(&self) -> bool {
        self.vertical
    }

    #[must_use]
    pub fn has_codespaces(&self) -> bool {
        !self.codespaces.is_empty()
    }

    /// The one-byte shape field stored in PSVC/PSPS/PSPC.  The high bit
    /// carries the vertical flag; extra codespace/origin metadata follows the
    /// width table in the current PSVC/PSPS/PSPC layouts.
    #[must_use]
    pub(crate) fn encoded_code_bytes(&self) -> u8 {
        self.code_bytes() | if self.vertical { 0x80 } else { 0 }
    }

    #[must_use]
    pub(crate) fn from_encoded_code_bytes(widths: Vec<f32>, default_width: f32, raw: u8) -> Self {
        Self::new_with_encoding(widths, default_width, raw & 0x7f, raw & 0x80 != 0)
    }

    #[must_use]
    pub fn width(&self, code: u16) -> f32 {
        self.width_for_code(u32::from(code))
    }

    /// Width lookup for arbitrary three-byte CMap source codes.
    #[must_use]
    pub fn width_for_code(&self, code: u32) -> f32 {
        if let Ok(index) = usize::try_from(code) {
            if let Some(width) = self.widths.get(index) {
                return *width;
            }
        }
        if let Ok(index) = self
            .width_overrides
            .binary_search_by_key(&code, |(candidate, _)| *candidate)
        {
            return self.width_overrides[index].1;
        }
        self.default_width
    }

    /// Horizontal width used only as the default vertical-origin x fallback.
    #[must_use]
    pub fn horizontal_width(&self, code: u32) -> f32 {
        if let Ok(index) = self
            .horizontal_width_overrides
            .binary_search_by_key(&code, |(candidate, _)| *candidate)
        {
            return self.horizontal_width_overrides[index].1;
        }
        self.default_horizontal_width
    }

    /// `(v1x, v1y)` in text-space units at font size 1.  A `/W2` entry is
    /// carried explicitly by `vertical_origins`; otherwise the fallback is
    /// half the horizontal width and the `/DW2` default y, matching the
    /// interpreter's `Font::vertical_origin` semantics.
    #[must_use]
    pub fn vertical_origin(&self, code: u32) -> (f32, f32) {
        if let Ok(index) = self
            .vertical_origins
            .binary_search_by_key(&code, |(candidate, _, _)| *candidate)
        {
            let (_, x, y) = self.vertical_origins[index];
            return (x, y);
        }
        (
            self.horizontal_width(code) / 2.0,
            self.default_vertical_origin_y,
        )
    }

    /// Splits raw source bytes into byte codes using either the embedded
    /// codespaces or the legacy code shape.  The VM and PDF lowering share
    /// this single splitter.
    pub(crate) fn split_codes<'a>(&'a self, bytes: &'a [u8]) -> FontCodes<'a> {
        FontCodes {
            bytes,
            pos: 0,
            kind: self.code_bytes(),
            codespaces: &self.codespaces,
        }
    }
}

/// Iterator over big-endian source codes for the font's code shape or
/// codespace ranges.
pub(crate) struct FontCodes<'a> {
    bytes: &'a [u8],
    pos: usize,
    kind: u8,
    codespaces: &'a [CodespaceRange],
}

impl Iterator for FontCodes<'_> {
    type Item = u32;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.bytes.len() {
            return None;
        }
        let length = if self.codespaces.is_empty() {
            let byte = self.bytes[self.pos];
            match self.kind {
                2 => 2,
                3 => {
                    if (0x81..=0x9f).contains(&byte) || (0xe0..=0xfc).contains(&byte) {
                        2
                    } else {
                        1
                    }
                }
                4 => {
                    if (0x81..=0xfe).contains(&byte) {
                        2
                    } else {
                        1
                    }
                }
                _ => 1,
            }
        } else {
            let mut length = 1usize;
            for range in self.codespaces {
                let size = usize::from(range.bytes);
                if self.pos + size <= self.bytes.len() && size > length {
                    let value = self.bytes[self.pos..self.pos + size]
                        .iter()
                        .fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
                    if range.low <= value && value <= range.high {
                        length = size;
                    }
                }
            }
            length
        };
        let end = (self.pos + length).min(self.bytes.len());
        let chunk = &self.bytes[self.pos..end];
        self.pos = end;
        Some(
            if self.codespaces.is_empty() && self.kind == 2 && chunk.len() == 1 {
                u32::from(chunk[0]) << 8
            } else {
                chunk
                    .iter()
                    .fold(0u32, |value, byte| (value << 8) | u32::from(*byte))
            },
        )
    }
}

fn collect_dict_save_ids(dict: &PsDict, live: &mut Vec<u32>, visited: &mut Vec<usize>) {
    let identity = dict.identity();
    if visited.contains(&identity) {
        return;
    }
    visited.push(identity);
    for value in dict.0.borrow().values() {
        collect_save_ids(value, live, visited);
    }
}

fn collect_save_ids(value: &Value, live: &mut Vec<u32>, visited: &mut Vec<usize>) {
    match value {
        Value::Save(id) => {
            if !live.contains(id) {
                live.push(*id);
            }
        }
        Value::Array(values) => {
            let identity = Arc::as_ptr(values) as usize;
            if visited.contains(&identity) {
                return;
            }
            visited.push(identity);
            for value in values.borrow().iter() {
                collect_save_ids(value, live, visited);
            }
        }
        Value::Dict(dict) => collect_dict_save_ids(dict, live, visited),
        _ => {}
    }
}

/// Terminal image codec (or mask stencil marker) of [`ImageSpec::data`].
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ImageFilter {
    #[default]
    Raw = 0,
    Dct = 1,
    Jpx = 2,
    Ccitt = 3,
    Jbig2 = 4,
    /// A one-bit PDF `/ImageMask` stencil normalized to 8-bit coverage.
    Mask = 5,
}

impl ImageFilter {
    #[must_use]
    pub fn from_u8(value: u8) -> Option<Self> {
        Some(match value {
            0 => Self::Raw,
            1 => Self::Dct,
            2 => Self::Jpx,
            3 => Self::Ccitt,
            4 => Self::Jbig2,
            5 => Self::Mask,
            _ => return None,
        })
    }

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Raw => "raw",
            Self::Dct => "dct",
            Self::Jpx => "jpx",
            Self::Ccitt => "ccitt",
            Self::Jbig2 => "jbig2",
            Self::Mask => "mask",
        }
    }
}

/// Coverage mask carried beside a compressed image codec payload when the
/// host decoder produces the base pixels.  `Coverage` data is row-major 8-bit
/// opacity (0 transparent, 255 opaque) at the mask's own dimensions (scaled
/// to the base image when composited); `Ranges` holds colour-key bounds
/// compared against decoded raw samples of `components` components at `bits`
/// bits per component.
#[derive(Clone, Debug, PartialEq)]
pub enum ImageAlphaKind {
    Coverage {
        width: u32,
        height: u32,
        data: Vec<u8>,
    },
    Ranges {
        bits: u8,
        components: u8,
        ranges: Vec<i64>,
    },
}

/// Optional alpha mask and `/Matte` correction accompanying a codec image.
#[derive(Clone, Debug, PartialEq)]
pub struct ImageAlphaMask {
    pub kind: ImageAlphaKind,
    /// RGB matte colour in 0..255 channel units.
    pub matte: Option<[f32; 3]>,
}

/// Host-supplied image samples for a numeric image id.  For [`ImageFilter::Raw`]
/// `data` is row-major packed 8-bit samples (`components` bytes per pixel);
/// for [`ImageFilter::Mask`] `components` is 1 and `data` is row-major 8-bit
/// coverage (0 transparent, 255 paints the current fill colour); for
/// DCT/JPX/CCITT/JBIG2 it is the codec payload after general-purpose filters,
/// for the host rasteriser to decode.  Codec images can carry `alpha` (a raw
/// `/SMask` or `/Mask` converted to coverage/ranges metadata) for hosts that
/// decode the base payload themselves.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImageSpec {
    pub width: u32,
    pub height: u32,
    pub components: u8,
    pub filter: ImageFilter,
    pub data: Vec<u8>,
    pub alpha: Option<ImageAlphaMask>,
}

/// Upper bound on texels retained for a raster (sampled/mesh) shading.  The
/// PDF parser already caps its sampling lattices (513x513 for type 1,
/// 512x512 for mesh); this guard also bounds serialized payloads.
pub(crate) const SHADING_RASTER_MAX_PIXELS: usize = 1 << 20;

#[derive(Clone, Debug, PartialEq)]
pub enum VmShadingKind {
    Axial {
        start: [f32; 2],
        end: [f32; 2],
    },
    Radial {
        start: [f32; 2],
        start_radius: f32,
        end: [f32; 2],
        end_radius: f32,
    },
    /// An image-backed shading (PDF types 1 and 4-7).  `bounds` and the
    /// shading's `matrix` are in shading space (points); `pixels` are
    /// row-major RGBA8 samples.  Row 0 is the bottom of `bounds` when
    /// `bottom_up` is true, otherwise the top.
    Raster {
        width: u32,
        height: u32,
        bottom_up: bool,
        bounds: [f32; 4],
        pixels: Arc<[u8]>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct VmShading {
    pub kind: VmShadingKind,
    pub matrix: [f32; 6],
    pub stops: Vec<(f32, [f32; 4])>,
    pub extend: [bool; 2],
    pub background: Option<[f32; 4]>,
    pub bbox: Option<[f32; 4]>,
}

/// Upper bound on painted commands retained inside one tiling-pattern cell.
pub(crate) const TILE_PATTERN_MAX_COMMANDS: usize = 65_536;

/// Graphics state attached to a tiling-pattern cell paint command.  The field
/// layout mirrors the JS render-bridge state snapshot so the Canvas2D tile
/// renderer can consume serialized commands directly.
#[derive(Clone, Debug, PartialEq)]
pub struct VmTileStyle {
    pub ctm: [f32; 6],
    pub fill: [f32; 8],
    pub stroke: [f32; 8],
    pub line_width: f32,
    pub miter_limit: f32,
    pub line_cap: f32,
    pub line_join: f32,
    pub dash_phase: f32,
    pub dash_count: u8,
    pub dash: [f32; 8],
    pub fill_alpha: f32,
    pub stroke_alpha: f32,
    pub blend_mode: f32,
    pub fill_profile: f32,
    pub stroke_profile: f32,
    pub render_intent: f32,
    pub black_point: f32,
    pub text: [f32; 13],
}

/// One host command of a tiling-pattern cell.  Path construction and
/// save/restore carry no style; paint, clip, text and image commands carry the
/// register snapshot captured at the VM instruction that emitted them.
#[derive(Clone, Debug, PartialEq)]
pub struct VmTileCommand {
    pub opcode: u16,
    pub args: [f32; 8],
    pub style: Option<VmTileStyle>,
}

/// A `/PatternType 1` tiling pattern lowered for the VM host: the cell's
/// paint commands are in pattern space, and `matrix` is the pattern `/Matrix`
/// that maps pattern space to the content stream's starting user space.
#[derive(Clone, Debug, PartialEq)]
pub struct VmPattern {
    pub matrix: [f32; 6],
    pub bbox: [f32; 4],
    pub x_step: f32,
    pub y_step: f32,
    pub colored: bool,
    pub commands: Vec<VmTileCommand>,
}

impl VmPattern {
    pub(crate) fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.commands.len()
                * (std::mem::size_of::<VmTileCommand>() + std::mem::size_of::<VmTileStyle>())
    }
}

/// An ExtGState soft-mask group lowered for the VM host.  Command styles carry
/// the mask form placement (form `/Matrix` composed with the CTM at `/SMask`
/// selection) so every command paints into the mask surface in page space.
#[derive(Clone, Debug, PartialEq)]
pub struct VmSoftMask {
    pub bbox: [f32; 4],
    pub luminosity: bool,
    pub backdrop: Option<[f32; 4]>,
    pub transfer: Option<[u8; 256]>,
    pub commands: Vec<VmTileCommand>,
}

impl VmSoftMask {
    pub(crate) fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.commands.len()
                * (std::mem::size_of::<VmTileCommand>() + std::mem::size_of::<VmTileStyle>())
    }
}

#[derive(Clone)]
struct ImageDecoderHandle(Arc<dyn Fn(&PsDict) -> Option<ImageSpec>>);

impl fmt::Debug for ImageDecoderHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ImageDecoderHandle")
    }
}

/// Explicit PostScript-style VM.  `G` is the host graphics/device state that
/// travels with every checkpoint (Type 4 uses `()`).
#[derive(Clone, Debug)]
pub struct Vm<G = ()> {
    mode: VmMode,
    program: Arc<PsProgram>,
    program_digest: Option<[u8; 32]>,
    operands: Vec<Value>,
    exec: Vec<ExecFrame>,
    dicts: Vec<PsDict>,
    dict_bindings: usize,
    saves: Vec<SaveFrame>,
    next_save: u32,
    host: G,
    gstates: Vec<G>,
    context: ContextRegisters,
    host_registers: HostRegisters,
    device_flags: u64,
    numeric_gstates: Vec<NumericGState>,
    host_commands: Vec<HostCommand>,
    fonts: Vec<(u32, FontMetrics)>,
    images: Vec<(u32, ImageSpec)>,
    image_decoder: Option<ImageDecoderHandle>,
    shadings: Vec<(u32, VmShading)>,
    patterns: Vec<(u32, VmPattern)>,
    soft_masks: Vec<(u32, VmSoftMask)>,
    metadata: VmPageMetadata,
    files: FileTable,
    pages_emitted: u32,
    step_limit: u64,
    debug_enabled: bool,
    sample_period: u32,
    breakpoints: Vec<u64>,
    skip_breakpoint: Option<u64>,
    watch_context: u32,
    watch_host: u64,
    watch_context_values: [f32; CONTEXT_REGISTER_COUNT],
    watch_host_values: [f32; HOST_REGISTER_COUNT],
    debug: DebugRegisters,
}

impl Vm<()> {
    pub fn new_type4() -> Vm<()> {
        let mut vm = Vm::with_host(());
        vm.mode = VmMode::Type4;
        vm
    }
}

impl<G: Default + Clone> Default for Vm<G> {
    fn default() -> Self {
        Self::with_host(G::default())
    }
}

impl<G: Clone> Vm<G> {
    pub fn with_host(host: G) -> Self {
        Self {
            mode: VmMode::PostScript,
            program: Arc::new(PsProgram::default()),
            program_digest: None,
            operands: Vec::new(),
            exec: Vec::new(),
            dicts: vec![PsDict::new()],
            dict_bindings: 0,
            saves: Vec::new(),
            next_save: 1,
            host,
            gstates: Vec::new(),
            context: ContextRegisters::default(),
            host_registers: HostRegisters::default(),
            device_flags: 0,
            numeric_gstates: Vec::new(),
            host_commands: Vec::new(),
            fonts: Vec::new(),
            images: Vec::new(),
            image_decoder: None,
            shadings: Vec::new(),
            patterns: Vec::new(),
            soft_masks: Vec::new(),
            metadata: VmPageMetadata::default(),
            files: FileTable::new(),
            pages_emitted: 0,
            step_limit: 10_000_000,
            debug_enabled: false,
            sample_period: 0,
            breakpoints: Vec::new(),
            skip_breakpoint: None,
            watch_context: 0,
            watch_host: 0,
            watch_context_values: [0.0; CONTEXT_REGISTER_COUNT],
            watch_host_values: [0.0; HOST_REGISTER_COUNT],
            debug: DebugRegisters::default(),
        }
    }

    pub fn mode(&self) -> VmMode {
        self.mode
    }

    pub fn operands(&self) -> &[Value] {
        &self.operands
    }

    pub fn page_count(&self) -> u32 {
        self.pages_emitted
    }

    pub fn host(&self) -> &G {
        &self.host
    }

    pub fn host_mut(&mut self) -> &mut G {
        &mut self.host
    }

    pub fn set_image_decoder(&mut self, decoder: Arc<dyn Fn(&PsDict) -> Option<ImageSpec>>) {
        self.image_decoder = Some(ImageDecoderHandle(decoder));
    }

    pub fn clear_image_decoder(&mut self) {
        self.image_decoder = None;
    }

    /// Reads one page/render context register.
    #[must_use]
    pub fn read_context(&self, register: ContextRegister) -> f32 {
        self.context.read(register)
    }

    /// Writes one page/render context register; the slot becomes present in
    /// checkpoints and page snapshots.
    pub fn write_context(&mut self, register: ContextRegister, value: f32) {
        self.context.write(register, value);
    }

    /// Clears every context register (the empty bank serializes to one byte).
    pub fn clear_context(&mut self) {
        self.context.reset();
    }

    #[must_use]
    pub fn context_registers(&self) -> &ContextRegisters {
        &self.context
    }

    /// Reads one numeric host/device register.
    #[must_use]
    pub fn read_host(&self, register: HostRegister) -> f32 {
        self.host_registers.read(register)
    }

    /// Writes one numeric host/device register; serialized with checkpoints
    /// and page snapshots.
    pub fn write_host(&mut self, register: HostRegister, value: f32) {
        self.host_registers.write(register, value);
    }

    pub fn clear_host(&mut self) {
        self.host_registers.reset();
    }

    /// Host renderer protocol is emitted in page-execution modes only; Type 4
    /// is the arithmetic/font mode and keeps a purely numeric command stream so
    /// JIT-compiled Type 4 programs stay byte-for-byte compatible.
    fn page_protocol(&self) -> bool {
        self.mode != VmMode::Type4
    }

    fn emit_paint_color(
        &mut self,
        fill: bool,
        space: f32,
        components: &[f32],
    ) -> Result<(), VmError> {
        if !self.page_protocol() {
            return Ok(());
        }
        let (space_op, color_op) = if fill {
            (
                HostCommandOpcode::SetFillColorSpace,
                HostCommandOpcode::SetFillColor,
            )
        } else {
            (
                HostCommandOpcode::SetStrokeColorSpace,
                HostCommandOpcode::SetStrokeColor,
            )
        };
        self.emit_host_command(space_op, &[space])?;
        let mut args = [0.0f32; 5];
        args[0] = space;
        for (slot, value) in args[1..].iter_mut().zip(components.iter()) {
            *slot = *value;
        }
        self.emit_host_command(color_op, &args)
    }

    fn emit_line_state(&mut self, opcode: HostCommandOpcode, value: f32) -> Result<(), VmError> {
        if self.page_protocol() {
            self.emit_host_command(opcode, &[value])?;
        }
        Ok(())
    }

    #[must_use]
    pub fn host_registers(&self) -> &HostRegisters {
        &self.host_registers
    }

    #[must_use]
    pub fn device_flags(&self) -> u64 {
        self.device_flags
    }

    pub fn set_device_flags(&mut self, flags: u64) {
        self.device_flags = flags;
    }

    #[must_use]
    pub fn host_command_count(&self) -> usize {
        self.host_commands.len()
    }

    #[must_use]
    pub fn host_commands(&self) -> &[HostCommand] {
        &self.host_commands
    }

    /// Drains pending numeric host commands, returning the old buffer.
    pub fn take_host_commands(&mut self) -> Vec<HostCommand> {
        std::mem::take(&mut self.host_commands)
    }

    /// Drains pending numeric host commands into `out`, preserving `out`'s
    /// allocation for hot-path page rendering.
    pub fn drain_host_commands(&mut self, out: &mut Vec<HostCommand>) {
        out.append(&mut self.host_commands);
    }

    /// Emits one numeric host command; bounded by [`HOST_COMMAND_LIMIT`].
    pub fn emit_host_command(
        &mut self,
        opcode: HostCommandOpcode,
        args: &[f32],
    ) -> Result<(), VmError> {
        self.emit_host_command_raw(HostCommand::new(opcode, args))
    }

    /// Emits one raw numeric host command; bounded by
    /// [`HOST_COMMAND_LIMIT`].
    pub fn emit_host_command_raw(&mut self, command: HostCommand) -> Result<(), VmError> {
        if self.host_commands.len() >= HOST_COMMAND_LIMIT {
            return Err(VmError::LimitExceeded);
        }
        self.host_commands.push(command);
        Ok(())
    }

    /// Number of live `save` frames (for diagnostics/tests).
    #[must_use]
    pub fn save_frame_count(&self) -> usize {
        self.saves.len()
    }

    /// Reclaims save frames that no reachable save object can restore.
    ///
    /// Save objects are ordinary values: a frame whose id is not reachable
    /// from the operand/dictionary/execution graph can never be a restore
    /// target.  Frames before the earliest reachable save are dropped; dict
    /// snapshots of unreachable later frames are released while their undo
    /// logs stay (they are still needed to restore to an earlier live frame).
    pub fn gc_saves(&mut self) {
        let mut live = Vec::new();
        let mut visited = Vec::new();
        for value in &self.operands {
            collect_save_ids(value, &mut live, &mut visited);
        }
        for dict in &self.dicts {
            collect_dict_save_ids(dict, &mut live, &mut visited);
        }
        for frame in &self.exec {
            if let ExecFrame::Forall { items, .. } = frame {
                for item in items.iter() {
                    collect_save_ids(item, &mut live, &mut visited);
                }
            }
        }
        let Some(position) = self.saves.iter().position(|frame| live.contains(&frame.id)) else {
            self.saves.clear();
            self.saves.shrink_to_fit();
            return;
        };
        if position > 0 {
            self.saves.drain(0..position);
            self.saves.shrink_to_fit();
        }
        for frame in &mut self.saves {
            if !live.contains(&frame.id) {
                frame.dicts.clear();
                frame.dicts.shrink_to_fit();
            }
        }
    }

    /// Registers or replaces host-supplied glyph metrics for a numeric font id.
    pub fn define_font(&mut self, font_id: u32, metrics: FontMetrics) {
        match self.fonts.binary_search_by_key(&font_id, |(id, _)| *id) {
            Ok(index) => self.fonts[index].1 = metrics,
            Err(index) => self.fonts.insert(index, (font_id, metrics)),
        }
    }

    pub fn remove_font(&mut self, font_id: u32) {
        if let Ok(index) = self.fonts.binary_search_by_key(&font_id, |(id, _)| *id) {
            self.fonts.remove(index);
        }
    }

    #[must_use]
    pub fn font_metrics(&self, font_id: u32) -> Option<&FontMetrics> {
        self.fonts
            .binary_search_by_key(&font_id, |(id, _)| *id)
            .ok()
            .map(|index| &self.fonts[index].1)
    }

    pub fn clear_fonts(&mut self) {
        self.fonts.clear();
    }

    /// Registers or replaces host-supplied image samples for a numeric id.
    pub fn define_image(&mut self, image_id: u32, image: ImageSpec) {
        match self.images.binary_search_by_key(&image_id, |(id, _)| *id) {
            Ok(index) => self.images[index].1 = image,
            Err(index) => self.images.insert(index, (image_id, image)),
        }
    }

    pub fn remove_image(&mut self, image_id: u32) {
        if let Ok(index) = self.images.binary_search_by_key(&image_id, |(id, _)| *id) {
            self.images.remove(index);
        }
    }

    #[must_use]
    pub fn image_spec(&self, image_id: u32) -> Option<&ImageSpec> {
        self.images
            .binary_search_by_key(&image_id, |(id, _)| *id)
            .ok()
            .map(|index| &self.images[index].1)
    }

    pub fn clear_images(&mut self) {
        self.images.clear();
    }

    pub fn define_shading(&mut self, shading_id: u32, shading: VmShading) {
        match self
            .shadings
            .binary_search_by_key(&shading_id, |(id, _)| *id)
        {
            Ok(index) => self.shadings[index].1 = shading,
            Err(index) => self.shadings.insert(index, (shading_id, shading)),
        }
    }

    pub fn remove_shading(&mut self, shading_id: u32) {
        if let Ok(index) = self
            .shadings
            .binary_search_by_key(&shading_id, |(id, _)| *id)
        {
            self.shadings.remove(index);
        }
    }

    #[must_use]
    pub fn shading_spec(&self, shading_id: u32) -> Option<&VmShading> {
        self.shadings
            .binary_search_by_key(&shading_id, |(id, _)| *id)
            .ok()
            .map(|index| &self.shadings[index].1)
    }

    #[must_use]
    pub fn shadings(&self) -> &[(u32, VmShading)] {
        &self.shadings
    }

    pub fn clear_shadings(&mut self) {
        self.shadings.clear();
    }

    pub(crate) fn restore_shadings(&mut self, shadings: Vec<(u32, VmShading)>) {
        self.shadings = shadings;
    }

    pub fn define_pattern(&mut self, pattern_id: u32, pattern: VmPattern) {
        match self
            .patterns
            .binary_search_by_key(&pattern_id, |(id, _)| *id)
        {
            Ok(index) => self.patterns[index].1 = pattern,
            Err(index) => self.patterns.insert(index, (pattern_id, pattern)),
        }
    }

    pub fn remove_pattern(&mut self, pattern_id: u32) {
        if let Ok(index) = self
            .patterns
            .binary_search_by_key(&pattern_id, |(id, _)| *id)
        {
            self.patterns.remove(index);
        }
    }

    #[must_use]
    pub fn pattern_spec(&self, pattern_id: u32) -> Option<&VmPattern> {
        self.patterns
            .binary_search_by_key(&pattern_id, |(id, _)| *id)
            .ok()
            .map(|index| &self.patterns[index].1)
    }

    #[must_use]
    pub fn patterns(&self) -> &[(u32, VmPattern)] {
        &self.patterns
    }

    pub fn clear_patterns(&mut self) {
        self.patterns.clear();
    }

    pub(crate) fn restore_patterns(&mut self, patterns: Vec<(u32, VmPattern)>) {
        self.patterns = patterns;
    }

    pub fn define_soft_mask(&mut self, mask_id: u32, mask: VmSoftMask) {
        match self
            .soft_masks
            .binary_search_by_key(&mask_id, |(id, _)| *id)
        {
            Ok(index) => self.soft_masks[index].1 = mask,
            Err(index) => self.soft_masks.insert(index, (mask_id, mask)),
        }
    }

    pub fn remove_soft_mask(&mut self, mask_id: u32) {
        if let Ok(index) = self
            .soft_masks
            .binary_search_by_key(&mask_id, |(id, _)| *id)
        {
            self.soft_masks.remove(index);
        }
    }

    #[must_use]
    pub fn soft_mask_spec(&self, mask_id: u32) -> Option<&VmSoftMask> {
        self.soft_masks
            .binary_search_by_key(&mask_id, |(id, _)| *id)
            .ok()
            .map(|index| &self.soft_masks[index].1)
    }

    #[must_use]
    pub fn soft_masks(&self) -> &[(u32, VmSoftMask)] {
        &self.soft_masks
    }

    pub fn clear_soft_masks(&mut self) {
        self.soft_masks.clear();
    }

    pub(crate) fn restore_soft_masks(&mut self, soft_masks: Vec<(u32, VmSoftMask)>) {
        self.soft_masks = soft_masks;
    }

    /// Colour/group metadata carried beside the resource tables.
    #[must_use]
    pub fn metadata(&self) -> &VmPageMetadata {
        &self.metadata
    }

    pub fn metadata_mut(&mut self) -> &mut VmPageMetadata {
        &mut self.metadata
    }

    pub fn set_metadata(&mut self, metadata: VmPageMetadata) {
        self.metadata = metadata;
    }

    /// Registers or replaces a sandboxed virtual file.  PostScript `file`
    /// only resolves names in this host table; no host filesystem path is
    /// ever opened.  Oversized files and tables past the bounded limits are
    /// rejected with [`VmError::LimitExceeded`].
    pub fn define_file(
        &mut self,
        name: &str,
        bytes: impl AsRef<[u8]>,
        readable: bool,
        writable: bool,
    ) -> Result<(), VmError> {
        self.files.define_file(name, bytes, readable, writable)
    }

    /// Returns the current bytes of a registered virtual file (including
    /// `%stdin`, `%stdout` and `%stderr`).
    pub fn file_contents(&self, name: &str) -> Option<&[u8]> {
        self.files.file_contents(name)
    }

    /// Returns whether a virtual file name is registered.
    pub fn file_exists(&self, name: &str) -> bool {
        self.files.file_exists(name)
    }

    /// Removes a host-registered virtual file and closes its open handles.
    pub fn remove_file(&mut self, name: &str) -> bool {
        self.files.remove_file(name)
    }

    /// Registered virtual file names in sorted order.
    #[must_use]
    pub fn file_names(&self) -> Vec<&str> {
        self.files.file_names()
    }

    /// Reads a byte range from a registered file without using a handle.
    pub fn read_file_at(
        &self,
        name: &str,
        offset: u64,
        max_len: usize,
    ) -> Result<Vec<u8>, VmError> {
        self.files.read_at(name, offset, max_len)
    }

    /// Writes bytes to a registered writable file at an explicit offset.
    pub fn write_file_at(&mut self, name: &str, offset: u64, bytes: &[u8]) -> Result<(), VmError> {
        self.files.write_at(name, offset, bytes)
    }

    /// Bytes written to the standard output stream so far.
    pub fn stdout_bytes(&self) -> &[u8] {
        self.file_contents(STDOUT_NAME).unwrap_or(&[])
    }

    /// Bytes written to the standard error stream so far.
    pub fn stderr_bytes(&self) -> &[u8] {
        self.file_contents(STDERR_NAME).unwrap_or(&[])
    }

    /// Alias for [`Self::file_contents`].
    pub fn file_bytes(&self, name: &str) -> Option<&[u8]> {
        self.file_contents(name)
    }

    /// Alias for [`Self::stdout_bytes`].
    pub fn stdout(&self) -> &[u8] {
        self.stdout_bytes()
    }

    /// Alias for [`Self::stderr_bytes`].
    pub fn stderr(&self) -> &[u8] {
        self.stderr_bytes()
    }

    /// Returns the full host-facing virtual file table.
    #[must_use]
    pub fn file_table(&self) -> &FileTable {
        &self.files
    }

    /// Mutable access to the host-facing virtual file table.
    pub fn file_table_mut(&mut self) -> &mut FileTable {
        &mut self.files
    }

    /// Replaces the complete virtual file table after validating its bounds
    /// and handle references.
    pub fn replace_file_table(&mut self, files: FileTable) -> Result<(), VmError> {
        files.validate()?;
        self.files = files;
        Ok(())
    }

    /// Encodes the virtual file table as a standalone `PSFT` v1 byte stream.
    pub fn export_file_table(&self) -> Result<Vec<u8>, CheckpointError> {
        self.files.encode()
    }

    /// Decodes and installs a standalone `PSFT` v1 file table.
    pub fn import_file_table(&mut self, bytes: &[u8]) -> Result<(), CheckpointError> {
        let table = FileTable::decode(bytes)?;
        self.files = table;
        Ok(())
    }

    pub(crate) fn set_file_table(&mut self, files: FileTable) {
        self.files = files;
    }

    pub(crate) fn reset_transient_page_state(&mut self) {
        self.debug_enabled = false;
        self.sample_period = 0;
        self.breakpoints.clear();
        self.skip_breakpoint = None;
        self.clear_watchpoints();
        self.reset_debug();
    }

    pub fn push(&mut self, value: Value) {
        self.operands.push(value);
    }

    pub fn pop(&mut self) -> Option<Value> {
        self.operands.pop()
    }

    pub fn read_control(&self, register: ControlRegister) -> u64 {
        match register {
            ControlRegister::StepLimit => self.step_limit,
            ControlRegister::DebugEnabled => u64::from(self.debug_enabled),
            ControlRegister::SamplePeriod => u64::from(self.sample_period),
            ControlRegister::HostCommandCount => self.host_commands.len() as u64,
            ControlRegister::DeviceFlags => self.device_flags,
        }
    }

    pub fn write_control(&mut self, register: ControlRegister, value: u64) -> Result<(), VmError> {
        match register {
            ControlRegister::StepLimit => self.step_limit = value,
            ControlRegister::DebugEnabled => self.debug_enabled = value != 0,
            ControlRegister::SamplePeriod => {
                self.sample_period = u32::try_from(value).unwrap_or(u32::MAX)
            }
            ControlRegister::HostCommandCount => {
                return Err(VmError::TypeMismatch(
                    "host_command_count is read-only".to_string(),
                ))
            }
            ControlRegister::DeviceFlags => self.device_flags = value,
        }
        Ok(())
    }

    pub fn read_debug(&self, register: DebugRegister) -> u64 {
        match register {
            DebugRegister::Steps => self.debug.steps,
            DebugRegister::StackDepth => self.operands.len() as u64,
            DebugRegister::StackPeak => u64::from(self.debug.stack_peak),
            DebugRegister::ExecutionDepth => self.exec.len() as u64,
            DebugRegister::DictDepth => self.dicts.len() as u64,
            DebugRegister::DictBindings => self.dict_bindings as u64,
            DebugRegister::PagesEmitted => u64::from(self.pages_emitted),
            DebugRegister::LastOpcode => u64::from(self.debug.last_opcode),
            DebugRegister::DictionaryLookups => self.debug.dictionary_lookups,
            DebugRegister::ProceduresEntered => self.debug.procedures_entered,
            DebugRegister::Errors => self.debug.errors,
            DebugRegister::CurrentProc => u64::from(self.debug.current_proc),
            DebugRegister::CurrentPc => u64::from(self.debug.current_pc),
            DebugRegister::TraceCount => self.debug.trace_total,
            DebugRegister::SampleCount => self.debug.sample_total,
            DebugRegister::BreakpointHits => self.debug.breakpoint_hits,
        }
    }

    /// Per-opcode execution count (opcode discriminants are u8; out-of-range
    /// values return 0).
    pub fn read_opcode_count(&self, opcode: u8) -> u64 {
        self.debug
            .opcode_counts
            .get(usize::from(opcode))
            .copied()
            .unwrap_or(0)
    }

    /// Last unhandled (or `stopped`) error report, if any.
    pub fn last_error(&self) -> Option<&VmErrorReport> {
        self.debug.last_error.as_ref()
    }

    /// Returns the retained trace ring in chronological order.
    pub fn trace(&self) -> Vec<TraceFrame> {
        let count = self.debug.trace_total.min(TRACE_CAPACITY as u64) as usize;
        let start = if self.debug.trace_total <= TRACE_CAPACITY as u64 {
            0
        } else {
            self.debug.trace_next
        };
        (0..count)
            .map(|offset| self.debug.trace[(start + offset) % TRACE_CAPACITY])
            .collect()
    }

    /// Returns retained sampler frames in chronological order.
    pub fn samples(&self) -> Vec<TraceFrame> {
        let count = self.debug.sample_total.min(SAMPLE_CAPACITY as u64) as usize;
        let start = if self.debug.sample_total <= SAMPLE_CAPACITY as u64 {
            0
        } else {
            self.debug.sample_next
        };
        (0..count)
            .map(|offset| self.debug.samples[(start + offset) % SAMPLE_CAPACITY])
            .collect()
    }

    pub fn reset_debug(&mut self) {
        self.debug = DebugRegisters::default();
    }

    /// Current source span for the last fetched instruction, when available.
    pub fn current_span(&self) -> Option<SourceSpan> {
        self.program
            .span(self.debug.current_proc, self.debug.current_pc)
    }

    /// Source span for an arbitrary IR location.
    pub fn source_span(&self, proc: u32, pc: u32) -> Option<SourceSpan> {
        self.program.span(proc, pc)
    }

    pub fn set_step_limit(&mut self, limit: u64) {
        self.step_limit = limit;
    }

    fn breakpoint_key(proc: u32, pc: u32) -> u64 {
        (u64::from(proc) << 32) | u64::from(pc)
    }

    pub fn set_breakpoint(&mut self, proc: u32, pc: u32) {
        let key = Self::breakpoint_key(proc, pc);
        if !self.breakpoints.contains(&key) {
            self.breakpoints.push(key);
        }
    }

    pub fn clear_breakpoint(&mut self, proc: u32, pc: u32) {
        let key = Self::breakpoint_key(proc, pc);
        self.breakpoints.retain(|candidate| *candidate != key);
        if self.skip_breakpoint == Some(key) {
            self.skip_breakpoint = None;
        }
    }

    pub fn clear_breakpoints(&mut self) {
        self.breakpoints.clear();
        self.skip_breakpoint = None;
    }

    pub fn breakpoints(&self) -> Vec<(u32, u32)> {
        self.breakpoints
            .iter()
            .map(|key| ((key >> 32) as u32, *key as u32))
            .collect()
    }

    /// Watches a context register; `run`/`step` stop after an instruction
    /// changes it.  Watchpoints are control-plane state (not serialized).
    pub fn set_context_watchpoint(&mut self, register: ContextRegister) {
        self.watch_context |= 1u32 << register.index();
        self.watch_context_values[register.index()] = self.context.read(register);
    }

    pub fn clear_context_watchpoint(&mut self, register: ContextRegister) {
        self.watch_context &= !(1u32 << register.index());
    }

    /// Watches a host register; `run`/`step` stop after an instruction
    /// changes it.
    pub fn set_host_watchpoint(&mut self, register: HostRegister) {
        self.watch_host |= 1u64 << register.index();
        self.watch_host_values[register.index()] = self.host_registers.read(register);
    }

    pub fn clear_host_watchpoint(&mut self, register: HostRegister) {
        self.watch_host &= !(1u64 << register.index());
    }

    pub fn clear_watchpoints(&mut self) {
        self.watch_context = 0;
        self.watch_host = 0;
    }

    #[must_use]
    pub fn context_watchpoints(&self) -> u32 {
        self.watch_context
    }

    #[must_use]
    pub fn host_watchpoints(&self) -> u64 {
        self.watch_host
    }

    fn refresh_watch_baseline(&mut self) {
        for register in ContextRegister::ALL {
            if self.watch_context & (1u32 << register.index()) != 0 {
                self.watch_context_values[register.index()] = self.context.read(register);
            }
        }
        for register in HostRegister::ALL {
            if self.watch_host & (1u64 << register.index()) != 0 {
                self.watch_host_values[register.index()] = self.host_registers.read(register);
            }
        }
    }

    fn watch_changed(&mut self) -> bool {
        let mut changed = false;
        for register in ContextRegister::ALL {
            let index = register.index();
            if self.watch_context & (1u32 << index) != 0 {
                let value = self.context.read(register);
                if value.to_bits() != self.watch_context_values[index].to_bits() {
                    self.watch_context_values[index] = value;
                    changed = true;
                }
            }
        }
        for register in HostRegister::ALL {
            let index = register.index();
            if self.watch_host & (1u64 << index) != 0 {
                let value = self.host_registers.read(register);
                if value.to_bits() != self.watch_host_values[index].to_bits() {
                    self.watch_host_values[index] = value;
                    changed = true;
                }
            }
        }
        changed
    }

    /// Compiles and pushes a program onto the execution stack.
    pub fn push_program(&mut self, tokens: &[PsToken]) {
        let program = compile_program(tokens);
        self.push_compiled(program);
    }

    /// Creates an independent VM for one compiled program (for example an
    /// original-text side and a translated-text side of the same document).
    /// IR is immutable/shared; stacks, dictionaries, host state and
    /// checkpoints belong to this VM only.
    pub fn with_program(host: G, program: Arc<PsProgram>, mode: VmMode) -> Self {
        let mut vm = Self::with_host(host);
        vm.mode = mode;
        vm.push_compiled(program);
        vm
    }

    /// Pushes an already compiled program without recompiling.
    ///
    /// The content digest is cached when the same shared program Arc is
    /// pushed repeatedly (the Type 4 batch loop does this once per sample), so
    /// batch shading does not re-hash the entire IR on every sample.
    pub fn push_compiled(&mut self, program: Arc<PsProgram>) {
        if self.program_digest.is_none() || !Arc::ptr_eq(&self.program, &program) {
            self.program_digest = Some(program_digest(&program));
        }
        self.program = program;
        let entry = self.program.entry();
        self.push_proc(entry, 1);
    }

    pub fn checkpoint(&self) -> VmCheckpoint<G>
    where
        G: Clone,
    {
        VmCheckpoint {
            mode: self.mode,
            program: Arc::clone(&self.program),
            operands: self.operands.iter().map(Value::snapshot).collect(),
            exec: self.exec.clone(),
            dicts: self.dicts.iter().map(PsDict::snapshot).collect(),
            dict_bindings: self.dict_bindings,
            saves: self
                .saves
                .iter()
                .map(|frame| SaveFrame {
                    id: frame.id,
                    dicts: frame.dicts.iter().map(PsDict::snapshot).collect(),
                    files: frame.files.clone(),
                    undo: frame.undo.iter().map(Undo::snapshot).collect(),
                })
                .collect(),
            next_save: self.next_save,
            host: self.host.clone(),
            gstates: self.gstates.clone(),
            context: self.context.clone(),
            host_registers: self.host_registers.clone(),
            device_flags: self.device_flags,
            numeric_gstates: self.numeric_gstates.clone(),
            host_commands: self.host_commands.clone(),
            fonts: self.fonts.clone(),
            images: self.images.clone(),
            shadings: self.shadings.clone(),
            patterns: self.patterns.clone(),
            soft_masks: self.soft_masks.clone(),
            metadata: self.metadata.clone(),
            files: self.files.clone(),
            pages_emitted: self.pages_emitted,
            step_limit: self.step_limit,
            debug_enabled: self.debug_enabled,
            sample_period: self.sample_period,
            breakpoints: self.breakpoints.clone(),
            debug: self.debug.clone(),
        }
    }

    pub fn restore_checkpoint(&mut self, checkpoint: VmCheckpoint<G>) {
        self.mode = checkpoint.mode;
        self.program = checkpoint.program;
        self.program_digest = None;
        self.operands = checkpoint.operands;
        self.exec = checkpoint.exec;
        self.dicts = checkpoint.dicts;
        self.dict_bindings = checkpoint.dict_bindings;
        self.saves = checkpoint.saves;
        self.next_save = checkpoint.next_save;
        self.host = checkpoint.host;
        self.gstates = checkpoint.gstates;
        self.context = checkpoint.context;
        self.host_registers = checkpoint.host_registers;
        self.device_flags = checkpoint.device_flags;
        self.numeric_gstates = checkpoint.numeric_gstates;
        self.host_commands = checkpoint.host_commands;
        self.fonts = checkpoint.fonts;
        self.images = checkpoint.images;
        self.shadings = checkpoint.shadings;
        self.patterns = checkpoint.patterns;
        self.soft_masks = checkpoint.soft_masks;
        self.metadata = checkpoint.metadata;
        self.files = checkpoint.files;
        self.pages_emitted = checkpoint.pages_emitted;
        self.step_limit = checkpoint.step_limit;
        self.debug_enabled = checkpoint.debug_enabled;
        self.sample_period = checkpoint.sample_period;
        self.breakpoints = checkpoint.breakpoints;
        self.skip_breakpoint = None;
        self.debug = checkpoint.debug;
    }

    pub fn run(&mut self) -> Result<RunOutcome, VmError> {
        let limit = if self.step_limit == 0 {
            u64::MAX
        } else {
            self.step_limit
        };
        self.run_limited(limit)
    }

    /// Runs until completion, `showpage`, breakpoint, or `limit` executed
    /// instructions.
    pub fn run_limited(&mut self, limit: u64) -> Result<RunOutcome, VmError> {
        self.run_limited_counted(limit).0
    }

    /// [`Self::run_limited`] that also reports how many instructions ran, so
    /// shading sampling can enforce a cumulative budget across many samples.
    fn run_limited_counted(&mut self, limit: u64) -> (Result<RunOutcome, VmError>, u64) {
        let mut steps = 0u64;
        self.refresh_watch_baseline();
        loop {
            if steps >= limit {
                return (Err(VmError::LimitExceeded), steps);
            }
            let Some(inst) = self.next_inst() else {
                return (Ok(RunOutcome::Completed), steps);
            };
            if !self.breakpoints.is_empty() {
                let location = Self::breakpoint_key(self.debug.current_proc, self.debug.current_pc);
                if self.breakpoints.contains(&location) {
                    if self.skip_breakpoint == Some(location) {
                        self.skip_breakpoint = None;
                    } else {
                        self.skip_breakpoint = Some(location);
                        self.rewind_current();
                        if self.debug_enabled {
                            self.debug.breakpoint_hits =
                                self.debug.breakpoint_hits.saturating_add(1);
                        }
                        return (Ok(RunOutcome::Breakpoint), steps);
                    }
                } else {
                    self.skip_breakpoint = None;
                }
            }
            steps += 1;
            match self.execute_fetched(inst) {
                Ok(true) => return (Ok(RunOutcome::PageBoundary), steps),
                Ok(false) => {}
                Err(error) => return (Err(error), steps),
            }
            if (self.watch_context != 0 || self.watch_host != 0) && self.watch_changed() {
                return (Ok(RunOutcome::Breakpoint), steps);
            }
        }
    }

    /// Executes exactly one instruction (ignoring PC breakpoints).
    pub fn step(&mut self) -> Result<StepOutcome, VmError> {
        self.skip_breakpoint = None;
        self.refresh_watch_baseline();
        let Some(inst) = self.next_inst() else {
            return Ok(StepOutcome::Completed);
        };
        if self.execute_fetched(inst)? {
            return Ok(StepOutcome::PageBoundary);
        }
        if (self.watch_context != 0 || self.watch_host != 0) && self.watch_changed() {
            return Ok(StepOutcome::Breakpoint);
        }
        Ok(StepOutcome::Executed)
    }

    fn rewind_current(&mut self) {
        match self.exec.last_mut() {
            Some(ExecFrame::Proc { pc, .. }) | Some(ExecFrame::Loop { pc, .. }) if *pc > 0 => {
                *pc -= 1;
            }
            _ => {}
        }
    }

    /// Executes one fetched instruction: debug trace/sampling, execution and
    /// error/stopped handling.  Returns true on `showpage`.
    fn execute_fetched(&mut self, inst: Inst) -> Result<bool, VmError> {
        if self.debug_enabled {
            self.debug.steps = self.debug.steps.saturating_add(1);
            let decoded = inst.decode();
            let opcode = match decoded {
                InstKind::Op(op) => op as u8,
                InstKind::Number(_) => 250,
                InstKind::LiteralName(_) => 251,
                InstKind::Name(_) => 252,
                InstKind::String(_) => 253,
                InstKind::Proc(_) => 254,
            };
            self.debug.last_opcode = opcode;
            if let InstKind::Op(op) = decoded {
                let index = op as usize;
                if index < OPCODE_COUNT {
                    self.debug.opcode_counts[index] =
                        self.debug.opcode_counts[index].saturating_add(1);
                }
            }
            let frame = TraceFrame {
                step: self.debug.steps,
                proc: self.debug.current_proc,
                pc: self.debug.current_pc,
                opcode,
                stack_depth: u16::try_from(self.operands.len()).unwrap_or(u16::MAX),
            };
            let write = self.debug.trace_next;
            self.debug.trace[write] = frame;
            self.debug.trace_next = (write + 1) % TRACE_CAPACITY;
            self.debug.trace_total = self.debug.trace_total.saturating_add(1);
            if self.sample_period > 0 && self.debug.steps % u64::from(self.sample_period) == 0 {
                let write = self.debug.sample_next;
                self.debug.samples[write] = frame;
                self.debug.sample_next = (write + 1) % SAMPLE_CAPACITY;
                self.debug.sample_total = self.debug.sample_total.saturating_add(1);
            }
        }
        match self.execute_inst(inst) {
            Ok(boundary) => {
                if !boundary && self.debug_enabled {
                    self.update_stack_peak();
                }
                Ok(boundary)
            }
            Err(VmError::LimitExceeded) => Err(VmError::LimitExceeded),
            Err(error) => {
                if self.debug_enabled {
                    self.debug.errors = self.debug.errors.saturating_add(1);
                    self.debug.last_error = Some(VmErrorReport {
                        error: error.clone(),
                        proc: self.debug.current_proc,
                        pc: self.debug.current_pc,
                        step: self.debug.steps,
                        stack_depth: self.operands.len() as u32,
                        execution_depth: self.exec.len() as u32,
                        source: self
                            .program
                            .span(self.debug.current_proc, self.debug.current_pc),
                    });
                }
                if self.unwind_to_stopped() {
                    self.operands.push(Value::Bool(true));
                    self.update_stack_peak();
                    Ok(false)
                } else {
                    Err(error)
                }
            }
        }
    }

    fn update_stack_peak(&mut self) {
        if self.debug_enabled {
            let len = self.operands.len() as u32;
            if len > self.debug.stack_peak {
                self.debug.stack_peak = len;
            }
        }
    }

    fn unwind_to_stopped(&mut self) -> bool {
        let Some(position) = self
            .exec
            .iter()
            .rposition(|frame| matches!(frame, ExecFrame::Stopped))
        else {
            return false;
        };
        self.exec.truncate(position);
        true
    }

    fn next_inst(&mut self) -> Option<Inst> {
        let Self {
            exec,
            operands,
            program,
            debug,
            ..
        } = self;
        loop {
            let frame = exec.last_mut()?;
            match frame {
                ExecFrame::Proc {
                    proc,
                    pc,
                    remaining,
                } => {
                    let proc_id = *proc;
                    let pc_now = *pc;
                    if let Some(inst) = program.instruction(proc_id, pc_now) {
                        debug.current_proc = proc_id;
                        debug.current_pc = pc_now;
                        *pc += 1;
                        return Some(inst);
                    }
                    if *remaining > 1 {
                        *remaining -= 1;
                        *pc = 0;
                    } else {
                        exec.pop();
                    }
                }
                ExecFrame::Loop { proc, pc } => {
                    let proc_id = *proc;
                    let pc_now = *pc;
                    if let Some(inst) = program.instruction(proc_id, pc_now) {
                        debug.current_proc = proc_id;
                        debug.current_pc = pc_now;
                        *pc += 1;
                        return Some(inst);
                    }
                    *pc = 0;
                }
                ExecFrame::Forall {
                    items,
                    stride,
                    next,
                    proc,
                } => {
                    let start = (*next as usize).saturating_mul(*stride as usize);
                    if start < items.len() {
                        let take = (*stride as usize).min(items.len() - start);
                        for value in &items[start..start + take] {
                            operands.push(value.clone());
                        }
                        *next = next.saturating_add(1);
                        let proc = *proc;
                        exec.push(ExecFrame::Proc {
                            proc,
                            pc: 0,
                            remaining: 1,
                        });
                    } else {
                        exec.pop();
                    }
                }
                ExecFrame::For {
                    current,
                    step,
                    limit,
                    proc,
                } => {
                    let active = if *step >= 0.0 {
                        *current <= *limit
                    } else {
                        *current >= *limit
                    };
                    if *step != 0.0 && active {
                        operands.push(Value::Number(*current));
                        *current += *step;
                        let proc = *proc;
                        exec.push(ExecFrame::Proc {
                            proc,
                            pc: 0,
                            remaining: 1,
                        });
                    } else {
                        exec.pop();
                    }
                }
                ExecFrame::Stopped => {
                    exec.pop();
                    operands.push(Value::Bool(false));
                }
            }
        }
    }

    fn push_proc(&mut self, proc: u32, remaining: u32) {
        if remaining == 0 || proc == EMPTY_PROC {
            return;
        }
        if self.debug_enabled {
            self.debug.procedures_entered = self.debug.procedures_entered.saturating_add(1);
        }
        self.exec.push(ExecFrame::Proc {
            proc,
            pc: 0,
            remaining,
        });
    }

    fn execute_inst(&mut self, inst: Inst) -> Result<bool, VmError> {
        match inst.decode() {
            InstKind::Number(id) => {
                let value = self.program.number(id).unwrap_or(0.0);
                self.operands.push(Value::Number(value));
            }
            InstKind::Op(op) => return self.execute_op_or_shadowed(op),
            InstKind::Proc(proc) => self.operands.push(Value::Exec(proc)),
            InstKind::LiteralName(id) => {
                let name = self.program.name(id).unwrap_or("").to_string();
                self.operands.push(Value::Name(Arc::from(name)));
            }
            InstKind::String(id) => {
                let bytes = self.program.string(id).unwrap_or(&[]).to_vec();
                self.operands.push(Value::string(bytes));
            }
            InstKind::Name(id) => {
                let name = self.program.name(id).unwrap_or("").to_string();
                return self.execute_dynamic_name(&name);
            }
        }
        Ok(false)
    }

    fn has_dict_bindings(&self) -> bool {
        self.dict_bindings != 0
    }

    fn lookup_dict(&mut self, name: &str) -> Option<Value> {
        if self.debug_enabled {
            self.debug.dictionary_lookups = self.debug.dictionary_lookups.saturating_add(1);
        }
        self.dicts.iter().rev().find_map(|dict| dict.get(name))
    }

    fn execute_op_or_shadowed(&mut self, op: OpCode) -> Result<bool, VmError> {
        if self.has_dict_bindings() {
            if let Some(value) = self.lookup_dict(op.name()) {
                return self.push_or_exec(value);
            }
        }
        self.execute_op(op)
    }

    fn execute_dynamic_name(&mut self, name: &str) -> Result<bool, VmError> {
        if self.has_dict_bindings() {
            if let Some(value) = self.lookup_dict(name) {
                return self.push_or_exec(value);
            }
        }
        if is_file_operator(name) {
            if self.mode == VmMode::Type4 {
                return Ok(false);
            }
            return self.execute_file_operator(name);
        }
        if name == "showimageid" {
            return self.execute_show_image();
        }
        if name == "showshading" {
            return self.execute_show_shading();
        }
        if name == "setfillshading" {
            return self.execute_set_shading_pattern(true);
        }
        if name == "setstrokeshading" {
            return self.execute_set_shading_pattern(false);
        }
        if name == "setfillpattern" {
            return self.execute_set_pattern(true);
        }
        if name == "setstrokepattern" {
            return self.execute_set_pattern(false);
        }
        if self.mode != VmMode::Type4 && name == "null" {
            self.operands.push(Value::Null);
            return Ok(false);
        }
        if self.mode != VmMode::Type4
            && matches!(
                name,
                "getinterval"
                    | "putinterval"
                    | "search"
                    | "anchorsearch"
                    | "string"
                    | "cvn"
                    | "concatstrings"
                    | "aload"
                    | "astore"
            )
        {
            return self.execute_string_operator(name);
        }
        if name == "setsoftmask" {
            return self.execute_set_soft_mask();
        }
        if name == "clearsoftmask" {
            return self.execute_clear_soft_mask();
        }
        if name == "begingroup" {
            return self.execute_begin_group();
        }
        if name == "endgroup" {
            return self.execute_end_group();
        }
        if name == "fillstroke" {
            return self.execute_fill_stroke(false);
        }
        if name == "eofillstroke" {
            return self.execute_fill_stroke(true);
        }
        if name == "image" {
            return self.execute_image();
        }
        if let Some(op) = OpCode::from_name(name) {
            return self.execute_op(op);
        }
        if self.mode == VmMode::Type4 {
            Ok(false)
        } else {
            Err(VmError::Undefined(name.to_string()))
        }
    }

    fn execute_name(&mut self, name: &str) -> Result<bool, VmError> {
        if self.has_dict_bindings() {
            if let Some(value) = self.lookup_dict(name) {
                return self.push_or_exec(value);
            }
        }
        if is_file_operator(name) {
            if self.mode == VmMode::Type4 {
                return Ok(false);
            }
            return self.execute_file_operator(name);
        }
        if self.mode != VmMode::Type4 && name == "null" {
            self.operands.push(Value::Null);
            return Ok(false);
        }
        if self.mode != VmMode::Type4
            && matches!(
                name,
                "getinterval"
                    | "putinterval"
                    | "search"
                    | "anchorsearch"
                    | "string"
                    | "cvn"
                    | "concatstrings"
                    | "aload"
                    | "astore"
            )
        {
            return self.execute_string_operator(name);
        }
        if name == "setsoftmask" {
            return self.execute_set_soft_mask();
        }
        if name == "clearsoftmask" {
            return self.execute_clear_soft_mask();
        }
        if name == "begingroup" {
            return self.execute_begin_group();
        }
        if name == "endgroup" {
            return self.execute_end_group();
        }
        if name == "fillstroke" {
            return self.execute_fill_stroke(false);
        }
        if name == "eofillstroke" {
            return self.execute_fill_stroke(true);
        }
        if let Some(op) = OpCode::from_name(name) {
            return self.execute_op(op);
        }
        if self.mode == VmMode::Type4 {
            Ok(false)
        } else {
            Err(VmError::Undefined(name.to_string()))
        }
    }

    fn pop_file_string(&mut self, operator: &str) -> Result<Vec<u8>, VmError> {
        match self.operands.pop() {
            Some(Value::String(bytes)) => Ok(bytes.borrow().clone()),
            Some(_) => Err(VmError::TypeMismatch(operator.to_string())),
            None => Err(VmError::StackUnderflow(operator.to_string())),
        }
    }

    fn pop_file_name(&mut self, operator: &str) -> Result<String, VmError> {
        let bytes = self.pop_file_string(operator)?;
        String::from_utf8(bytes).map_err(|error| {
            VmError::UndefinedFilename(String::from_utf8_lossy(error.as_bytes()).into_owned())
        })
    }

    fn pop_file_handle(&mut self, operator: &str) -> Result<u32, VmError> {
        match self.operands.pop() {
            Some(value) => {
                file_handle_id(&value).ok_or_else(|| VmError::TypeMismatch(operator.to_string()))
            }
            None => Err(VmError::StackUnderflow(operator.to_string())),
        }
    }

    fn pop_file_target(&mut self, operator: &str) -> Result<(u32, Value), VmError> {
        let target = match self.operands.pop() {
            Some(value @ Value::String(_)) => value,
            Some(_) => return Err(VmError::TypeMismatch(operator.to_string())),
            None => return Err(VmError::StackUnderflow(operator.to_string())),
        };
        let handle = self.pop_file_handle(operator)?;
        Ok((handle, target))
    }

    fn checked_index(&self, operator: &str, index: f32) -> Result<usize, VmError> {
        if self.mode != VmMode::Type4 && (!index.is_finite() || index.fract() != 0.0 || index < 0.0)
        {
            return Err(VmError::RangeError(operator.to_string()));
        }
        if !index.is_finite() {
            return Err(VmError::RangeError(operator.to_string()));
        }
        let index = if self.mode == VmMode::Type4 {
            index.max(0.0).trunc()
        } else {
            index
        };
        if index > usize::MAX as f32 {
            return Err(VmError::RangeError(operator.to_string()));
        }
        Ok(index as usize)
    }

    fn pop_count(&mut self, operator: &str) -> Result<usize, VmError> {
        let value = self.pop_number(operator)?;
        if !value.is_finite() || value.fract() != 0.0 || value < 0.0 || value > 16_777_216.0 {
            return Err(VmError::RangeError(operator.to_string()));
        }
        Ok(value as usize)
    }

    fn execute_string_operator(&mut self, operator: &str) -> Result<bool, VmError> {
        match operator {
            "string" => {
                let count = self.pop_count(operator)?;
                self.operands.push(Value::string(vec![0; count]));
            }
            "aload" => {
                let array = match self.operands.pop() {
                    Some(Value::Array(array)) => array,
                    Some(_) => return Err(VmError::TypeMismatch(operator.to_string())),
                    None => return Err(VmError::StackUnderflow(operator.to_string())),
                };
                let values = array.borrow().clone();
                for value in values {
                    self.operands.push(value);
                }
                self.operands.push(Value::Array(array));
            }
            "astore" => {
                let array = match self.operands.pop() {
                    Some(Value::Array(array)) => array,
                    Some(_) => return Err(VmError::TypeMismatch(operator.to_string())),
                    None => return Err(VmError::StackUnderflow(operator.to_string())),
                };
                let length = array.borrow().len();
                if self.operands.len() < length {
                    return Err(VmError::StackUnderflow(operator.to_string()));
                }
                let start = self.operands.len() - length;
                {
                    let mut values = array.borrow_mut();
                    for (slot, value) in values.iter_mut().zip(self.operands.drain(start..)) {
                        *slot = value;
                    }
                }
                self.operands.push(Value::Array(array));
            }
            "cvn" => {
                let bytes = match self.operands.pop() {
                    Some(Value::String(bytes)) => bytes.borrow().clone(),
                    Some(_) => return Err(VmError::TypeMismatch(operator.to_string())),
                    None => return Err(VmError::StackUnderflow(operator.to_string())),
                };
                let name = String::from_utf8_lossy(&bytes).into_owned();
                self.operands.push(Value::Name(Arc::from(name)));
            }
            "concatstrings" => {
                let second = match self.operands.pop() {
                    Some(Value::String(bytes)) => bytes.borrow().clone(),
                    Some(_) => return Err(VmError::TypeMismatch(operator.to_string())),
                    None => return Err(VmError::StackUnderflow(operator.to_string())),
                };
                let mut first = match self.operands.pop() {
                    Some(Value::String(bytes)) => bytes.borrow().clone(),
                    Some(_) => return Err(VmError::TypeMismatch(operator.to_string())),
                    None => return Err(VmError::StackUnderflow(operator.to_string())),
                };
                first.extend_from_slice(&second);
                self.operands.push(Value::string(first));
            }
            "getinterval" => {
                let count = self.pop_count(operator)?;
                let index = self.pop_count(operator)?;
                let container = match self.operands.pop() {
                    Some(value @ Value::String(_)) | Some(value @ Value::Array(_)) => value,
                    Some(_) => return Err(VmError::TypeMismatch(operator.to_string())),
                    None => return Err(VmError::StackUnderflow(operator.to_string())),
                };
                let end = index
                    .checked_add(count)
                    .ok_or_else(|| VmError::RangeError(operator.to_string()))?;
                match container {
                    Value::String(bytes) => {
                        let bytes = bytes.borrow();
                        if end > bytes.len() {
                            return Err(VmError::RangeError(operator.to_string()));
                        }
                        self.operands
                            .push(Value::string(bytes[index..end].to_vec()));
                    }
                    Value::Array(values) => {
                        let values = values.borrow();
                        if end > values.len() {
                            return Err(VmError::RangeError(operator.to_string()));
                        }
                        self.operands.push(Value::Array(Arc::new(RefCell::new(
                            values[index..end].to_vec(),
                        ))));
                    }
                    _ => unreachable!("container validated above"),
                }
            }
            "putinterval" => {
                let source = match self.operands.pop() {
                    Some(value @ Value::String(_)) | Some(value @ Value::Array(_)) => value,
                    Some(_) => return Err(VmError::TypeMismatch(operator.to_string())),
                    None => return Err(VmError::StackUnderflow(operator.to_string())),
                };
                let index = self.pop_count(operator)?;
                let target = match self.operands.pop() {
                    Some(value @ Value::String(_)) | Some(value @ Value::Array(_)) => value,
                    Some(_) => return Err(VmError::TypeMismatch(operator.to_string())),
                    None => return Err(VmError::StackUnderflow(operator.to_string())),
                };
                match (target, source) {
                    (Value::String(target), Value::String(source)) => {
                        let source = source.borrow();
                        let mut target = target.borrow_mut();
                        let end = index
                            .checked_add(source.len())
                            .ok_or_else(|| VmError::RangeError(operator.to_string()))?;
                        if end > target.len() {
                            return Err(VmError::RangeError(operator.to_string()));
                        }
                        target[index..end].copy_from_slice(&source);
                    }
                    (Value::Array(target), Value::Array(source)) => {
                        let source = source.borrow();
                        let mut target = target.borrow_mut();
                        let end = index
                            .checked_add(source.len())
                            .ok_or_else(|| VmError::RangeError(operator.to_string()))?;
                        if end > target.len() {
                            return Err(VmError::RangeError(operator.to_string()));
                        }
                        target[index..end].clone_from_slice(&source);
                    }
                    _ => return Err(VmError::TypeMismatch(operator.to_string())),
                }
            }
            "search" | "anchorsearch" => {
                let seek = match self.operands.pop() {
                    Some(Value::String(bytes)) => bytes.borrow().clone(),
                    Some(_) => return Err(VmError::TypeMismatch(operator.to_string())),
                    None => return Err(VmError::StackUnderflow(operator.to_string())),
                };
                let string = match self.operands.pop() {
                    Some(Value::String(bytes)) => bytes,
                    Some(_) => return Err(VmError::TypeMismatch(operator.to_string())),
                    None => return Err(VmError::StackUnderflow(operator.to_string())),
                };
                let haystack = string.borrow().clone();
                let position = if operator == "anchorsearch" {
                    haystack.starts_with(&seek).then_some(0)
                } else {
                    if seek.is_empty() {
                        Some(0)
                    } else {
                        haystack
                            .windows(seek.len())
                            .position(|window| window == seek.as_slice())
                    }
                };
                let Some(position) = position else {
                    self.operands.push(Value::String(string));
                    self.operands.push(Value::Bool(false));
                    return Ok(false);
                };
                let end = position + seek.len();
                self.operands.push(Value::string(haystack[end..].to_vec()));
                self.operands.push(Value::string(seek));
                if operator == "search" {
                    self.operands
                        .push(Value::string(haystack[..position].to_vec()));
                }
                self.operands.push(Value::Bool(true));
            }
            _ => unreachable!("string operator name validated above"),
        }
        Ok(false)
    }

    fn execute_file_operator(&mut self, operator: &str) -> Result<bool, VmError> {
        match operator {
            "file" => {
                let access = self.pop_file_string(operator)?;
                let name = self.pop_file_name(operator)?;
                let access = std::str::from_utf8(&access).map_err(|_| {
                    VmError::InvalidAccess("file access string is not UTF-8".to_string())
                })?;
                let id = self.files.open_handle(name, access)?;
                self.operands.push(file_handle_value(id));
            }
            "closefile" => {
                let id = self.pop_file_handle(operator)?;
                self.files.close_handle(id)?;
            }
            "read" => {
                let id = self.pop_file_handle(operator)?;
                match self.files.read_byte(id)? {
                    Some(byte) => {
                        self.operands.push(Value::Number(f32::from(byte)));
                        self.operands.push(Value::Bool(true));
                    }
                    None => self.operands.push(Value::Bool(false)),
                }
            }
            "readstring" => {
                let (id, target) = self.pop_file_target(operator)?;
                let Value::String(target) = target else {
                    unreachable!("pop_file_target validated string")
                };
                let max_len = target.borrow().len();
                if max_len == 0 {
                    return Err(VmError::RangeError(operator.to_string()));
                }
                let bytes = self.files.read_upto(id, max_len)?;
                let filled = bytes.len() == max_len;
                {
                    let mut buffer = target.borrow_mut();
                    buffer[..bytes.len()].copy_from_slice(&bytes);
                }
                self.operands.push(Value::string(bytes));
                self.operands.push(Value::Bool(filled));
            }
            "readline" => {
                let (id, target) = self.pop_file_target(operator)?;
                let Value::String(target) = target else {
                    unreachable!("pop_file_target validated string")
                };
                let max_len = target.borrow().len();
                if max_len == 0 {
                    return Err(VmError::RangeError(operator.to_string()));
                }
                let (line, newline) = self.files.read_line(id, max_len)?;
                {
                    let mut buffer = target.borrow_mut();
                    buffer[..line.len()].copy_from_slice(&line);
                }
                self.operands.push(Value::string(line));
                self.operands.push(Value::Bool(newline));
            }
            "readhexstring" => {
                let (id, target) = self.pop_file_target(operator)?;
                let Value::String(target) = target else {
                    unreachable!("pop_file_target validated string")
                };
                let max_len = target.borrow().len();
                if max_len == 0 {
                    return Err(VmError::RangeError(operator.to_string()));
                }
                let (bytes, filled) = self.files.read_hex(id, max_len)?;
                {
                    let mut buffer = target.borrow_mut();
                    buffer[..bytes.len()].copy_from_slice(&bytes);
                }
                self.operands.push(Value::string(bytes));
                self.operands.push(Value::Bool(filled));
            }
            "write" => {
                let value = match self.operands.pop() {
                    Some(Value::Number(value)) => value,
                    Some(_) => return Err(VmError::TypeMismatch(operator.to_string())),
                    None => return Err(VmError::StackUnderflow(operator.to_string())),
                };
                let id = self.pop_file_handle(operator)?;
                let byte = if value.is_finite() {
                    value.trunc() as i64 as u8
                } else {
                    0
                };
                self.files.write_bytes(id, &[byte])?;
            }
            "writestring" => {
                let bytes = self.pop_file_string(operator)?;
                let id = self.pop_file_handle(operator)?;
                self.files.write_bytes(id, &bytes)?;
            }
            "writehexstring" => {
                let bytes = self.pop_file_string(operator)?;
                let id = self.pop_file_handle(operator)?;
                let digits = b"0123456789abcdef";
                let mut hex = Vec::with_capacity(bytes.len().saturating_mul(2));
                for byte in bytes {
                    hex.push(digits[usize::from(byte >> 4)]);
                    hex.push(digits[usize::from(byte & 0x0f)]);
                }
                self.files.write_bytes(id, &hex)?;
            }
            "flushfile" => {
                let id = self.pop_file_handle(operator)?;
                let _ = self.files.require_open_handle(id, operator)?;
            }
            "fileposition" => {
                let id = self.pop_file_handle(operator)?;
                let position = self.files.position(id)?;
                self.operands.push(Value::Number(position as f32));
            }
            "setfileposition" => {
                let value = match self.operands.pop() {
                    Some(Value::Number(value)) => value,
                    Some(_) => return Err(VmError::TypeMismatch(operator.to_string())),
                    None => return Err(VmError::StackUnderflow(operator.to_string())),
                };
                let id = self.pop_file_handle(operator)?;
                if !value.is_finite() || value < 0.0 {
                    return Err(VmError::RangeError(operator.to_string()));
                }
                let position = value.trunc() as usize;
                self.files.set_position(id, position)?;
            }
            "status" => {
                let Some(value) = self.operands.pop() else {
                    return Err(VmError::StackUnderflow(operator.to_string()));
                };
                let status = if let Some(id) = file_handle_id(&value) {
                    self.files.status_handle(id)
                } else if let Value::String(bytes) = value {
                    let bytes = bytes.borrow().clone();
                    std::str::from_utf8(&bytes)
                        .ok()
                        .is_some_and(|name| self.files.lookup_file(name).is_some())
                } else {
                    return Err(VmError::TypeMismatch(operator.to_string()));
                };
                self.operands.push(Value::Bool(status));
            }
            "currentfile" => {
                let id = self.files.current_input()?;
                self.operands.push(file_handle_value(id));
            }
            "deletefile" => {
                let name = self.pop_file_name(operator)?;
                self.files.delete_file(&name)?;
            }
            "renamefile" => {
                let new = self.pop_file_name(operator)?;
                let old = self.pop_file_name(operator)?;
                self.files.rename_file(&old, &new)?;
            }
            _ => return Err(VmError::Undefined(operator.to_string())),
        }
        Ok(false)
    }

    fn execute_image(&mut self) -> Result<bool, VmError> {
        let value = match self.operands.pop() {
            Some(Value::Dict(dict)) => dict,
            Some(_) | None if self.mode == VmMode::Type4 => return Ok(false),
            Some(_) => return Err(VmError::TypeMismatch("image".to_string())),
            None => return Err(VmError::StackUnderflow("image".to_string())),
        };
        let rasterized = self
            .image_decoder
            .as_ref()
            .and_then(|handle| (handle.0)(&value));
        if let Some(spec) = rasterized {
            let image_id = self.images.last().map_or(1, |(id, _)| id.saturating_add(1));
            self.define_image(image_id, spec);
            let matrix = ps_image_matrix(&value, self);
            self.emit_host_command(
                HostCommandOpcode::ShowImage,
                &[
                    image_id as f32,
                    matrix[0],
                    matrix[1],
                    matrix[2],
                    matrix[3],
                    matrix[4],
                    matrix[5],
                    0.0,
                ],
            )?;
            return Ok(false);
        }
        let width = ps_image_dimension(&value, &["Width", "W"], 1);
        let height = ps_image_dimension(&value, &["Height", "H"], 1);
        let image_mask = ps_image_bool(&value, &["ImageMask", "IM"])
            .map_err(VmError::Unsupported)?
            .unwrap_or(false);
        let bits = ps_image_bits(
            &value,
            &["BitsPerComponent", "BPC"],
            if image_mask { 1 } else { 8 },
            "ps image",
        )
        .map_err(VmError::Unsupported)?;
        let data = match value.get("DataSource") {
            Some(Value::String(bytes)) => bytes.borrow().clone(),
            Some(_) => {
                return Err(VmError::TypeMismatch(
                    "image DataSource must be a string".to_string(),
                ))
            }
            None => return Err(VmError::Undefined("image DataSource".to_string())),
        };
        let filter = ps_image_filter(&value).map_err(VmError::Unsupported)?;
        let decode = ps_image_number_array(&value, &["Decode", "D"], "ps image /Decode")
            .map_err(VmError::Unsupported)?;
        let matrix = value
            .get("ImageMatrix")
            .and_then(|value| match value {
                Value::Array(array) => Some(
                    array
                        .borrow()
                        .iter()
                        .filter_map(Value::as_number)
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            })
            .filter(|matrix| matrix.len() == 6)
            .unwrap_or_else(|| {
                vec![
                    self.read_context(ContextRegister::MatrixA),
                    self.read_context(ContextRegister::MatrixB),
                    self.read_context(ContextRegister::MatrixC),
                    self.read_context(ContextRegister::MatrixD),
                    self.read_context(ContextRegister::MatrixE),
                    self.read_context(ContextRegister::MatrixF),
                ]
            });
        let spec = if image_mask {
            if value
                .get("SMask")
                .is_some_and(|value| !matches!(value, Value::Null))
            {
                return Err(VmError::Unsupported(
                    "ps image mask /SMask is not lowered".to_string(),
                ));
            }
            if value
                .get("Mask")
                .is_some_and(|value| !matches!(value, Value::Null))
            {
                return Err(VmError::Unsupported(
                    "ps image mask /Mask is not lowered".to_string(),
                ));
            }
            if value
                .get("Matte")
                .is_some_and(|value| !matches!(value, Value::Null))
            {
                return Err(VmError::Unsupported(
                    "ps image mask /Matte requires an /SMask".to_string(),
                ));
            }
            decode_image_request(ImageDecodeRequest {
                width,
                height,
                bits: 1,
                space: PdfColorSpace::Gray,
                data,
                decode,
                filter,
                image_mask: true,
                mask: None,
                smask: None,
                ccitt: None,
                jbig2_globals: None,
                context: "ps image mask",
            })
        } else {
            let explicit_space = value
                .get("ColorSpace")
                .or_else(|| value.get("CS"))
                .filter(|value| !matches!(value, Value::Null));
            let has_smask = value
                .get("SMask")
                .is_some_and(|value| !matches!(value, Value::Null));
            let has_mask = value
                .get("Mask")
                .is_some_and(|value| !matches!(value, Value::Null));
            if explicit_space.is_none()
                && filter == ImageFilter::Raw
                && bits == 8
                && decode.is_none()
                && !has_smask
                && !has_mask
            {
                let components = (data.len() as u32 / (width * height)).clamp(1, 4) as u8;
                Ok(ImageSpec {
                    width,
                    height,
                    components,
                    filter: ImageFilter::Raw,
                    data,
                    alpha: None,
                })
            } else {
                let space = match explicit_space {
                    Some(space_value) => {
                        ps_image_color_space(&space_value).map_err(VmError::Unsupported)?
                    }
                    None => PdfColorSpace::Gray,
                };
                let mut smask = match value.get("SMask") {
                    Some(Value::Null) | None => None,
                    Some(smask_value) => {
                        ps_image_smask(&smask_value, width, height).map_err(VmError::Unsupported)?
                    }
                };
                let top_matte = ps_image_number_array(&value, &["Matte"], "ps image /Matte")
                    .map_err(VmError::Unsupported)?;
                if let Some(matte) = top_matte {
                    match &mut smask {
                        Some(smask) => {
                            if smask.matte.is_none() {
                                smask.matte = Some(matte);
                            }
                        }
                        None => {
                            return Err(VmError::Unsupported(
                                "ps image /Matte requires an /SMask".to_string(),
                            ))
                        }
                    }
                }
                let mask = if smask.is_some() {
                    None
                } else {
                    ps_image_mask(&value, width, height).map_err(VmError::Unsupported)?
                };
                let ccitt = if filter == ImageFilter::Ccitt {
                    ps_image_ccitt_params(&value)
                } else {
                    None
                };
                decode_image_request(ImageDecodeRequest {
                    width,
                    height,
                    bits,
                    space,
                    data,
                    decode,
                    filter,
                    image_mask: false,
                    mask,
                    smask,
                    ccitt,
                    jbig2_globals: None,
                    context: "ps image",
                })
            }
        }
        .map_err(VmError::Unsupported)?;
        let image_id = self.images.last().map_or(1, |(id, _)| id.saturating_add(1));
        self.define_image(image_id, spec);
        self.emit_host_command(
            HostCommandOpcode::ShowImage,
            &[
                image_id as f32,
                matrix[0],
                matrix[1],
                matrix[2],
                matrix[3],
                matrix[4],
                matrix[5],
                0.0,
            ],
        )?;
        Ok(false)
    }

    fn execute_show_image(&mut self) -> Result<bool, VmError> {
        let image_id = self.pop_number("showimageid")?.max(0.0).trunc() as u32;
        let a = self.read_context(ContextRegister::MatrixA);
        let b = self.read_context(ContextRegister::MatrixB);
        let c = self.read_context(ContextRegister::MatrixC);
        let d = self.read_context(ContextRegister::MatrixD);
        let e = self.read_context(ContextRegister::MatrixE);
        let f = self.read_context(ContextRegister::MatrixF);
        self.emit_host_command(
            HostCommandOpcode::ShowImage,
            &[image_id as f32, a, b, c, d, e, f, 0.0],
        )?;
        Ok(false)
    }

    fn execute_show_shading(&mut self) -> Result<bool, VmError> {
        let shading_id = self.pop_number("showshading")?.max(0.0).trunc() as u32;
        let a = self.read_context(ContextRegister::MatrixA);
        let b = self.read_context(ContextRegister::MatrixB);
        let c = self.read_context(ContextRegister::MatrixC);
        let d = self.read_context(ContextRegister::MatrixD);
        let e = self.read_context(ContextRegister::MatrixE);
        let f = self.read_context(ContextRegister::MatrixF);
        self.emit_host_command(
            HostCommandOpcode::ShowShading,
            &[shading_id as f32, a, b, c, d, e, f, 0.0],
        )?;
        Ok(false)
    }

    fn execute_set_pattern(&mut self, fill: bool) -> Result<bool, VmError> {
        let operator = if fill {
            "setfillpattern"
        } else {
            "setstrokepattern"
        };
        let f = self.pop_number(operator)?;
        let e = self.pop_number(operator)?;
        let d = self.pop_number(operator)?;
        let c = self.pop_number(operator)?;
        let b = self.pop_number(operator)?;
        let a = self.pop_number(operator)?;
        let pattern_id = self.pop_number(operator)?.max(0.0).trunc() as u32;
        let opcode = if fill {
            HostCommandOpcode::SetFillPattern
        } else {
            HostCommandOpcode::SetStrokePattern
        };
        self.emit_host_command(opcode, &[pattern_id as f32, a, b, c, d, e, f, 1.0])?;
        Ok(false)
    }

    fn execute_set_soft_mask(&mut self) -> Result<bool, VmError> {
        let mask_id = self.pop_number("setsoftmask")?.max(0.0).trunc() as u32;
        self.emit_host_command(
            HostCommandOpcode::SetSoftMask,
            &[mask_id as f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        )?;
        Ok(false)
    }

    fn execute_clear_soft_mask(&mut self) -> Result<bool, VmError> {
        self.emit_host_command(
            HostCommandOpcode::ClearSoftMask,
            &[0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        )?;
        Ok(false)
    }

    fn emit_begin_group(&mut self, flags: u32, profile: u32) -> Result<bool, VmError> {
        let intent = self
            .read_host(HostRegister::RenderIntent)
            .clamp(0.0, 3.0)
            .trunc();
        let black_point = self
            .read_host(HostRegister::BlackPoint)
            .clamp(0.0, 2.0)
            .trunc();
        let mut args = [0.0f32; HOST_COMMAND_ARGS];
        args[0] = (flags & 0xff) as f32;
        args[1] = profile as f32;
        args[2] = intent;
        args[3] = black_point;
        self.emit_host_command(HostCommandOpcode::BeginGroup, &args)?;
        Ok(false)
    }

    fn execute_begin_group(&mut self) -> Result<bool, VmError> {
        let flags = self.pop_number("begingroup")?.max(0.0).trunc() as u32;
        self.emit_begin_group(flags, 0)
    }

    fn execute_begin_group_meta(&mut self) -> Result<bool, VmError> {
        let profile = self.pop_number("begingroupmeta")?.max(0.0).trunc() as u32;
        let flags = self.pop_number("begingroupmeta")?.max(0.0).trunc() as u32;
        self.emit_begin_group(flags, profile)
    }

    fn execute_end_group(&mut self) -> Result<bool, VmError> {
        self.emit_host_command(HostCommandOpcode::EndGroup, &[0.0; HOST_COMMAND_ARGS])?;
        Ok(false)
    }

    fn execute_fill_stroke(&mut self, evenodd: bool) -> Result<bool, VmError> {
        let opcode = if evenodd {
            HostCommandOpcode::EofillStroke
        } else {
            HostCommandOpcode::FillStroke
        };
        self.emit_host_command(opcode, &[0.0; HOST_COMMAND_ARGS])?;
        Ok(false)
    }

    /// Captures the graphics-state subset a tiling-pattern cell needs at the
    /// current instruction.  The serialized command list uses the same field
    /// names as the JS render bridge state snapshot.
    pub(crate) fn tile_style_snapshot(&self) -> VmTileStyle {
        let context = |register: ContextRegister| self.read_context(register);
        let host = |register: HostRegister| self.read_host(register);
        let dash_count = host(HostRegister::DashCount).max(0.0).min(8.0) as u8;
        VmTileStyle {
            ctm: [
                context(ContextRegister::MatrixA),
                context(ContextRegister::MatrixB),
                context(ContextRegister::MatrixC),
                context(ContextRegister::MatrixD),
                context(ContextRegister::MatrixE),
                context(ContextRegister::MatrixF),
            ],
            fill: [
                context(ContextRegister::FillRed),
                context(ContextRegister::FillGreen),
                context(ContextRegister::FillBlue),
                host(HostRegister::FillColorSpace),
                host(HostRegister::FillCyan),
                host(HostRegister::FillMagenta),
                host(HostRegister::FillYellow),
                host(HostRegister::FillBlack),
            ],
            stroke: [
                context(ContextRegister::StrokeRed),
                context(ContextRegister::StrokeGreen),
                context(ContextRegister::StrokeBlue),
                host(HostRegister::StrokeColorSpace),
                host(HostRegister::StrokeCyan),
                host(HostRegister::StrokeMagenta),
                host(HostRegister::StrokeYellow),
                host(HostRegister::StrokeBlack),
            ],
            line_width: context(ContextRegister::LineWidth),
            miter_limit: context(ContextRegister::MiterLimit),
            line_cap: host(HostRegister::LineCap),
            line_join: host(HostRegister::LineJoin),
            dash_phase: context(ContextRegister::DashPhase),
            dash_count,
            dash: [
                host(HostRegister::Dash0),
                host(HostRegister::Dash1),
                host(HostRegister::Dash2),
                host(HostRegister::Dash3),
                host(HostRegister::Dash4),
                host(HostRegister::Dash5),
                host(HostRegister::Dash6),
                host(HostRegister::Dash7),
            ],
            fill_alpha: context(ContextRegister::FillAlpha),
            stroke_alpha: context(ContextRegister::StrokeAlpha),
            blend_mode: host(HostRegister::BlendMode),
            fill_profile: host(HostRegister::FillProfile),
            stroke_profile: host(HostRegister::StrokeProfile),
            render_intent: host(HostRegister::RenderIntent),
            black_point: host(HostRegister::BlackPoint),
            text: [
                host(HostRegister::TextFont),
                if self.host_registers.is_set(HostRegister::TextSize) {
                    host(HostRegister::TextSize)
                } else {
                    1.0
                },
                host(HostRegister::TextRenderMode),
                host(HostRegister::TextCharSpacing),
                host(HostRegister::TextWordSpacing),
                if self
                    .host_registers
                    .is_set(HostRegister::TextHorizontalScale)
                {
                    host(HostRegister::TextHorizontalScale)
                } else {
                    100.0
                },
                host(HostRegister::TextRise),
                if self.host_registers.is_set(HostRegister::TextMatrixA) {
                    host(HostRegister::TextMatrixA)
                } else {
                    1.0
                },
                host(HostRegister::TextMatrixB),
                host(HostRegister::TextMatrixC),
                if self.host_registers.is_set(HostRegister::TextMatrixD) {
                    host(HostRegister::TextMatrixD)
                } else {
                    1.0
                },
                host(HostRegister::TextMatrixE),
                host(HostRegister::TextMatrixF),
            ],
        }
    }

    fn execute_set_shading_pattern(&mut self, fill: bool) -> Result<bool, VmError> {
        let operator = if fill {
            "setfillshading"
        } else {
            "setstrokeshading"
        };
        let f = self.pop_number(operator)?;
        let e = self.pop_number(operator)?;
        let d = self.pop_number(operator)?;
        let c = self.pop_number(operator)?;
        let b = self.pop_number(operator)?;
        let a = self.pop_number(operator)?;
        let shading_id = self.pop_number(operator)?.max(0.0).trunc() as u32;
        let opcode = if fill {
            HostCommandOpcode::SetFillShading
        } else {
            HostCommandOpcode::SetStrokeShading
        };
        self.emit_host_command(opcode, &[shading_id as f32, a, b, c, d, e, f, 1.0])?;
        Ok(false)
    }

    fn push_or_exec(&mut self, value: Value) -> Result<bool, VmError> {
        match value {
            Value::Exec(proc) => self.push_proc(proc, 1),
            other => self.operands.push(other),
        }
        Ok(false)
    }

    fn record_undo(&mut self, undo: Undo) {
        if let Some(frame) = self.saves.last_mut() {
            frame.undo.push(undo);
        }
    }

    fn pop_number(&mut self, operator: &str) -> Result<f32, VmError> {
        match self.operands.pop() {
            Some(Value::Number(value)) => Ok(value),
            Some(Value::Bool(value)) => Ok(if value { 1.0 } else { 0.0 }),
            Some(_) | None if self.mode == VmMode::Type4 => Ok(0.0),
            Some(_) | None => Err(VmError::StackUnderflow(operator.to_string())),
        }
    }

    fn pop_bool(&mut self, operator: &str) -> Result<bool, VmError> {
        match self.operands.pop() {
            Some(value @ (Value::Bool(_) | Value::Number(_))) => Ok(value.truthy()),
            Some(_) | None if self.mode == VmMode::Type4 => Ok(false),
            Some(_) | None => Err(VmError::TypeMismatch(operator.to_string())),
        }
    }

    fn pop_proc(&mut self, operator: &str) -> Result<u32, VmError> {
        match self.operands.pop() {
            Some(Value::Exec(proc)) => Ok(proc),
            Some(_) | None if self.mode == VmMode::Type4 => Ok(EMPTY_PROC),
            Some(_) | None => Err(VmError::TypeMismatch(operator.to_string())),
        }
    }

    fn pop_name(&mut self, operator: &str) -> Result<String, VmError> {
        match self.operands.pop() {
            Some(Value::Name(name)) => Ok(name.to_string()),
            Some(_) | None if self.mode == VmMode::Type4 => Ok(String::new()),
            Some(_) | None => Err(VmError::TypeMismatch(operator.to_string())),
        }
    }

    fn pop_dict(&mut self, operator: &str) -> Result<PsDict, VmError> {
        match self.operands.pop() {
            Some(Value::Dict(dict)) => Ok(dict),
            Some(_) | None if self.mode == VmMode::Type4 => Ok(PsDict::new()),
            Some(_) | None => Err(VmError::TypeMismatch(operator.to_string())),
        }
    }

    fn execute_op(&mut self, op: OpCode) -> Result<bool, VmError> {
        let operator = op.name();
        if self.mode != VmMode::Type4 && matches!(op, OpCode::Cvr | OpCode::Cvi) {
            let value = match self.operands.pop() {
                Some(Value::Number(value)) => value,
                Some(Value::String(bytes)) => {
                    let borrowed = bytes.borrow();
                    let text = std::str::from_utf8(&borrowed)
                        .ok()
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .ok_or_else(|| VmError::TypeMismatch(operator.to_string()))?;
                    let number = text
                        .parse::<f32>()
                        .ok()
                        .filter(|number| number.is_finite())
                        .ok_or_else(|| VmError::TypeMismatch(operator.to_string()))?;
                    number
                }
                Some(_) => return Err(VmError::TypeMismatch(operator.to_string())),
                None => return Err(VmError::StackUnderflow(operator.to_string())),
            };
            let converted = if op == OpCode::Cvi {
                value.trunc()
            } else {
                value
            };
            self.operands.push(Value::Number(converted));
            return Ok(false);
        }
        match op {
            OpCode::Cvr => {
                let value = self.pop_number(operator)?;
                self.operands.push(Value::Number(value));
            }
            OpCode::Cvi => {
                let value = self.pop_number(operator)? as i32;
                self.operands.push(Value::Number(value as f32));
            }
            OpCode::Add
            | OpCode::Sub
            | OpCode::Mul
            | OpCode::Div
            | OpCode::Idiv
            | OpCode::Mod
            | OpCode::Exp => {
                let b = self.pop_number(operator)?;
                let a = self.pop_number(operator)?;
                if self.mode != VmMode::Type4
                    && b == 0.0
                    && matches!(op, OpCode::Div | OpCode::Idiv | OpCode::Mod)
                {
                    return Err(VmError::RangeError(operator.to_string()));
                }
                if self.mode != VmMode::Type4
                    && matches!(op, OpCode::Idiv | OpCode::Mod)
                    && (a.fract() != 0.0 || b.fract() != 0.0)
                {
                    return Err(VmError::TypeMismatch(operator.to_string()));
                }
                let value = match op {
                    OpCode::Add => a + b,
                    OpCode::Sub => a - b,
                    OpCode::Mul => a * b,
                    OpCode::Div => a / b,
                    OpCode::Idiv => (a / b).trunc(),
                    OpCode::Mod => {
                        if self.mode == VmMode::Type4 {
                            a.rem_euclid(b)
                        } else {
                            // PostScript/GS `mod`: truncated remainder with
                            // the sign of the dividend.
                            a - (a / b).trunc() * b
                        }
                    }
                    _ => a.powf(b),
                };
                if self.mode != VmMode::Type4 && op == OpCode::Exp && !value.is_finite() {
                    return Err(VmError::RangeError(operator.to_string()));
                }
                self.operands.push(Value::Number(value));
            }
            OpCode::Neg
            | OpCode::Abs
            | OpCode::Sqrt
            | OpCode::Sin
            | OpCode::Cos
            | OpCode::Ln
            | OpCode::Log
            | OpCode::Floor
            | OpCode::Ceiling
            | OpCode::Round
            | OpCode::Truncate => {
                let value = self.pop_number(operator)?;
                if self.mode != VmMode::Type4 {
                    let domain_error = (matches!(op, OpCode::Sqrt) && value < 0.0)
                        || (matches!(op, OpCode::Ln | OpCode::Log) && value <= 0.0);
                    if domain_error {
                        return Err(VmError::RangeError(operator.to_string()));
                    }
                }
                let value = match op {
                    OpCode::Neg => -value,
                    OpCode::Abs => value.abs(),
                    OpCode::Sqrt => value.max(0.0).sqrt(),
                    OpCode::Sin => value.to_radians().sin(),
                    OpCode::Cos => value.to_radians().cos(),
                    OpCode::Ln => value.max(f32::MIN_POSITIVE).ln(),
                    OpCode::Log => value.max(f32::MIN_POSITIVE).log10(),
                    OpCode::Floor => value.floor(),
                    OpCode::Ceiling => value.ceil(),
                    OpCode::Round => {
                        if value.abs() >= 8_388_608.0 {
                            value
                        } else {
                            (value + 0.5).floor()
                        }
                    }
                    _ => value.trunc(),
                };
                self.operands.push(Value::Number(value));
            }
            OpCode::Atan => {
                let x = self.pop_number(operator)?;
                let y = self.pop_number(operator)?;
                if self.mode != VmMode::Type4 && x == 0.0 && y == 0.0 {
                    return Err(VmError::RangeError(operator.to_string()));
                }
                let mut degrees = y.atan2(x).to_degrees();
                if degrees < 0.0 {
                    degrees += 360.0;
                }
                self.operands.push(Value::Number(degrees));
            }
            OpCode::Dup => {
                if let Some(value) = self.operands.last().cloned() {
                    self.operands.push(value);
                } else if self.mode != VmMode::Type4 {
                    return Err(VmError::StackUnderflow(operator.to_string()));
                }
            }
            OpCode::Exch => {
                let length = self.operands.len();
                if length >= 2 {
                    self.operands.swap(length - 1, length - 2);
                } else if self.mode != VmMode::Type4 {
                    return Err(VmError::StackUnderflow(operator.to_string()));
                }
            }
            OpCode::Pop => {
                if self.operands.pop().is_none() && self.mode != VmMode::Type4 {
                    return Err(VmError::StackUnderflow(operator.to_string()));
                }
            }
            OpCode::Copy => {
                let raw = self.pop_number(operator)?;
                if self.mode != VmMode::Type4
                    && (!raw.is_finite() || raw.fract() != 0.0 || raw < 0.0)
                {
                    return Err(VmError::RangeError(operator.to_string()));
                }
                let count = raw.max(0.0) as usize;
                let length = self.operands.len();
                if count <= length {
                    self.operands.extend_from_within(length - count..length);
                } else if self.mode != VmMode::Type4 {
                    return Err(VmError::StackUnderflow(operator.to_string()));
                }
            }
            OpCode::Index => {
                let raw = self.pop_number(operator)?;
                if self.mode != VmMode::Type4
                    && (!raw.is_finite() || raw.fract() != 0.0 || raw < 0.0)
                {
                    return Err(VmError::RangeError(operator.to_string()));
                }
                let index = raw.max(0.0) as usize;
                let length = self.operands.len();
                if index < length {
                    let value = self.operands[length - 1 - index].clone();
                    self.operands.push(value);
                } else if self.mode != VmMode::Type4 {
                    return Err(VmError::RangeError(operator.to_string()));
                }
            }
            OpCode::Roll => {
                let raw_shift = self.pop_number(operator)?;
                let raw_count = self.pop_number(operator)?;
                if self.mode != VmMode::Type4
                    && (!raw_shift.is_finite()
                        || raw_shift.fract() != 0.0
                        || !raw_count.is_finite()
                        || raw_count.fract() != 0.0
                        || raw_count < 0.0)
                {
                    return Err(VmError::RangeError(operator.to_string()));
                }
                let shift = raw_shift as i32;
                let count = raw_count.max(0.0) as usize;
                let length = self.operands.len();
                if count == 0 {
                    // PostScript `0 n roll` is a no-op.
                } else if count <= length {
                    let start = length - count;
                    let slice = &mut self.operands[start..];
                    let shift = shift.rem_euclid(count as i32) as usize;
                    slice.rotate_right(shift);
                } else if self.mode != VmMode::Type4 {
                    return Err(VmError::StackUnderflow(operator.to_string()));
                }
            }
            OpCode::True => self.operands.push(Value::Bool(true)),
            OpCode::False => self.operands.push(Value::Bool(false)),
            OpCode::Eq | OpCode::Ne | OpCode::Gt | OpCode::Ge | OpCode::Lt | OpCode::Le => {
                if self.mode != VmMode::Type4 {
                    let Some(b) = self.operands.pop() else {
                        return Err(VmError::StackUnderflow(operator.to_string()));
                    };
                    let Some(a) = self.operands.pop() else {
                        return Err(VmError::StackUnderflow(operator.to_string()));
                    };
                    let compare_numbers = |a: f32, b: f32| match op {
                        OpCode::Eq => a == b,
                        OpCode::Ne => a != b,
                        OpCode::Gt => a > b,
                        OpCode::Ge => a >= b,
                        OpCode::Lt => a < b,
                        _ => a <= b,
                    };
                    let value = match (&a, &b) {
                        (Value::Number(a), Value::Number(b)) => compare_numbers(*a, *b),
                        (Value::String(a), Value::String(b)) => {
                            let a = a.borrow();
                            let b = b.borrow();
                            match op {
                                OpCode::Eq => a.as_slice() == b.as_slice(),
                                OpCode::Ne => a.as_slice() != b.as_slice(),
                                OpCode::Gt => a.as_slice() > b.as_slice(),
                                OpCode::Ge => a.as_slice() >= b.as_slice(),
                                OpCode::Lt => a.as_slice() < b.as_slice(),
                                _ => a.as_slice() <= b.as_slice(),
                            }
                        }
                        (Value::Name(a), Value::Name(b)) => match op {
                            OpCode::Eq => a == b,
                            OpCode::Ne => a != b,
                            _ => return Err(VmError::TypeMismatch(operator.to_string())),
                        },
                        (Value::Bool(a), Value::Bool(b)) => match op {
                            OpCode::Eq => a == b,
                            OpCode::Ne => a != b,
                            _ => return Err(VmError::TypeMismatch(operator.to_string())),
                        },
                        (Value::Null, Value::Null) => match op {
                            OpCode::Eq => true,
                            OpCode::Ne => false,
                            _ => return Err(VmError::TypeMismatch(operator.to_string())),
                        },
                        _ if matches!(op, OpCode::Eq | OpCode::Ne) => {
                            matches!(op, OpCode::Ne)
                        }
                        _ => return Err(VmError::TypeMismatch(operator.to_string())),
                    };
                    self.operands.push(Value::Bool(value));
                    return Ok(false);
                }
                let b = self.pop_number(operator)?;
                let a = self.pop_number(operator)?;
                let value = match op {
                    OpCode::Eq => a == b,
                    OpCode::Ne => a != b,
                    OpCode::Gt => a > b,
                    OpCode::Ge => a >= b,
                    OpCode::Lt => a < b,
                    _ => a <= b,
                };
                self.operands.push(Value::Bool(value));
            }
            OpCode::And | OpCode::Or | OpCode::Bitshift => {
                let b = self.pop_number(operator)?;
                let a = self.pop_number(operator)?;
                let value = if self.mode == VmMode::Type4 {
                    let (a, b) = (a as i32, b as i32);
                    let value = match op {
                        OpCode::And => (a & b) != 0,
                        OpCode::Or => (a | b) != 0,
                        _ => {
                            if b >= 0 {
                                a.wrapping_shl(b as u32) != 0
                            } else {
                                a.wrapping_shr(b.unsigned_abs()) != 0
                            }
                        }
                    };
                    Value::Bool(value)
                } else {
                    if a.fract() != 0.0 || b.fract() != 0.0 {
                        return Err(VmError::TypeMismatch(operator.to_string()));
                    }
                    let (a, b) = (a as i64, b as i64);
                    let value = match op {
                        OpCode::And => a & b,
                        OpCode::Or => a | b,
                        _ => {
                            if b >= 64 || b <= -64 {
                                0
                            } else if b >= 0 {
                                a.wrapping_shl(b as u32)
                            } else {
                                a.wrapping_shr((-b) as u32)
                            }
                        }
                    };
                    Value::Number(value as f32)
                };
                self.operands.push(value);
            }
            OpCode::Not => {
                let value = self.pop_number(operator)?;
                if self.mode == VmMode::Type4 {
                    self.operands.push(Value::Bool((value as i32) == 0));
                } else {
                    self.operands.push(Value::Number((!(value as i32)) as f32));
                }
            }
            OpCode::If => {
                let proc = self.pop_proc(operator)?;
                let condition = self.pop_bool(operator)?;
                if condition {
                    self.push_proc(proc, 1);
                }
            }
            OpCode::Ifelse => {
                let alternate = self.pop_proc(operator)?;
                let consequent = self.pop_proc(operator)?;
                let condition = self.pop_bool(operator)?;
                self.push_proc(if condition { consequent } else { alternate }, 1);
            }
            OpCode::Exec => match self.operands.pop() {
                Some(Value::Exec(proc)) => self.push_proc(proc, 1),
                Some(Value::Name(name)) => {
                    self.execute_name(&name)?;
                }
                Some(_) if self.mode == VmMode::Type4 => {}
                Some(_) => return Err(VmError::TypeMismatch(operator.to_string())),
                None if self.mode == VmMode::Type4 => {}
                None => return Err(VmError::StackUnderflow(operator.to_string())),
            },
            OpCode::Repeat => {
                let proc = self.pop_proc(operator)?;
                let raw_count = self.pop_number(operator)?;
                if self.mode != VmMode::Type4
                    && (!raw_count.is_finite() || raw_count.fract() != 0.0 || raw_count < 0.0)
                {
                    return Err(VmError::RangeError(operator.to_string()));
                }
                let count = raw_count.max(0.0) as usize;
                self.push_proc(proc, count.min(10_000) as u32);
            }
            OpCode::Loop => {
                let proc = self.pop_proc(operator)?;
                if proc != EMPTY_PROC {
                    self.exec.push(ExecFrame::Loop { proc, pc: 0 });
                }
            }
            OpCode::Exit => {
                let Some(position) = self.exec.iter().rposition(|frame| {
                    matches!(
                        frame,
                        ExecFrame::Loop { .. } | ExecFrame::For { .. } | ExecFrame::Forall { .. }
                    )
                }) else {
                    if self.mode == VmMode::Type4 {
                        return Ok(false);
                    }
                    return Err(VmError::ExitOutsideLoop);
                };
                self.exec.truncate(position);
            }
            OpCode::Stopped => {
                let proc = self.pop_proc(operator)?;
                self.exec.push(ExecFrame::Stopped);
                self.push_proc(proc, 1);
            }
            OpCode::Bind => match self.operands.pop() {
                Some(Value::Exec(proc)) => self.operands.push(Value::Exec(proc)),
                Some(_) if self.mode == VmMode::Type4 => {}
                Some(_) => return Err(VmError::TypeMismatch(operator.to_string())),
                None if self.mode == VmMode::Type4 => {}
                None => return Err(VmError::StackUnderflow(operator.to_string())),
            },
            OpCode::Forall => {
                let proc = self.pop_proc(operator)?;
                let collection = self.operands.pop();
                let (items, stride) = match collection {
                    Some(Value::Array(array)) => {
                        let items = array
                            .borrow()
                            .iter()
                            .map(Value::snapshot)
                            .collect::<Vec<_>>();
                        (items, 1)
                    }
                    Some(Value::String(bytes)) => {
                        let items = bytes
                            .borrow()
                            .iter()
                            .map(|byte| Value::Number(f32::from(*byte)))
                            .collect::<Vec<_>>();
                        (items, 1)
                    }
                    Some(Value::Dict(dict)) => {
                        let map = dict.0.borrow();
                        let mut items = Vec::with_capacity(map.len() * 2);
                        for (key, value) in map.iter() {
                            items.push(Value::Name(Arc::from(key.as_str())));
                            items.push(value.snapshot());
                        }
                        (items, 2)
                    }
                    Some(_) if self.mode == VmMode::Type4 => (Vec::new(), 1),
                    Some(_) => return Err(VmError::TypeMismatch(operator.to_string())),
                    None if self.mode == VmMode::Type4 => (Vec::new(), 1),
                    None => return Err(VmError::StackUnderflow(operator.to_string())),
                };
                if proc != EMPTY_PROC && !items.is_empty() {
                    self.exec.push(ExecFrame::Forall {
                        items: Arc::new(items),
                        stride,
                        next: 0,
                        proc,
                    });
                }
            }
            OpCode::For => {
                let proc = self.pop_proc(operator)?;
                let limit = self.pop_number(operator)?;
                let step = self.pop_number(operator)?;
                let current = self.pop_number(operator)?;
                if proc != EMPTY_PROC {
                    self.exec.push(ExecFrame::For {
                        current,
                        step,
                        limit,
                        proc,
                    });
                }
            }
            OpCode::Dict => {
                let raw = self.pop_number(operator)?;
                if self.mode != VmMode::Type4
                    && (!raw.is_finite() || raw.fract() != 0.0 || raw < 0.0)
                {
                    return Err(VmError::RangeError(operator.to_string()));
                }
                let count = raw.max(0.0).trunc();
                let capacity = if count.is_finite() {
                    (count as usize).min(16_777_216)
                } else {
                    0
                };
                self.operands
                    .push(Value::Dict(PsDict::with_capacity(capacity)));
            }
            OpCode::Begin => {
                let dict = self.pop_dict(operator)?;
                self.dict_bindings = self.dict_bindings.saturating_add(dict.len());
                self.dicts.push(dict);
            }
            OpCode::End => {
                if self.dicts.len() > 1 {
                    if let Some(dict) = self.dicts.pop() {
                        self.dict_bindings = self.dict_bindings.saturating_sub(dict.len());
                    }
                } else if self.mode != VmMode::Type4 {
                    return Err(VmError::StackUnderflow(operator.to_string()));
                }
            }
            OpCode::Def => {
                let value = self.operands.pop().unwrap_or(Value::Null);
                let name = self.pop_name(operator)?;
                if let Some(dict) = self.dicts.last().cloned() {
                    let old = dict.get(&name);
                    self.record_undo(Undo::Dict {
                        dict: dict.clone(),
                        key: name.clone(),
                        old,
                    });
                    let before = dict.len();
                    dict.0.borrow_mut().insert(name, value);
                    if self.dicts.last().is_some_and(|top| dict.len() > before) {
                        self.dict_bindings = self.dict_bindings.saturating_add(1);
                    }
                }
            }
            OpCode::Load => {
                let name = self.pop_name(operator)?;
                match self.lookup_dict(&name) {
                    Some(value) => self.operands.push(value),
                    None if self.mode == VmMode::Type4 => self.operands.push(Value::Number(0.0)),
                    None => return Err(VmError::Undefined(name)),
                }
            }
            OpCode::Store => {
                let value = self.operands.pop().unwrap_or(Value::Null);
                let name = self.pop_name(operator)?;
                if !self.has_dict_bindings() {
                    if self.mode == VmMode::Type4 {
                        return Ok(false);
                    }
                    return Err(VmError::Undefined(name));
                }
                let target = self
                    .dicts
                    .iter()
                    .rev()
                    .find(|dict| dict.get(&name).is_some())
                    .cloned();
                let found = target.is_some();
                if let Some(dict) = target {
                    let old = dict.get(&name);
                    self.record_undo(Undo::Dict {
                        dict: dict.clone(),
                        key: name.clone(),
                        old,
                    });
                    dict.0.borrow_mut().insert(name.clone(), value.clone());
                }
                self.dict_bindings = self.dicts.iter().map(PsDict::len).sum();
                if !found && self.mode != VmMode::Type4 {
                    return Err(VmError::Undefined(name));
                }
            }
            OpCode::Where => {
                let name = self.pop_name(operator)?;
                let found = self
                    .dicts
                    .iter()
                    .rev()
                    .find(|dict| dict.get(&name).is_some())
                    .cloned();
                match found {
                    Some(dict) => {
                        self.operands.push(Value::Dict(dict));
                        self.operands.push(Value::Bool(true));
                    }
                    None => self.operands.push(Value::Bool(false)),
                }
            }
            OpCode::Known => {
                let name = self.pop_name(operator)?;
                let dict = self.pop_dict(operator)?;
                self.operands.push(Value::Bool(dict.get(&name).is_some()));
            }
            OpCode::Get => {
                let key = self.operands.pop();
                let container = self.operands.pop();
                let value = match (container, key) {
                    (Some(Value::Dict(dict)), Some(Value::Name(name))) => dict.get(name.as_ref()),
                    (Some(Value::Array(array)), Some(Value::Number(index))) => {
                        let index = self.checked_index(operator, index)?;
                        let value = array.borrow().get(index).cloned();
                        if value.is_none() && self.mode != VmMode::Type4 {
                            return Err(VmError::RangeError(operator.to_string()));
                        }
                        value.or_else(|| (self.mode == VmMode::Type4).then_some(Value::Number(0.0)))
                    }
                    (Some(Value::String(bytes)), Some(Value::Number(index))) => {
                        let index = self.checked_index(operator, index)?;
                        let value = bytes
                            .borrow()
                            .get(index)
                            .map(|b| Value::Number(f32::from(*b)));
                        if value.is_none() && self.mode != VmMode::Type4 {
                            return Err(VmError::RangeError(operator.to_string()));
                        }
                        value.or_else(|| (self.mode == VmMode::Type4).then_some(Value::Number(0.0)))
                    }
                    (Some(_), Some(_)) if self.mode == VmMode::Type4 => Some(Value::Number(0.0)),
                    (Some(_), Some(_)) => {
                        return Err(VmError::TypeMismatch(operator.to_string()));
                    }
                    _ if self.mode == VmMode::Type4 => Some(Value::Number(0.0)),
                    _ => None,
                };
                match value {
                    Some(value) => self.operands.push(value),
                    None if self.mode == VmMode::Type4 => self.operands.push(Value::Number(0.0)),
                    None => return Err(VmError::Undefined("get".to_string())),
                }
            }
            OpCode::Put => {
                let value = self.operands.pop().unwrap_or(Value::Null);
                let key = self.operands.pop();
                let container = self.operands.pop();
                match (container, key) {
                    (Some(Value::Dict(dict)), Some(Value::Name(name))) => {
                        let old = dict.get(name.as_ref());
                        self.record_undo(Undo::Dict {
                            dict: dict.clone(),
                            key: name.to_string(),
                            old,
                        });
                        dict.0.borrow_mut().insert(name.to_string(), value);
                        self.dict_bindings = self.dicts.iter().map(PsDict::len).sum();
                    }
                    (Some(Value::Array(array)), Some(Value::Number(index))) => {
                        let index = self.checked_index(operator, index)?;
                        let old = array.borrow().get(index).cloned();
                        if let Some(old) = old {
                            self.record_undo(Undo::Array {
                                array: array.clone(),
                                index,
                                old: old.snapshot(),
                            });
                            if let Some(slot) = array.borrow_mut().get_mut(index) {
                                *slot = value;
                            }
                        } else if self.mode != VmMode::Type4 {
                            return Err(VmError::RangeError(operator.to_string()));
                        }
                    }
                    (Some(Value::String(bytes)), Some(Value::Number(index))) => {
                        let index = self.checked_index(operator, index)?;
                        if let Some(byte) = value.as_number() {
                            let old = bytes.borrow().get(index).copied();
                            if let Some(old) = old {
                                self.record_undo(Undo::String {
                                    bytes: bytes.clone(),
                                    index,
                                    old,
                                });
                                if let Some(slot) = bytes.borrow_mut().get_mut(index) {
                                    *slot = byte.clamp(0.0, 255.0) as u8;
                                }
                            } else if self.mode != VmMode::Type4 {
                                return Err(VmError::RangeError(operator.to_string()));
                            }
                        } else if self.mode != VmMode::Type4 {
                            return Err(VmError::TypeMismatch(operator.to_string()));
                        }
                    }
                    _ if self.mode == VmMode::Type4 => {}
                    _ => return Err(VmError::TypeMismatch(operator.to_string())),
                }
            }
            OpCode::Length => {
                let length = match self.operands.pop() {
                    Some(Value::Array(array)) => array.borrow().len(),
                    Some(Value::String(bytes)) => bytes.borrow().len(),
                    Some(Value::Dict(dict)) => dict.len(),
                    Some(Value::Name(name)) => name.chars().count(),
                    Some(_) if self.mode == VmMode::Type4 => 0,
                    Some(_) | None if self.mode == VmMode::Type4 => 0,
                    Some(_) => return Err(VmError::TypeMismatch(operator.to_string())),
                    None => return Err(VmError::StackUnderflow(operator.to_string())),
                };
                self.operands.push(Value::Number(length as f32));
            }
            OpCode::Maxlength => {
                let dict = self.pop_dict(operator)?;
                self.operands.push(Value::Number(dict.capacity() as f32));
            }
            OpCode::Undef => {
                let name = self.pop_name(operator)?;
                let dict = self.pop_dict(operator)?;
                let old = dict.get(&name);
                self.record_undo(Undo::Dict {
                    dict: dict.clone(),
                    key: name.clone(),
                    old,
                });
                dict.0.borrow_mut().remove(&name);
                self.dict_bindings = self.dicts.iter().map(PsDict::len).sum();
            }
            OpCode::Currentdict => {
                let dict = self.dicts.last().cloned().unwrap_or_default();
                self.operands.push(Value::Dict(dict));
            }
            OpCode::Countdictstack => {
                self.operands
                    .push(Value::Number((self.dicts.len() + 1) as f32));
            }
            OpCode::Cleardictstack => {
                self.dicts.clear();
                self.dicts.push(PsDict::new());
                self.dict_bindings = 0;
            }
            OpCode::Save => {
                let id = self.next_save;
                self.next_save = self.next_save.saturating_add(1);
                self.saves.push(SaveFrame {
                    id,
                    dicts: self.dicts.iter().map(PsDict::snapshot).collect(),
                    files: self.files.clone(),
                    undo: Vec::new(),
                });
                self.operands.push(Value::Save(id));
            }
            OpCode::Restore => {
                let id = match self.operands.pop() {
                    Some(Value::Save(id)) => id,
                    Some(Value::Number(value)) => value as u32,
                    _ => return Err(VmError::RestoreMismatch),
                };
                let Some(position) = self.saves.iter().rposition(|frame| frame.id == id) else {
                    return Err(VmError::RestoreMismatch);
                };
                let frames = self.saves.split_off(position);
                let frame = frames.first().cloned().expect("target save frame");
                for undo_frame in frames.iter().rev() {
                    for undo in undo_frame.undo.iter().rev() {
                        undo.apply();
                    }
                }
                self.saves.truncate(position);
                self.dicts = frame.dicts;
                self.files = frame.files;
                self.dict_bindings = self.dicts.iter().map(PsDict::len).sum();
            }
            OpCode::Showpage => {
                self.pages_emitted = self.pages_emitted.saturating_add(1);
                if self.debug_enabled {
                    self.debug.showpages = self.debug.showpages.saturating_add(1);
                }
                self.emit_host_command(HostCommandOpcode::ShowPage, &[self.pages_emitted as f32])?;
                return Ok(true);
            }
            OpCode::Count => {
                self.operands
                    .push(Value::Number(self.operands.len() as f32));
            }
            OpCode::Clear => self.operands.clear(),
            OpCode::Mark | OpCode::LeftArray | OpCode::LeftDict => self.operands.push(Value::Mark),
            OpCode::Counttomark => {
                let count = self
                    .operands
                    .iter()
                    .rev()
                    .take_while(|value| !matches!(value, Value::Mark))
                    .count();
                if count == self.operands.len() && self.mode != VmMode::Type4 {
                    return Err(VmError::StackUnderflow(operator.to_string()));
                }
                self.operands.push(Value::Number(count as f32));
            }
            OpCode::Cleartomark => {
                let Some(position) = self
                    .operands
                    .iter()
                    .rposition(|value| matches!(value, Value::Mark))
                else {
                    if self.mode == VmMode::Type4 {
                        return Ok(false);
                    }
                    return Err(VmError::StackUnderflow(operator.to_string()));
                };
                self.operands.truncate(position);
            }
            OpCode::RightArray => {
                let Some(position) = self
                    .operands
                    .iter()
                    .rposition(|value| matches!(value, Value::Mark))
                else {
                    if self.mode == VmMode::Type4 {
                        self.operands.push(Value::array(Vec::new()));
                        return Ok(false);
                    }
                    return Err(VmError::StackUnderflow(operator.to_string()));
                };
                let values = self.operands.split_off(position + 1);
                self.operands.pop();
                self.operands.push(Value::array(values));
            }
            OpCode::RightDict => {
                let Some(position) = self
                    .operands
                    .iter()
                    .rposition(|value| matches!(value, Value::Mark))
                else {
                    if self.mode == VmMode::Type4 {
                        self.operands.push(Value::Dict(PsDict::new()));
                        return Ok(false);
                    }
                    return Err(VmError::StackUnderflow(operator.to_string()));
                };
                let values = self.operands.split_off(position + 1);
                self.operands.pop();
                let mut dict = PsDict::new();
                let mut iter = values.into_iter();
                let mut ok = true;
                while let Some(key) = iter.next() {
                    let Some(value) = iter.next() else {
                        ok = false;
                        break;
                    };
                    match key {
                        Value::Name(name) => dict.0.borrow_mut().insert(name.to_string(), value),
                        _ => {
                            ok = false;
                            break;
                        }
                    };
                }
                if !ok && self.mode != VmMode::Type4 {
                    return Err(VmError::TypeMismatch(operator.to_string()));
                }
                self.operands.push(Value::Dict(dict));
            }
            OpCode::Array => {
                let raw = self.pop_number(operator)?;
                if self.mode != VmMode::Type4
                    && (!raw.is_finite() || raw.fract() != 0.0 || raw < 0.0)
                {
                    return Err(VmError::RangeError(operator.to_string()));
                }
                let count = raw.max(0.0) as usize;
                let values = vec![Value::Null; count.min(65536)];
                self.operands.push(Value::array(values));
            }
            OpCode::Gsave => {
                self.gstates.push(self.host.clone());
                self.numeric_gstates.push(NumericGState {
                    context: self.context.clone(),
                    host_registers: self.host_registers.clone(),
                    device_flags: self.device_flags,
                });
                if self.page_protocol() {
                    self.emit_host_command(HostCommandOpcode::SaveState, &[])?;
                }
            }
            OpCode::Grestore => {
                if let Some(host) = self.gstates.pop() {
                    self.host = host;
                    if let Some(numeric) = self.numeric_gstates.pop() {
                        self.context = numeric.context;
                        self.host_registers = numeric.host_registers;
                        self.device_flags = numeric.device_flags;
                    }
                    if self.page_protocol() {
                        self.emit_host_command(HostCommandOpcode::RestoreState, &[])?;
                    }
                } else if self.mode != VmMode::Type4 {
                    return Err(VmError::StackUnderflow(operator.to_string()));
                }
            }
            OpCode::SetLineWidth => {
                let value = self.pop_number(operator)?;
                self.write_context(ContextRegister::LineWidth, value);
                self.emit_line_state(HostCommandOpcode::SetLineWidth, value)?;
            }
            OpCode::SetMiterLimit => {
                let value = self.pop_number(operator)?;
                self.write_context(ContextRegister::MiterLimit, value);
                self.emit_line_state(HostCommandOpcode::SetMiterLimit, value)?;
            }
            OpCode::SetLineCap => {
                let value = self.pop_number(operator)?;
                self.write_host(HostRegister::LineCap, value);
                self.emit_line_state(HostCommandOpcode::SetLineCap, value)?;
            }
            OpCode::SetLineJoin => {
                let value = self.pop_number(operator)?;
                self.write_host(HostRegister::LineJoin, value);
                self.emit_line_state(HostCommandOpcode::SetLineJoin, value)?;
            }
            OpCode::SetFlat => {
                let value = self.pop_number(operator)?;
                self.write_host(HostRegister::Flatness, value);
                self.emit_line_state(HostCommandOpcode::SetFlat, value)?;
            }
            OpCode::SetStrokeAdjust => {
                let value = f32::from(u8::from(self.pop_bool(operator)?));
                self.write_host(HostRegister::StrokeAdjust, value);
                self.emit_line_state(HostCommandOpcode::SetStrokeAdjust, value)?;
            }
            OpCode::SetOverprint => {
                let value = f32::from(u8::from(self.pop_bool(operator)?));
                self.write_host(HostRegister::Overprint, value);
                self.emit_line_state(HostCommandOpcode::SetOverprint, value)?;
            }
            OpCode::SetFillAlpha => {
                let value = self.pop_number(operator)?.clamp(0.0, 1.0);
                self.write_context(ContextRegister::FillAlpha, value);
            }
            OpCode::SetStrokeAlpha => {
                let value = self.pop_number(operator)?.clamp(0.0, 1.0);
                self.write_context(ContextRegister::StrokeAlpha, value);
            }
            OpCode::SetBlendMode => {
                let value = match self.operands.pop() {
                    Some(Value::Number(value)) => value.max(0.0),
                    Some(Value::Name(name)) => blend_mode_code(name.as_bytes()),
                    Some(Value::String(bytes)) => blend_mode_code(&bytes.borrow()),
                    Some(_) | None if self.mode == VmMode::Type4 => 0.0,
                    Some(_) => return Err(VmError::TypeMismatch(operator.to_string())),
                    None => return Err(VmError::StackUnderflow(operator.to_string())),
                };
                self.write_host(HostRegister::BlendMode, value);
            }
            OpCode::SetTextRenderMode => {
                let value = self.pop_number(operator)?.max(0.0).trunc();
                self.write_host(HostRegister::TextRenderMode, value);
            }
            OpCode::SetFillProfile => {
                let value = self.pop_number(operator)?.max(0.0).trunc();
                self.write_host(HostRegister::FillProfile, value);
            }
            OpCode::SetStrokeProfile => {
                let value = self.pop_number(operator)?.max(0.0).trunc();
                self.write_host(HostRegister::StrokeProfile, value);
            }
            OpCode::SetRenderIntent => {
                let value = self.pop_number(operator)?.clamp(0.0, 3.0).trunc();
                self.write_host(HostRegister::RenderIntent, value);
            }
            OpCode::SetBlackPoint => {
                let value = self.pop_number(operator)?.clamp(0.0, 2.0).trunc();
                self.write_host(HostRegister::BlackPoint, value);
            }
            OpCode::SetGray => {
                let gray = self.pop_number(operator)?.clamp(0.0, 1.0);
                self.write_context(ContextRegister::FillRed, gray);
                self.write_context(ContextRegister::FillGreen, gray);
                self.write_context(ContextRegister::FillBlue, gray);
                self.write_context(ContextRegister::StrokeRed, gray);
                self.write_context(ContextRegister::StrokeGreen, gray);
                self.write_context(ContextRegister::StrokeBlue, gray);
                self.write_host(HostRegister::FillColorSpace, COLOR_SPACE_GRAY);
                self.write_host(HostRegister::StrokeColorSpace, COLOR_SPACE_GRAY);
                self.emit_paint_color(true, COLOR_SPACE_GRAY, &[gray])?;
                self.emit_paint_color(false, COLOR_SPACE_GRAY, &[gray])?;
            }
            OpCode::SetRgbColor => {
                let blue = self.pop_number(operator)?.clamp(0.0, 1.0);
                let green = self.pop_number(operator)?.clamp(0.0, 1.0);
                let red = self.pop_number(operator)?.clamp(0.0, 1.0);
                self.write_context(ContextRegister::FillRed, red);
                self.write_context(ContextRegister::FillGreen, green);
                self.write_context(ContextRegister::FillBlue, blue);
                self.write_context(ContextRegister::StrokeRed, red);
                self.write_context(ContextRegister::StrokeGreen, green);
                self.write_context(ContextRegister::StrokeBlue, blue);
                self.write_host(HostRegister::FillColorSpace, COLOR_SPACE_RGB);
                self.write_host(HostRegister::StrokeColorSpace, COLOR_SPACE_RGB);
                self.emit_paint_color(true, COLOR_SPACE_RGB, &[red, green, blue])?;
                self.emit_paint_color(false, COLOR_SPACE_RGB, &[red, green, blue])?;
            }
            OpCode::NewPath => {
                self.write_host(HostRegister::PathX, 0.0);
                self.write_host(HostRegister::PathY, 0.0);
                self.write_host(HostRegister::PathStartX, 0.0);
                self.write_host(HostRegister::PathStartY, 0.0);
                self.write_host(HostRegister::PathSubpathCount, 0.0);
                self.emit_host_command(HostCommandOpcode::NewPath, &[])?;
            }
            OpCode::MoveTo => {
                let y = self.pop_number(operator)?;
                let x = self.pop_number(operator)?;
                self.write_host(HostRegister::PathX, x);
                self.write_host(HostRegister::PathY, y);
                self.write_host(HostRegister::PathStartX, x);
                self.write_host(HostRegister::PathStartY, y);
                let count = self.read_host(HostRegister::PathSubpathCount) + 1.0;
                self.write_host(HostRegister::PathSubpathCount, count);
                self.emit_host_command(HostCommandOpcode::MoveTo, &[x, y])?;
            }
            OpCode::LineTo => {
                let y = self.pop_number(operator)?;
                let x = self.pop_number(operator)?;
                self.write_host(HostRegister::PathX, x);
                self.write_host(HostRegister::PathY, y);
                self.emit_host_command(HostCommandOpcode::LineTo, &[x, y])?;
            }
            OpCode::CurveTo => {
                let y3 = self.pop_number(operator)?;
                let x3 = self.pop_number(operator)?;
                let y2 = self.pop_number(operator)?;
                let x2 = self.pop_number(operator)?;
                let y1 = self.pop_number(operator)?;
                let x1 = self.pop_number(operator)?;
                self.write_host(HostRegister::PathX, x3);
                self.write_host(HostRegister::PathY, y3);
                self.emit_host_command(HostCommandOpcode::CurveTo, &[x1, y1, x2, y2, x3, y3])?;
            }
            OpCode::ClosePath => {
                let start_x = self.read_host(HostRegister::PathStartX);
                let start_y = self.read_host(HostRegister::PathStartY);
                self.write_host(HostRegister::PathX, start_x);
                self.write_host(HostRegister::PathY, start_y);
                self.emit_host_command(HostCommandOpcode::ClosePath, &[])?;
            }
            OpCode::Rect => {
                let height = self.pop_number(operator)?;
                let width = self.pop_number(operator)?;
                let y = self.pop_number(operator)?;
                let x = self.pop_number(operator)?;
                self.write_host(HostRegister::PathX, x);
                self.write_host(HostRegister::PathY, y);
                self.write_host(HostRegister::PathStartX, x);
                self.write_host(HostRegister::PathStartY, y);
                let count = self.read_host(HostRegister::PathSubpathCount) + 1.0;
                self.write_host(HostRegister::PathSubpathCount, count);
                self.emit_host_command(HostCommandOpcode::Rect, &[x, y, width, height])?;
            }
            OpCode::Fill | OpCode::Eofill | OpCode::Stroke | OpCode::Clip | OpCode::Eoclip => {
                let opcode = match op {
                    OpCode::Fill => HostCommandOpcode::Fill,
                    OpCode::Eofill => HostCommandOpcode::Eofill,
                    OpCode::Stroke => HostCommandOpcode::Stroke,
                    OpCode::Clip => HostCommandOpcode::Clip,
                    _ => HostCommandOpcode::Eoclip,
                };
                self.emit_host_command(opcode, &[])?;
            }
            OpCode::SetDash => {
                let phase = self.pop_number(operator)?;
                let dashes = match self.operands.pop() {
                    Some(Value::Array(array)) => array.borrow().clone(),
                    Some(_) | None if self.mode == VmMode::Type4 => Vec::new(),
                    Some(_) | None => return Err(VmError::TypeMismatch(operator.to_string())),
                };
                let values: Vec<f32> = dashes
                    .iter()
                    .filter_map(Value::as_number)
                    .map(|value| value.max(0.0))
                    .collect();
                self.write_context(ContextRegister::DashPhase, phase);
                self.write_host(HostRegister::DashCount, values.len() as f32);
                for (index, register) in [
                    HostRegister::Dash0,
                    HostRegister::Dash1,
                    HostRegister::Dash2,
                    HostRegister::Dash3,
                    HostRegister::Dash4,
                    HostRegister::Dash5,
                    HostRegister::Dash6,
                    HostRegister::Dash7,
                ]
                .into_iter()
                .enumerate()
                {
                    self.write_host(register, values.get(index).copied().unwrap_or(0.0));
                }
                if self.page_protocol() {
                    let mut args = [0.0f32; HOST_COMMAND_ARGS];
                    args[0] = phase;
                    // Up to six dash entries fit after phase+count; longer
                    // patterns are truncated in the host command while the
                    // full pattern stays in the numeric register bank.
                    let carried = values.len().min(6);
                    args[1] = carried as f32;
                    for (slot, value) in args[2..].iter_mut().zip(values.iter()) {
                        *slot = *value;
                    }
                    self.emit_host_command(HostCommandOpcode::SetDash, &args)?;
                }
            }
            OpCode::SetCmykColor => {
                let black = self.pop_number(operator)?.clamp(0.0, 1.0);
                let yellow = self.pop_number(operator)?.clamp(0.0, 1.0);
                let magenta = self.pop_number(operator)?.clamp(0.0, 1.0);
                let cyan = self.pop_number(operator)?.clamp(0.0, 1.0);
                for (register, value) in [
                    (HostRegister::FillCyan, cyan),
                    (HostRegister::FillMagenta, magenta),
                    (HostRegister::FillYellow, yellow),
                    (HostRegister::FillBlack, black),
                    (HostRegister::StrokeCyan, cyan),
                    (HostRegister::StrokeMagenta, magenta),
                    (HostRegister::StrokeYellow, yellow),
                    (HostRegister::StrokeBlack, black),
                ] {
                    self.write_host(register, value);
                }
                self.write_host(HostRegister::FillColorSpace, COLOR_SPACE_CMYK);
                self.write_host(HostRegister::StrokeColorSpace, COLOR_SPACE_CMYK);
                self.emit_paint_color(true, COLOR_SPACE_CMYK, &[cyan, magenta, yellow, black])?;
                self.emit_paint_color(false, COLOR_SPACE_CMYK, &[cyan, magenta, yellow, black])?;
            }
            OpCode::SetCharSpacing => {
                let value = self.pop_number(operator)?;
                self.write_host(HostRegister::TextCharSpacing, value);
            }
            OpCode::SetWordSpacing => {
                let value = self.pop_number(operator)?;
                self.write_host(HostRegister::TextWordSpacing, value);
            }
            OpCode::SetHorizontalScale => {
                let value = self.pop_number(operator)?;
                self.write_host(HostRegister::TextHorizontalScale, value);
            }
            OpCode::CurrentLineWidth => {
                let value = self.read_context(ContextRegister::LineWidth);
                self.operands.push(Value::Number(value));
            }
            OpCode::CurrentMiterLimit => {
                let value = self.read_context(ContextRegister::MiterLimit);
                self.operands.push(Value::Number(value));
            }
            OpCode::CurrentLineCap => {
                let value = self.read_host(HostRegister::LineCap);
                self.operands.push(Value::Number(value));
            }
            OpCode::CurrentLineJoin => {
                let value = self.read_host(HostRegister::LineJoin);
                self.operands.push(Value::Number(value));
            }
            OpCode::CurrentFlat => {
                let value = self.read_host(HostRegister::Flatness);
                self.operands.push(Value::Number(value));
            }
            OpCode::CurrentStrokeAdjust => {
                let value = self.read_host(HostRegister::StrokeAdjust) != 0.0;
                self.operands.push(Value::Bool(value));
            }
            OpCode::CurrentOverprint => {
                let value = self.read_host(HostRegister::Overprint) != 0.0;
                self.operands.push(Value::Bool(value));
            }
            OpCode::CurrentFillAlpha => {
                let value = self.read_context(ContextRegister::FillAlpha);
                self.operands.push(Value::Number(value));
            }
            OpCode::CurrentStrokeAlpha => {
                let value = self.read_context(ContextRegister::StrokeAlpha);
                self.operands.push(Value::Number(value));
            }
            OpCode::CurrentBlendMode => {
                let value = self.read_host(HostRegister::BlendMode);
                self.operands.push(Value::Number(value));
            }
            OpCode::CurrentTextRenderMode => {
                let value = self.read_host(HostRegister::TextRenderMode);
                self.operands.push(Value::Number(value));
            }
            OpCode::CurrentRgbColor => {
                let red = self.read_context(ContextRegister::FillRed);
                let green = self.read_context(ContextRegister::FillGreen);
                let blue = self.read_context(ContextRegister::FillBlue);
                self.operands.push(Value::Number(red));
                self.operands.push(Value::Number(green));
                self.operands.push(Value::Number(blue));
            }
            OpCode::CurrentCmykColor => {
                let cyan = self.read_host(HostRegister::FillCyan);
                let magenta = self.read_host(HostRegister::FillMagenta);
                let yellow = self.read_host(HostRegister::FillYellow);
                let black = self.read_host(HostRegister::FillBlack);
                self.operands.push(Value::Number(cyan));
                self.operands.push(Value::Number(magenta));
                self.operands.push(Value::Number(yellow));
                self.operands.push(Value::Number(black));
            }
            OpCode::CurrentPoint => {
                let x = self.read_host(HostRegister::PathX);
                let y = self.read_host(HostRegister::PathY);
                self.operands.push(Value::Number(x));
                self.operands.push(Value::Number(y));
            }
            OpCode::Concat => {
                let f = self.pop_number(operator)?;
                let e = self.pop_number(operator)?;
                let d = self.pop_number(operator)?;
                let c = self.pop_number(operator)?;
                let b = self.pop_number(operator)?;
                let a = self.pop_number(operator)?;
                let ctm_a = self.read_context(ContextRegister::MatrixA);
                let ctm_b = self.read_context(ContextRegister::MatrixB);
                let ctm_c = self.read_context(ContextRegister::MatrixC);
                let ctm_d = self.read_context(ContextRegister::MatrixD);
                let ctm_e = self.read_context(ContextRegister::MatrixE);
                let ctm_f = self.read_context(ContextRegister::MatrixF);
                self.write_context(ContextRegister::MatrixA, a * ctm_a + b * ctm_c);
                self.write_context(ContextRegister::MatrixB, a * ctm_b + b * ctm_d);
                self.write_context(ContextRegister::MatrixC, c * ctm_a + d * ctm_c);
                self.write_context(ContextRegister::MatrixD, c * ctm_b + d * ctm_d);
                self.write_context(ContextRegister::MatrixE, e * ctm_a + f * ctm_c + ctm_e);
                self.write_context(ContextRegister::MatrixF, e * ctm_b + f * ctm_d + ctm_f);
                self.emit_host_command(HostCommandOpcode::Concat, &[a, b, c, d, e, f])?;
            }
            OpCode::CurrentMatrix => {
                for register in [
                    ContextRegister::MatrixA,
                    ContextRegister::MatrixB,
                    ContextRegister::MatrixC,
                    ContextRegister::MatrixD,
                    ContextRegister::MatrixE,
                    ContextRegister::MatrixF,
                ] {
                    let value = self.read_context(register);
                    self.operands.push(Value::Number(value));
                }
            }
            OpCode::SetFillGray => {
                let gray = self.pop_number(operator)?.clamp(0.0, 1.0);
                self.write_context(ContextRegister::FillRed, gray);
                self.write_context(ContextRegister::FillGreen, gray);
                self.write_context(ContextRegister::FillBlue, gray);
                self.write_host(HostRegister::FillColorSpace, COLOR_SPACE_GRAY);
                self.emit_paint_color(true, COLOR_SPACE_GRAY, &[gray])?;
            }
            OpCode::SetStrokeGray => {
                let gray = self.pop_number(operator)?.clamp(0.0, 1.0);
                self.write_context(ContextRegister::StrokeRed, gray);
                self.write_context(ContextRegister::StrokeGreen, gray);
                self.write_context(ContextRegister::StrokeBlue, gray);
                self.write_host(HostRegister::StrokeColorSpace, COLOR_SPACE_GRAY);
                self.emit_paint_color(false, COLOR_SPACE_GRAY, &[gray])?;
            }
            OpCode::SetFillRgbColor | OpCode::SetStrokeRgbColor => {
                let blue = self.pop_number(operator)?.clamp(0.0, 1.0);
                let green = self.pop_number(operator)?.clamp(0.0, 1.0);
                let red = self.pop_number(operator)?.clamp(0.0, 1.0);
                let (red_register, green_register, blue_register) = if op == OpCode::SetFillRgbColor
                {
                    (
                        ContextRegister::FillRed,
                        ContextRegister::FillGreen,
                        ContextRegister::FillBlue,
                    )
                } else {
                    (
                        ContextRegister::StrokeRed,
                        ContextRegister::StrokeGreen,
                        ContextRegister::StrokeBlue,
                    )
                };
                self.write_context(red_register, red);
                self.write_context(green_register, green);
                self.write_context(blue_register, blue);
                if op == OpCode::SetFillRgbColor {
                    self.write_host(HostRegister::FillColorSpace, COLOR_SPACE_RGB);
                    self.emit_paint_color(true, COLOR_SPACE_RGB, &[red, green, blue])?;
                } else {
                    self.write_host(HostRegister::StrokeColorSpace, COLOR_SPACE_RGB);
                    self.emit_paint_color(false, COLOR_SPACE_RGB, &[red, green, blue])?;
                }
            }
            OpCode::SetFillCmykColor | OpCode::SetStrokeCmykColor => {
                let black = self.pop_number(operator)?.clamp(0.0, 1.0);
                let yellow = self.pop_number(operator)?.clamp(0.0, 1.0);
                let magenta = self.pop_number(operator)?.clamp(0.0, 1.0);
                let cyan = self.pop_number(operator)?.clamp(0.0, 1.0);
                let registers = if op == OpCode::SetFillCmykColor {
                    [
                        HostRegister::FillCyan,
                        HostRegister::FillMagenta,
                        HostRegister::FillYellow,
                        HostRegister::FillBlack,
                    ]
                } else {
                    [
                        HostRegister::StrokeCyan,
                        HostRegister::StrokeMagenta,
                        HostRegister::StrokeYellow,
                        HostRegister::StrokeBlack,
                    ]
                };
                for (register, value) in registers.into_iter().zip([cyan, magenta, yellow, black]) {
                    self.write_host(register, value);
                }
                if op == OpCode::SetFillCmykColor {
                    self.write_host(HostRegister::FillColorSpace, COLOR_SPACE_CMYK);
                    self.emit_paint_color(true, COLOR_SPACE_CMYK, &[cyan, magenta, yellow, black])?;
                } else {
                    self.write_host(HostRegister::StrokeColorSpace, COLOR_SPACE_CMYK);
                    self.emit_paint_color(
                        false,
                        COLOR_SPACE_CMYK,
                        &[cyan, magenta, yellow, black],
                    )?;
                }
            }
            OpCode::SetFontId => {
                let id = self.pop_number(operator)?.max(0.0).trunc();
                self.write_host(HostRegister::TextFont, id);
            }
            OpCode::SetFontSize => {
                let size = self.pop_number(operator)?.max(0.0);
                self.write_host(HostRegister::TextSize, size);
            }
            OpCode::SetFont => {
                let (font_id, code_bytes) = match self.operands.pop() {
                    Some(Value::Number(id)) => (Some(id), None),
                    Some(Value::Dict(dict)) => {
                        let id = dict.get("FontId").and_then(|value| value.as_number());
                        let code_bytes = dict
                            .get("CodeBytes")
                            .or_else(|| dict.get("CodeLength"))
                            .and_then(|value| value.as_number())
                            .map(|value| value.max(0.0).trunc() as u8)
                            .filter(|value| matches!(value, 1 | 2));
                        (id, code_bytes)
                    }
                    Some(_) if self.mode == VmMode::Type4 => (None, None),
                    Some(_) => return Err(VmError::TypeMismatch(operator.to_string())),
                    None if self.mode == VmMode::Type4 => (None, None),
                    None => return Err(VmError::StackUnderflow(operator.to_string())),
                };
                if let Some(id) = font_id {
                    let id = id.max(0.0).trunc();
                    self.write_host(HostRegister::TextFont, id);
                    if let Some(code_bytes) = code_bytes {
                        let font_id = id as u32;
                        if let Ok(index) = self.fonts.binary_search_by_key(&font_id, |(id, _)| *id)
                        {
                            self.fonts[index].1.code_bytes = code_bytes;
                        }
                    }
                }
            }
            OpCode::Show => {
                let bytes = match self.operands.pop() {
                    Some(Value::String(bytes)) => bytes.borrow().clone(),
                    Some(_) if self.mode == VmMode::Type4 => Vec::new(),
                    Some(_) => return Err(VmError::TypeMismatch(operator.to_string())),
                    None if self.mode == VmMode::Type4 => Vec::new(),
                    None => return Err(VmError::StackUnderflow(operator.to_string())),
                };
                let font_id = self.read_host(HostRegister::TextFont).max(0.0).trunc() as u32;
                let size = if self.host_registers.is_set(HostRegister::TextSize) {
                    self.read_host(HostRegister::TextSize)
                } else {
                    1.0
                };
                let scale = if self
                    .host_registers
                    .is_set(HostRegister::TextHorizontalScale)
                {
                    self.read_host(HostRegister::TextHorizontalScale)
                } else {
                    100.0
                };
                let char_spacing = self.read_host(HostRegister::TextCharSpacing);
                let word_spacing = self.read_host(HostRegister::TextWordSpacing);
                let text_a = if self.host_registers.is_set(HostRegister::TextMatrixA) {
                    self.read_host(HostRegister::TextMatrixA)
                } else {
                    1.0
                };
                let text_b = self.read_host(HostRegister::TextMatrixB);
                let text_c = self.read_host(HostRegister::TextMatrixC);
                let text_d = if self.host_registers.is_set(HostRegister::TextMatrixD) {
                    self.read_host(HostRegister::TextMatrixD)
                } else {
                    1.0
                };
                let mut text_e = self.read_host(HostRegister::TextMatrixE);
                let mut text_f = self.read_host(HostRegister::TextMatrixF);
                let metrics = self.font_metrics(font_id).cloned();
                let code_bytes = metrics.as_ref().map_or(1, FontMetrics::code_bytes);
                let vertical = metrics.as_ref().is_some_and(FontMetrics::is_vertical);
                let codes: Vec<u32> = match &metrics {
                    Some(metrics) => metrics.split_codes(&bytes).collect(),
                    None => bytes.iter().map(|byte| u32::from(*byte)).collect(),
                };
                for code in codes {
                    let (paint_e, paint_f) = if vertical {
                        let (origin_x, origin_y) = metrics
                            .as_ref()
                            .map_or((0.0, 0.0), |metrics| metrics.vertical_origin(code));
                        let dx = -origin_x * size * scale / 100.0;
                        let dy = -origin_y * size;
                        (
                            text_e + dx * text_a + dy * text_c,
                            text_f + dx * text_b + dy * text_d,
                        )
                    } else {
                        (text_e, text_f)
                    };
                    if code <= MAX_SHOW_TEXT_CODE {
                        self.emit_host_command(
                            HostCommandOpcode::ShowText,
                            &[
                                font_id as f32,
                                text_a,
                                text_b,
                                text_c,
                                text_d,
                                paint_e,
                                paint_f,
                                code as f32,
                            ],
                        )?;
                    } else {
                        self.emit_host_command(
                            HostCommandOpcode::SetTextMatrix,
                            &[text_a, text_b, text_c, text_d, paint_e, paint_f, 0.0, 0.0],
                        )?;
                        self.emit_host_command(
                            HostCommandOpcode::ShowTextWide,
                            &[
                                font_id as f32,
                                f32::from(((code >> 16) & 0xffff) as u16),
                                f32::from((code & 0xffff) as u16),
                                0.0,
                                0.0,
                                0.0,
                                0.0,
                                0.0,
                            ],
                        )?;
                    }
                    let width = metrics
                        .as_ref()
                        .map_or(0.0, |metrics| metrics.width_for_code(code));
                    let word = if code_bytes == 1 && code == 0x20 {
                        word_spacing
                    } else {
                        0.0
                    };
                    let advance = if vertical {
                        width * size + char_spacing + word
                    } else {
                        (width * size + char_spacing + word) * scale / 100.0
                    };
                    if vertical {
                        text_e += advance * text_c;
                        text_f += advance * text_d;
                    } else {
                        text_e += advance * text_a;
                        text_f += advance * text_b;
                    }
                }
                self.write_host(HostRegister::TextMatrixA, text_a);
                self.write_host(HostRegister::TextMatrixB, text_b);
                self.write_host(HostRegister::TextMatrixC, text_c);
                self.write_host(HostRegister::TextMatrixD, text_d);
                self.write_host(HostRegister::TextMatrixE, text_e);
                self.write_host(HostRegister::TextMatrixF, text_f);
            }
            OpCode::EndText => {
                self.emit_host_command(HostCommandOpcode::EndText, &[])?;
            }
            OpCode::SetTextMatrix => {
                let f = self.pop_number(operator)?;
                let e = self.pop_number(operator)?;
                let d = self.pop_number(operator)?;
                let c = self.pop_number(operator)?;
                let b = self.pop_number(operator)?;
                let a = self.pop_number(operator)?;
                for (register, value) in [
                    (HostRegister::TextMatrixA, a),
                    (HostRegister::TextMatrixB, b),
                    (HostRegister::TextMatrixC, c),
                    (HostRegister::TextMatrixD, d),
                    (HostRegister::TextMatrixE, e),
                    (HostRegister::TextMatrixF, f),
                ] {
                    self.write_host(register, value);
                }
            }
            OpCode::FillStroke => return self.execute_fill_stroke(false),
            OpCode::EofillStroke => return self.execute_fill_stroke(true),
            OpCode::BeginGroup => return self.execute_begin_group(),
            OpCode::BeginGroupMeta => return self.execute_begin_group_meta(),
            OpCode::EndGroup => return self.execute_end_group(),
            OpCode::SetSoftMask => return self.execute_set_soft_mask(),
            OpCode::ClearSoftMask => return self.execute_clear_soft_mask(),
            OpCode::SetFillPattern => return self.execute_set_pattern(true),
            OpCode::SetStrokePattern => return self.execute_set_pattern(false),
            OpCode::SetFillShading => return self.execute_set_shading_pattern(true),
            OpCode::SetStrokeShading => return self.execute_set_shading_pattern(false),
            OpCode::ShowShading => return self.execute_show_shading(),
        }
        Ok(false)
    }

    /// Releases per-page execution state and returns its allocations to the
    /// allocator.  Program, mode, host payload and numeric host state are kept
    /// for the caller to overwrite/set; use this for page-jump VM reuse.
    pub fn reset_for_page(&mut self) {
        self.operands.clear();
        self.operands.shrink_to_fit();
        self.exec.clear();
        self.exec.shrink_to_fit();
        self.dicts.clear();
        self.dicts.shrink_to_fit();
        self.dicts.push(PsDict::new());
        self.dict_bindings = 0;
        self.saves.clear();
        self.saves.shrink_to_fit();
        self.gstates.clear();
        self.gstates.shrink_to_fit();
        self.numeric_gstates.clear();
        self.numeric_gstates.shrink_to_fit();
        self.host_commands.clear();
        self.host_commands.shrink_to_fit();
        self.next_save = 1;
        self.pages_emitted = 0;
    }

    fn reset_type4_sample(&mut self) {
        self.operands.clear();
        self.exec.clear();
        self.saves.clear();
        self.next_save = 1;
        self.pages_emitted = 0;
        if self.dicts.len() != 1 || !self.dicts[0].is_empty() {
            self.dicts.clear();
            self.dicts.push(PsDict::new());
            self.dict_bindings = 0;
        }
    }

    fn type4_sample_into(
        &mut self,
        program: &Arc<PsProgram>,
        inputs: &[f32],
        outputs: usize,
        out: &mut Vec<f32>,
    ) {
        self.reset_type4_sample();
        for input in inputs {
            self.operands.push(Value::Number(*input));
        }
        self.push_compiled(Arc::clone(program));
        let (_, steps) = self.run_limited_counted(100_000);
        crate::consume_type4_steps(steps);
        if self.operands.len() == outputs
            && self
                .operands
                .iter()
                .all(|value| matches!(value, Value::Number(_)))
        {
            for value in &self.operands {
                if let Value::Number(number) = value {
                    out.push(*number);
                }
            }
            return;
        }
        let skip = self
            .operands
            .iter()
            .filter(|value| value.as_number().is_some())
            .count()
            .saturating_sub(outputs);
        let mut skipped = 0usize;
        let mut pushed = 0usize;
        for value in &self.operands {
            if let Some(number) = value.as_number() {
                if skipped < skip {
                    skipped += 1;
                    continue;
                }
                if pushed < outputs {
                    out.push(number);
                    pushed += 1;
                }
            }
        }
        out.resize(out.len() + outputs.saturating_sub(pushed), 0.0);
    }
}

fn ps_dict_lookup(dict: &PsDict, keys: &[&str]) -> Option<Value> {
    keys.iter()
        .find_map(|key| dict.get(key).filter(|value| !matches!(value, Value::Null)))
}

fn ps_image_dimension(dict: &PsDict, keys: &[&str], default: u32) -> u32 {
    ps_dict_lookup(dict, keys)
        .and_then(|value| value.as_number())
        .map_or(default, |value| {
            if value.is_finite() {
                value.max(1.0).min(u32::MAX as f32) as u32
            } else {
                1
            }
        })
}

fn ps_image_ccitt_params(dict: &PsDict) -> Option<CcittParams> {
    let parms = match ps_dict_lookup(dict, &["DecodeParms", "DP"]) {
        Some(Value::Dict(parms)) => parms,
        _ => return None,
    };
    let number = |key: &str| {
        parms
            .get(key)
            .and_then(|value| value.as_number())
            .filter(|value| value.is_finite())
    };
    let black_is_1 = match parms.get("BlackIs1") {
        Some(Value::Bool(flag)) => flag,
        Some(Value::Number(value)) => value != 0.0,
        _ => false,
    };
    Some(CcittParams {
        k: number("K").unwrap_or(0.0).trunc().clamp(-32768.0, 32767.0) as i16,
        columns: number("Columns").unwrap_or(0.0).trunc().clamp(0.0, 65535.0) as u16,
        black_is_1,
    })
}

fn ps_image_bool(dict: &PsDict, keys: &[&str]) -> Result<Option<bool>, String> {
    let Some(value) = ps_dict_lookup(dict, keys) else {
        return Ok(None);
    };
    match value {
        Value::Bool(flag) => Ok(Some(flag)),
        Value::Number(number) => Ok(Some(number != 0.0)),
        _ => Err("ps image flag must be boolean".to_string()),
    }
}

fn ps_image_bits(dict: &PsDict, keys: &[&str], default: u8, label: &str) -> Result<u8, String> {
    let Some(value) = ps_dict_lookup(dict, keys).and_then(|value| value.as_number()) else {
        return Ok(default);
    };
    if !value.is_finite() || value.fract() != 0.0 || !(1.0..=16.0).contains(&value) {
        return Err(format!("{label} bit depth is invalid"));
    }
    Ok(value as u8)
}

fn ps_image_number_array(
    dict: &PsDict,
    keys: &[&str],
    label: &str,
) -> Result<Option<Vec<f32>>, String> {
    let Some(value) = ps_dict_lookup(dict, keys) else {
        return Ok(None);
    };
    let Value::Array(items) = value else {
        return Err(format!("{label} must be an array"));
    };
    let mut values = Vec::with_capacity(items.borrow().len());
    for item in items.borrow().iter() {
        match item {
            Value::Number(number) => values.push(*number),
            Value::Null => {}
            _ => return Err(format!("{label} entries must be numbers")),
        }
    }
    Ok(Some(values))
}

fn ps_image_matrix(dict: &PsDict, vm: &Vm<impl Clone>) -> [f32; 6] {
    if let Some(Value::Array(array)) = dict.get("ImageMatrix") {
        let matrix: Vec<f32> = array.borrow().iter().filter_map(Value::as_number).collect();
        if let Ok(matrix) = <[f32; 6]>::try_from(matrix) {
            return matrix;
        }
    }
    [
        vm.read_context(ContextRegister::MatrixA),
        vm.read_context(ContextRegister::MatrixB),
        vm.read_context(ContextRegister::MatrixC),
        vm.read_context(ContextRegister::MatrixD),
        vm.read_context(ContextRegister::MatrixE),
        vm.read_context(ContextRegister::MatrixF),
    ]
}

fn ps_image_stream(dict: &PsDict, context: &str) -> Result<LopdfStream, String> {
    let width = ps_image_dimension(dict, &["Width", "W"], 1);
    let height = ps_image_dimension(dict, &["Height", "H"], 1);
    ps_image_stream_with_size(dict, width, height, context)
}

fn ps_image_stream_with_size(
    dict: &PsDict,
    base_width: u32,
    base_height: u32,
    context: &str,
) -> Result<LopdfStream, String> {
    let mut pdf = LopdfDictionary::new();
    let mut content = None;
    for (key, value) in dict.0.borrow().iter() {
        if key == "DataSource" {
            content = Some(match value {
                Value::String(bytes) => bytes.borrow().clone(),
                _ => return Err(ps_image_error(context, "DataSource must be a string")),
            });
            continue;
        }
        let canonical = match key.as_str() {
            "W" => "Width",
            "H" => "Height",
            "BPC" => "BitsPerComponent",
            "CS" => "ColorSpace",
            "IM" => "ImageMask",
            "D" => "Decode",
            "DP" => "DecodeParms",
            other => other,
        };
        if canonical != key && dict.get(canonical).is_some() {
            continue;
        }
        let object = match canonical {
            "SMask" => ps_image_smask_object(value, base_width, base_height, context)?,
            "Mask" => ps_image_mask_object(value, base_width, base_height, context)?,
            _ => ps_value_to_object(value, 0)
                .ok_or_else(|| ps_image_key_error(context, canonical))?,
        };
        pdf.set(canonical, object);
    }
    let content = content.ok_or_else(|| ps_image_error(context, "has no DataSource"))?;
    Ok(LopdfStream::new(pdf, content))
}

#[cold]
fn ps_image_error(context: &str, detail: &str) -> String {
    format!("{context} {detail}")
}

#[cold]
fn ps_image_key_error(context: &str, key: &str) -> String {
    format!("{context} /{key} is not a direct object")
}

fn ps_image_smask_object(
    value: &Value,
    width: u32,
    height: u32,
    context: &str,
) -> Result<LopdfObject, String> {
    match value {
        Value::Null => Ok(LopdfObject::Null),
        Value::String(bytes) => {
            let mut pdf = LopdfDictionary::new();
            pdf.set("Width", i64::from(width));
            pdf.set("Height", i64::from(height));
            pdf.set("BitsPerComponent", 8i64);
            pdf.set("ColorSpace", LopdfObject::Name("DeviceGray".into()));
            Ok(LopdfObject::Stream(LopdfStream::new(
                pdf,
                bytes.borrow().clone(),
            )))
        }
        Value::Dict(mask) => {
            let mut stream = ps_image_stream_with_size(mask, width, height, context)?;
            if stream.dict.get(b"Width").is_err() {
                stream.dict.set("Width", i64::from(width));
            }
            if stream.dict.get(b"Height").is_err() {
                stream.dict.set("Height", i64::from(height));
            }
            if stream.dict.get(b"BitsPerComponent").is_err() {
                stream.dict.set("BitsPerComponent", 8i64);
            }
            if stream.dict.get(b"ColorSpace").is_err() {
                stream
                    .dict
                    .set("ColorSpace", LopdfObject::Name("DeviceGray".into()));
            }
            Ok(LopdfObject::Stream(stream))
        }
        _ => Err(ps_image_error(
            context,
            "/SMask must be a dictionary or string",
        )),
    }
}

fn ps_image_mask_object(
    value: &Value,
    width: u32,
    height: u32,
    context: &str,
) -> Result<LopdfObject, String> {
    match value {
        Value::Null => Ok(LopdfObject::Null),
        Value::Array(_) => {
            ps_value_to_object(value, 0).ok_or_else(|| ps_image_key_error(context, "Mask"))
        }
        Value::String(bytes) => {
            let mut pdf = LopdfDictionary::new();
            pdf.set("Width", i64::from(width));
            pdf.set("Height", i64::from(height));
            pdf.set("BitsPerComponent", 1i64);
            pdf.set("ImageMask", true);
            Ok(LopdfObject::Stream(LopdfStream::new(
                pdf,
                bytes.borrow().clone(),
            )))
        }
        Value::Dict(mask) => {
            let mut stream = ps_image_stream_with_size(mask, width, height, context)?;
            if stream.dict.get(b"Width").is_err() {
                stream.dict.set("Width", i64::from(width));
            }
            if stream.dict.get(b"Height").is_err() {
                stream.dict.set("Height", i64::from(height));
            }
            if stream.dict.get(b"BitsPerComponent").is_err() {
                stream.dict.set("BitsPerComponent", 1i64);
            }
            if stream.dict.get(b"ImageMask").is_err() {
                stream.dict.set("ImageMask", true);
            }
            Ok(LopdfObject::Stream(stream))
        }
        _ => Err(format!(
            "{context} /Mask must be an array or stencil dictionary"
        )),
    }
}

pub fn image_rasterizer_decoder(
    rasterizer: Arc<dyn ImageRasterizer>,
) -> Arc<dyn Fn(&PsDict) -> Option<ImageSpec>> {
    Arc::new(move |dict| decode_ps_image(dict, rasterizer.as_ref()))
}

pub fn decode_ps_image(dict: &PsDict, rasterizer: &dyn ImageRasterizer) -> Option<ImageSpec> {
    let stream = ps_image_stream(dict, "ps image").ok()?;
    let document = torcular_syntax::Document::new();
    let resources = LopdfDictionary::new();
    let defaults = DefaultColorSpaces::default();
    let (image, _note) = image_xobject_data(&document, &resources, &stream, &defaults)?;
    let (width, height, rgba) = rasterizer.decode(&image, 0, Bpc::Off)?;
    if width == 0 || height == 0 {
        return None;
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))?;
    if rgba.len() != expected {
        return None;
    }
    Some(crate::ps_vm::pdf_resources::rasterized_image_spec(
        &image, width, height, rgba,
    ))
}

fn ps_image_filter_name(name: &str) -> ImageFilter {
    match name {
        "DCTDecode" | "DCT" => ImageFilter::Dct,
        "JPXDecode" => ImageFilter::Jpx,
        "CCITTFaxDecode" | "CCF" => ImageFilter::Ccitt,
        "JBIG2Decode" => ImageFilter::Jbig2,
        _ => ImageFilter::Raw,
    }
}

fn ps_image_filter(dict: &PsDict) -> Result<ImageFilter, String> {
    let Some(value) = ps_dict_lookup(dict, &["Filter"]) else {
        return Ok(ImageFilter::Raw);
    };
    match value {
        Value::Name(name) => Ok(ps_image_filter_name(name.as_ref())),
        Value::Array(items) => {
            let mut filter = ImageFilter::Raw;
            for item in items.borrow().iter() {
                match item {
                    Value::Name(name) => {
                        let parsed = ps_image_filter_name(name.as_ref());
                        if parsed != ImageFilter::Raw {
                            filter = parsed;
                        }
                    }
                    Value::Null => {}
                    _ => return Err("ps image /Filter entries must be names".to_string()),
                }
            }
            Ok(filter)
        }
        _ => Err("ps image /Filter must be a name or array".to_string()),
    }
}

fn ps_value_to_object(value: &Value, depth: u8) -> Option<LopdfObject> {
    if depth > 8 {
        return None;
    }
    Some(match value {
        Value::Number(number) => {
            if number.is_finite() && number.fract() == 0.0 && number.abs() <= 9.0e15 {
                LopdfObject::Integer(*number as i64)
            } else {
                LopdfObject::Real(*number)
            }
        }
        Value::Bool(flag) => LopdfObject::Boolean(*flag),
        Value::Name(name) => LopdfObject::Name(name.as_bytes().to_vec().into()),
        Value::String(bytes) => {
            LopdfObject::String(bytes.borrow().clone().into(), LopdfStringFormat::Literal)
        }
        Value::Array(items) => {
            let mut objects = Vec::with_capacity(items.borrow().len());
            for item in items.borrow().iter() {
                objects.push(ps_value_to_object(item, depth + 1)?);
            }
            LopdfObject::Array(objects)
        }
        Value::Dict(dict) => {
            let mut object = LopdfDictionary::new();
            for (key, value) in dict.0.borrow().iter() {
                object.set(key.as_str(), ps_value_to_object(value, depth + 1)?);
            }
            LopdfObject::Dictionary(object)
        }
        Value::Null => LopdfObject::Null,
        Value::Exec(_) | Value::Mark | Value::Save(_) => return None,
    })
}

fn ps_image_color_space(value: &Value) -> Result<PdfColorSpace, String> {
    if let Value::Name(name) = value {
        if let Some(space) = PdfColorSpace::from_name(name.as_bytes()) {
            return Ok(space);
        }
        if name.eq_ignore_ascii_case("Lab") {
            return Ok(PdfColorSpace::Lab);
        }
    }
    let object = ps_value_to_object(value, 0)
        .ok_or_else(|| "ps image colour space is not a direct object".to_string())?;
    resolve_inline_color_space(&object, &|_| None)
        .ok_or_else(|| "ps image colour space is not resolved".to_string())
}

fn ps_image_data(dict: &PsDict, label: &str) -> Result<Vec<u8>, String> {
    match dict.get("DataSource") {
        Some(Value::String(bytes)) => Ok(bytes.borrow().clone()),
        Some(_) => Err(format!("{label} DataSource must be a string")),
        None => Err(format!("{label} has no DataSource")),
    }
}

fn ps_image_mask(
    dict: &PsDict,
    base_width: u32,
    base_height: u32,
) -> Result<Option<ImageMaskSpec>, String> {
    let Some(value) = ps_dict_lookup(dict, &["Mask"]) else {
        return Ok(None);
    };
    match value {
        Value::Array(items) => {
            let mut ranges = Vec::with_capacity(items.borrow().len());
            for item in items.borrow().iter() {
                match item {
                    Value::Number(number) => ranges.push(*number as i64),
                    Value::Null => {}
                    _ => return Err("ps image /Mask array entries must be numbers".to_string()),
                }
            }
            Ok(Some(ImageMaskSpec::Ranges(ranges)))
        }
        Value::Dict(mask) => {
            let width = ps_image_dimension(&mask, &["Width", "W"], base_width);
            let height = ps_image_dimension(&mask, &["Height", "H"], base_height);
            if ps_image_bool(&mask, &["ImageMask", "IM"])?.is_some_and(|flag| !flag) {
                return Err("ps image /Mask stencil must be an image mask".to_string());
            }
            let bits = ps_image_bits(&mask, &["BitsPerComponent", "BPC"], 1, "ps image /Mask")?;
            if bits != 1 {
                return Err(format!(
                    "ps image /Mask stencil uses {bits} bits per component; only 1-bit stencils are supported"
                ));
            }
            let filter = ps_image_filter(&mask)?;
            if filter != ImageFilter::Raw {
                return Err(format!(
                    "ps image /Mask with {filter:?} codec is not lowered without a rasterizer"
                ));
            }
            let decode = ps_image_number_array(&mask, &["Decode", "D"], "ps image /Mask /Decode")?;
            let data = ps_image_data(&mask, "ps image /Mask")?;
            Ok(Some(ImageMaskSpec::Stencil(MaskStencilSpec {
                width,
                height,
                data,
                decode,
            })))
        }
        Value::String(bytes) => Ok(Some(ImageMaskSpec::Stencil(MaskStencilSpec {
            width: base_width,
            height: base_height,
            data: bytes.borrow().clone(),
            decode: None,
        }))),
        _ => Err("ps image /Mask must be an array or stencil dictionary".to_string()),
    }
}

fn ps_image_smask(
    value: &Value,
    base_width: u32,
    base_height: u32,
) -> Result<Option<SoftMaskSpec>, String> {
    match value {
        Value::Null => Ok(None),
        Value::String(bytes) => Ok(Some(SoftMaskSpec {
            width: base_width,
            height: base_height,
            bits: 8,
            space: PdfColorSpace::Gray,
            data: bytes.borrow().clone(),
            decode: None,
            matte: None,
        })),
        Value::Dict(mask) => {
            let width = ps_image_dimension(mask, &["Width", "W"], base_width);
            let height = ps_image_dimension(mask, &["Height", "H"], base_height);
            if ps_image_bool(mask, &["ImageMask", "IM"])?.is_some_and(|flag| flag) {
                return Err("ps image /SMask image mask stencil is not lowered".to_string());
            }
            let filter = ps_image_filter(mask)?;
            if filter != ImageFilter::Raw {
                return Err(format!(
                    "ps image /SMask with {filter:?} codec is not lowered without a rasterizer"
                ));
            }
            let bits = ps_image_bits(mask, &["BitsPerComponent", "BPC"], 8, "ps image /SMask")?;
            let space = match ps_dict_lookup(mask, &["ColorSpace", "CS"]) {
                Some(space) => ps_image_color_space(&space)?,
                None => PdfColorSpace::Gray,
            };
            let decode = ps_image_number_array(mask, &["Decode", "D"], "ps image /SMask /Decode")?;
            let matte = ps_image_number_array(mask, &["Matte"], "ps image /SMask /Matte")?;
            let data = ps_image_data(mask, "ps image /SMask")?;
            Ok(Some(SoftMaskSpec {
                width,
                height,
                bits,
                space,
                data,
                decode,
                matte,
            }))
        }
        _ => Err("ps image /SMask must be a dictionary or string".to_string()),
    }
}

/// Compiles a token tree into the shared binary-encodable IR.
pub fn compile_program(tokens: &[PsToken]) -> Arc<PsProgram> {
    ps_ir::compile_arc(tokens)
}

/// Compiles a Type 4 numeric program and applies the shared e-graph
/// optimizer before handing it to the VM or wasm JIT.
pub fn compile_program_optimized(tokens: &[PsToken]) -> Arc<PsProgram> {
    Arc::new(ps_ir::compile_tokens(tokens).optimize())
}

/// Compiles a source program with per-instruction source spans.
pub fn compile_program_spanned(tokens: &[PsToken], spans: &[TokenSpan]) -> Arc<PsProgram> {
    Arc::new(ps_ir::compile_tokens_with_spans(tokens, Some(spans)))
}

/// Parses a PostScript program for the VM: comments, numbers, strings
/// `(…)`/hex `<…>`, literal names `/name`, immediate names `//name`, arrays
/// `[ ]`, dictionaries `<< >>` and procedures `{ }`.
pub fn parse_ps_program(source: &str) -> Result<Vec<PsToken>, VmError> {
    Ok(parse_ps_program_spanned(source)?.0)
}

/// Parses a program and returns the parallel source-span tree.
pub fn parse_ps_program_spanned(source: &str) -> Result<(Vec<PsToken>, Vec<TokenSpan>), VmError> {
    let bytes = source.as_bytes();
    let mut line_starts = vec![0u32];
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'\n' {
            line_starts.push((index + 1) as u32);
        }
    }
    let mut cursor = Parser {
        bytes,
        pos: 0,
        line_starts,
    };
    let (tokens, spans) = cursor.parse_sequence(false)?;
    cursor.skip_space();
    if cursor.pos != bytes.len() {
        return Err(VmError::TypeMismatch("parse".to_string()));
    }
    if let [PsToken::Proc(inner)] = tokens.as_slice() {
        let mut inner_spans = spans
            .first()
            .map(|span| span.children.clone())
            .unwrap_or_default();
        if inner_spans.len() != inner.len() {
            inner_spans = vec![TokenSpan::default(); inner.len()];
        }
        return Ok((inner.clone(), inner_spans));
    }
    Ok((tokens, spans))
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    line_starts: Vec<u32>,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn span(&self, start: usize, end: usize) -> SourceSpan {
        let start_u32 = start as u32;
        let line_index = self
            .line_starts
            .partition_point(|line_start| *line_start <= start_u32)
            .saturating_sub(1);
        let line = line_index as u32 + 1;
        let column =
            start_u32.saturating_sub(self.line_starts.get(line_index).copied().unwrap_or(0)) + 1;
        SourceSpan {
            start: start_u32,
            end: end as u32,
            line,
            column,
        }
    }

    fn skip_space(&mut self) {
        loop {
            while self.peek().is_some_and(|byte| byte.is_ascii_whitespace()) {
                self.pos += 1;
            }
            if self.peek() == Some(b'%') {
                while self.peek().is_some_and(|byte| byte != b'\n') {
                    self.pos += 1;
                }
            } else {
                break;
            }
        }
    }

    fn token_bytes(&mut self) -> Vec<u8> {
        let start = self.pos;
        while let Some(byte) = self.peek() {
            if byte.is_ascii_whitespace()
                || matches!(
                    byte,
                    b'{' | b'}' | b'[' | b']' | b'(' | b')' | b'<' | b'>' | b'%'
                )
            {
                break;
            }
            self.pos += 1;
        }
        self.bytes[start..self.pos].to_vec()
    }

    fn parse_string(&mut self) -> Result<Vec<u8>, VmError> {
        self.pos += 1;
        let mut depth = 1usize;
        let mut out = Vec::new();
        while let Some(byte) = self.peek() {
            self.pos += 1;
            match byte {
                b'(' => {
                    depth += 1;
                    out.push(byte);
                }
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(out);
                    }
                    out.push(byte);
                }
                b'\\' => {
                    let Some(escaped) = self.peek() else {
                        return Err(VmError::TypeMismatch("parse string".to_string()));
                    };
                    self.pos += 1;
                    match escaped {
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'b' => out.push(0x08),
                        b'f' => out.push(0x0c),
                        b'(' | b')' | b'\\' => out.push(escaped),
                        b'\n' => {}
                        b'0'..=b'7' => {
                            let mut value = u32::from(escaped - b'0');
                            for _ in 0..2 {
                                match self.peek() {
                                    Some(digit @ b'0'..=b'7') => {
                                        self.pos += 1;
                                        value = value * 8 + u32::from(digit - b'0');
                                    }
                                    _ => break,
                                }
                            }
                            out.push((value & 0xff) as u8);
                        }
                        other => out.push(other),
                    }
                }
                other => out.push(other),
            }
        }
        Err(VmError::TypeMismatch("parse string".to_string()))
    }

    fn parse_hex_string(&mut self) -> Result<Vec<u8>, VmError> {
        self.pos += 1;
        let mut digits = Vec::new();
        while let Some(byte) = self.peek() {
            self.pos += 1;
            if byte == b'>' {
                if digits.len() % 2 == 1 {
                    digits.push(b'0');
                }
                let mut out = Vec::with_capacity(digits.len() / 2);
                for pair in digits.chunks_exact(2) {
                    let hi = (pair[0] as char)
                        .to_digit(16)
                        .ok_or_else(|| VmError::TypeMismatch("parse hex string".to_string()))?;
                    let lo = (pair[1] as char)
                        .to_digit(16)
                        .ok_or_else(|| VmError::TypeMismatch("parse hex string".to_string()))?;
                    out.push(((hi << 4) | lo) as u8);
                }
                return Ok(out);
            }
            if !byte.is_ascii_whitespace() {
                if !byte.is_ascii_hexdigit() {
                    return Err(VmError::TypeMismatch("parse hex string".to_string()));
                }
                digits.push(byte);
            }
        }
        Err(VmError::TypeMismatch("parse hex string".to_string()))
    }

    fn parse_sequence(&mut self, nested: bool) -> Result<(Vec<PsToken>, Vec<TokenSpan>), VmError> {
        let mut tokens = Vec::new();
        let mut spans = Vec::new();
        loop {
            self.skip_space();
            let Some(byte) = self.peek() else {
                if nested {
                    return Err(VmError::TypeMismatch("parse proc".to_string()));
                }
                return Ok((tokens, spans));
            };
            let start = self.pos;
            match byte {
                b'}' => {
                    if !nested {
                        return Err(VmError::TypeMismatch("parse proc".to_string()));
                    }
                    self.pos += 1;
                    return Ok((tokens, spans));
                }
                b'{' => {
                    self.pos += 1;
                    let (inner_tokens, inner_spans) = self.parse_sequence(true)?;
                    let span = self.span(start, self.pos);
                    tokens.push(PsToken::Proc(inner_tokens));
                    spans.push(TokenSpan {
                        span,
                        children: inner_spans,
                    });
                }
                b'(' => {
                    let bytes = self.parse_string()?;
                    tokens.push(PsToken::String(bytes));
                    spans.push(TokenSpan {
                        span: self.span(start, self.pos),
                        children: Vec::new(),
                    });
                }
                b'<' => {
                    if self.bytes.get(self.pos + 1) == Some(&b'<') {
                        self.pos += 2;
                        tokens.push(PsToken::Op("<<".to_string()));
                        spans.push(TokenSpan {
                            span: self.span(start, self.pos),
                            children: Vec::new(),
                        });
                    } else {
                        let bytes = self.parse_hex_string()?;
                        tokens.push(PsToken::String(bytes));
                        spans.push(TokenSpan {
                            span: self.span(start, self.pos),
                            children: Vec::new(),
                        });
                    }
                }
                b'>' => {
                    if self.bytes.get(self.pos + 1) == Some(&b'>') {
                        self.pos += 2;
                        tokens.push(PsToken::Op(">>".to_string()));
                        spans.push(TokenSpan {
                            span: self.span(start, self.pos),
                            children: Vec::new(),
                        });
                    } else {
                        return Err(VmError::TypeMismatch("parse dict".to_string()));
                    }
                }
                b'[' => {
                    self.pos += 1;
                    tokens.push(PsToken::Op("[".to_string()));
                    spans.push(TokenSpan {
                        span: self.span(start, self.pos),
                        children: Vec::new(),
                    });
                }
                b']' => {
                    self.pos += 1;
                    tokens.push(PsToken::Op("]".to_string()));
                    spans.push(TokenSpan {
                        span: self.span(start, self.pos),
                        children: Vec::new(),
                    });
                }
                b'/' => {
                    if self.bytes.get(self.pos + 1) == Some(&b'/') {
                        self.pos += 2;
                        let name = String::from_utf8_lossy(&self.token_bytes()).into_owned();
                        tokens.push(PsToken::ImmediateName(name));
                    } else {
                        self.pos += 1;
                        let name = String::from_utf8_lossy(&self.token_bytes()).into_owned();
                        tokens.push(PsToken::LiteralName(name));
                    }
                    spans.push(TokenSpan {
                        span: self.span(start, self.pos),
                        children: Vec::new(),
                    });
                }
                _ => {
                    let word = String::from_utf8_lossy(&self.token_bytes()).into_owned();
                    if word.is_empty() {
                        return Err(VmError::TypeMismatch("parse".to_string()));
                    }
                    if let Ok(value) = word.parse::<f32>() {
                        tokens.push(PsToken::Number(value));
                    } else {
                        tokens.push(PsToken::Op(word));
                    }
                    spans.push(TokenSpan {
                        span: self.span(start, self.pos),
                        children: Vec::new(),
                    });
                }
            }
        }
    }
}

/// Evaluates a Type 4 program with the VM in compatibility mode.
pub(crate) fn eval_type4_vm(program: &[PsToken], inputs: &[f32], outputs: usize) -> Vec<f32> {
    let compiled = compile_program_optimized(program);
    eval_type4_vm_compiled(&compiled, inputs, outputs)
}

/// Evaluates one sample against a precompiled Type 4 procedure.
pub(crate) fn eval_type4_vm_compiled(
    program: &Arc<PsProgram>,
    inputs: &[f32],
    outputs: usize,
) -> Vec<f32> {
    let mut vm = Vm::new_type4();
    let mut out = Vec::with_capacity(outputs);
    vm.type4_sample_into(program, inputs, outputs, &mut out);
    out
}

/// Evaluates a row-major `count * inputs` grid with one VM instance and one
/// compiled procedure.  Returns `None` when the input stride is invalid.
pub(crate) fn eval_type4_vm_batch(
    program: &Arc<PsProgram>,
    input_data: &[f32],
    inputs: usize,
    outputs: usize,
) -> Option<Vec<f32>> {
    if inputs == 0 || input_data.len() % inputs != 0 {
        return None;
    }
    let count = input_data.len() / inputs;
    let mut vm = Vm::new_type4();
    let mut out = Vec::with_capacity(count.saturating_mul(outputs));
    for sample in input_data.chunks_exact(inputs) {
        if crate::type4_budget_exhausted() {
            return None;
        }
        vm.type4_sample_into(program, sample, outputs, &mut out);
    }
    if crate::type4_budget_exhausted() {
        return None;
    }
    Some(out)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckpointError(pub String);

impl fmt::Display for CheckpointError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CheckpointError {}

impl From<crate::ps_ir::IrError> for CheckpointError {
    fn from(error: crate::ps_ir::IrError) -> Self {
        Self(error.0)
    }
}

/// Host graphics/device-state codec for checkpoint serialization.  Checkpoint
/// transport embeds an opaque host byte string for `host: G` and each entry of
/// the gsave stack; implement this on the host state used by the VM.
pub trait CheckpointHostCodec: Sized {
    fn encode_checkpoint(&self, out: &mut Vec<u8>) -> Result<(), CheckpointError>;
    fn decode_checkpoint(bytes: &[u8]) -> Result<Self, CheckpointError>;

    fn estimated_checkpoint_bytes(&self) -> usize {
        0
    }
}

impl CheckpointHostCodec for () {
    fn encode_checkpoint(&self, _out: &mut Vec<u8>) -> Result<(), CheckpointError> {
        Ok(())
    }

    fn decode_checkpoint(bytes: &[u8]) -> Result<Self, CheckpointError> {
        if bytes.is_empty() {
            Ok(())
        } else {
            Err(CheckpointError(
                "unit host checkpoint payload must be empty".to_string(),
            ))
        }
    }
}

impl CheckpointHostCodec for u32 {
    fn encode_checkpoint(&self, out: &mut Vec<u8>) -> Result<(), CheckpointError> {
        put_u32(out, *self);
        Ok(())
    }

    fn decode_checkpoint(bytes: &[u8]) -> Result<Self, CheckpointError> {
        let [a, b, c, d] = bytes else {
            return Err(CheckpointError(
                "u32 host checkpoint payload must be four bytes".to_string(),
            ));
        };
        Ok(u32::from_le_bytes([*a, *b, *c, *d]))
    }

    fn estimated_checkpoint_bytes(&self) -> usize {
        4
    }
}

fn put_u8(out: &mut Vec<u8>, value: u8) {
    out.push(value);
}

fn put_var_u64(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let mut byte = u8::try_from(value & 0x7f).unwrap_or(0);
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

fn put_var_u32(out: &mut Vec<u8>, value: u32) {
    put_var_u64(out, u64::from(value));
}

fn put_var_len(out: &mut Vec<u8>, len: usize) -> Result<(), CheckpointError> {
    let value = u32::try_from(len)
        .map_err(|_| CheckpointError("snapshot collection too large".to_string()))?;
    put_var_u32(out, value);
    Ok(())
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

/// Content identity of a compiled program: a page snapshot stores this
/// 32-byte digest instead of the whole IR, so an 80 KiB Type 4 program costs
/// the same 32 bytes per saved page as a small one.
fn program_digest(program: &PsProgram) -> [u8; 32] {
    program.digest()
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), CheckpointError> {
    let len = u32::try_from(bytes.len())
        .map_err(|_| CheckpointError("checkpoint byte string too large".to_string()))?;
    put_u32(out, len);
    out.extend_from_slice(bytes);
    Ok(())
}

fn put_value(out: &mut Vec<u8>, value: &Value) -> Result<(), CheckpointError> {
    match value {
        Value::Number(number) => {
            put_u8(out, 0);
            put_u32(out, number.to_bits());
        }
        Value::Bool(value) => {
            put_u8(out, 1);
            put_u8(out, u8::from(*value));
        }
        Value::Name(name) => {
            put_u8(out, 2);
            put_bytes(out, name.as_bytes())?;
        }
        Value::String(bytes) => {
            put_u8(out, 3);
            put_bytes(out, &bytes.borrow())?;
        }
        Value::Exec(proc) => {
            put_u8(out, 4);
            put_u32(out, *proc);
        }
        Value::Array(values) => {
            put_u8(out, 5);
            let values = values.borrow();
            put_u32(
                out,
                u32::try_from(values.len())
                    .map_err(|_| CheckpointError("array too large".to_string()))?,
            );
            for value in values.iter() {
                put_value(out, value)?;
            }
        }
        Value::Dict(dict) => {
            put_u8(out, 6);
            put_dict(out, dict)?;
        }
        Value::Mark => put_u8(out, 7),
        Value::Save(id) => {
            put_u8(out, 8);
            put_u32(out, *id);
        }
        Value::Null => put_u8(out, 9),
    }
    Ok(())
}

fn put_image_alpha(
    alpha: Option<&ImageAlphaMask>,
    out: &mut Vec<u8>,
) -> Result<(), CheckpointError> {
    match alpha {
        None => out.push(0),
        Some(mask) => match &mask.kind {
            ImageAlphaKind::Coverage {
                width,
                height,
                data,
            } => {
                out.push(1);
                put_u32(out, *width);
                put_u32(out, *height);
                put_bytes(out, data)?;
            }
            ImageAlphaKind::Ranges {
                bits,
                components,
                ranges,
            } => {
                out.push(2);
                out.push(*bits);
                out.push(*components);
                put_u32(
                    out,
                    u32::try_from(ranges.len())
                        .map_err(|_| CheckpointError("image mask ranges too large".to_string()))?,
                );
                for value in ranges {
                    let value = i32::try_from(*value).map_err(|_| {
                        CheckpointError("image mask range overflows i32".to_string())
                    })?;
                    put_u32(out, value as u32);
                }
            }
        },
    }
    if let Some(mask) = alpha {
        match mask.matte {
            Some(matte) => {
                out.push(1);
                for channel in matte {
                    put_u32(out, channel.to_bits());
                }
            }
            None => out.push(0),
        }
    }
    Ok(())
}

pub(crate) fn get_image_alpha(
    reader: &mut CpReader<'_>,
) -> Result<Option<ImageAlphaMask>, CheckpointError> {
    let tag = reader.u8()?;
    let Some(kind) = (match tag {
        0 => None,
        1 => {
            let width = reader.u32()?;
            let height = reader.u32()?;
            let data = reader.bytes()?;
            Some(ImageAlphaKind::Coverage {
                width,
                height,
                data,
            })
        }
        2 => {
            let bits = reader.u8()?;
            let components = reader.u8()?;
            let count = reader.u32()? as usize;
            if count > reader.bytes.len() {
                return Err(CheckpointError(
                    "image mask range table is invalid".to_string(),
                ));
            }
            let mut ranges = Vec::with_capacity(count.min(1024));
            for _ in 0..count {
                ranges.push(i64::from(reader.u32()? as i32));
            }
            Some(ImageAlphaKind::Ranges {
                bits,
                components,
                ranges,
            })
        }
        other => {
            return Err(CheckpointError(format!(
                "unknown image alpha mask tag {other}"
            )))
        }
    }) else {
        return Ok(None);
    };
    let matte = match reader.u8()? {
        0 => None,
        1 => Some([
            f32::from_bits(reader.u32()?),
            f32::from_bits(reader.u32()?),
            f32::from_bits(reader.u32()?),
        ]),
        other => return Err(CheckpointError(format!("unknown image matte tag {other}"))),
    };
    Ok(Some(ImageAlphaMask { kind, matte }))
}

pub(crate) fn put_image_alpha_mask(
    alpha: Option<&ImageAlphaMask>,
    out: &mut Vec<u8>,
) -> Result<(), CheckpointError> {
    put_image_alpha(alpha, out)
}

fn put_dict(out: &mut Vec<u8>, dict: &PsDict) -> Result<(), CheckpointError> {
    let map = dict.0.borrow();
    put_u32(
        out,
        u32::try_from(map.len()).map_err(|_| CheckpointError("dict too large".to_string()))?,
    );
    put_var_len(out, dict.capacity())?;
    for (key, value) in map.iter() {
        put_bytes(out, key.as_bytes())?;
        put_value(out, value)?;
    }
    Ok(())
}

fn put_exec(out: &mut Vec<u8>, frame: &ExecFrame) {
    match frame {
        ExecFrame::Proc {
            proc,
            pc,
            remaining,
        } => {
            put_u8(out, 0);
            put_u32(out, *proc);
            put_u32(out, *pc);
            put_u32(out, *remaining);
        }
        ExecFrame::Loop { proc, pc } => {
            put_u8(out, 1);
            put_u32(out, *proc);
            put_u32(out, *pc);
        }
        ExecFrame::Forall {
            items,
            stride,
            next,
            proc,
        } => {
            put_u8(out, 2);
            put_u32(out, *stride);
            put_u32(out, *next);
            put_u32(out, *proc);
            put_u32(out, items.len() as u32);
            for item in items.iter() {
                // Forall items are already snapshots; fallback on allocation
                // is represented by an empty array in the rare impossible case.
                let _ = put_value(out, item);
            }
        }
        ExecFrame::For {
            current,
            step,
            limit,
            proc,
        } => {
            put_u8(out, 3);
            put_u32(out, current.to_bits());
            put_u32(out, step.to_bits());
            put_u32(out, limit.to_bits());
            put_u32(out, *proc);
        }
        ExecFrame::Stopped => put_u8(out, 4),
    }
}

fn put_undo(out: &mut Vec<u8>, undo: &Undo) -> Result<(), CheckpointError> {
    match undo {
        Undo::Dict { dict, key, old } => {
            put_u8(out, 0);
            put_dict(out, dict)?;
            put_bytes(out, key.as_bytes())?;
            match old {
                Some(value) => {
                    put_u8(out, 1);
                    put_value(out, value)?;
                }
                None => put_u8(out, 0),
            }
        }
        Undo::Array { array, index, old } => {
            put_u8(out, 1);
            let array = array.borrow();
            put_u32(out, array.len() as u32);
            for value in array.iter() {
                put_value(out, value)?;
            }
            put_u32(out, *index as u32);
            put_value(out, old)?;
        }
        Undo::String { bytes, index, old } => {
            put_u8(out, 2);
            put_bytes(out, &bytes.borrow())?;
            put_u32(out, *index as u32);
            put_u8(out, *old);
        }
    }
    Ok(())
}

struct CpReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> CpReader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], CheckpointError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| CheckpointError("checkpoint cursor overflow".to_string()))?;
        let bytes = self
            .bytes
            .get(self.pos..end)
            .ok_or_else(|| CheckpointError("truncated checkpoint".to_string()))?;
        self.pos = end;
        Ok(bytes)
    }

    fn u8(&mut self) -> Result<u8, CheckpointError> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, CheckpointError> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn var_u64(&mut self) -> Result<u64, CheckpointError> {
        let mut value = 0u64;
        let mut shift = 0u32;
        loop {
            let byte = self.u8()?;
            if shift >= 64 {
                return Err(CheckpointError("varint overflow".to_string()));
            }
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
            shift += 7;
        }
    }

    fn var_u32(&mut self) -> Result<u32, CheckpointError> {
        u32::try_from(self.var_u64()?)
            .map_err(|_| CheckpointError("varint exceeds u32".to_string()))
    }

    fn var_len(&mut self) -> Result<usize, CheckpointError> {
        usize::try_from(self.var_u32()?)
            .map_err(|_| CheckpointError("varint length overflow".to_string()))
    }

    fn u64(&mut self) -> Result<u64, CheckpointError> {
        let bytes = self.take(8)?;
        let mut array = [0u8; 8];
        array.copy_from_slice(bytes);
        Ok(u64::from_le_bytes(array))
    }

    fn bytes(&mut self) -> Result<Vec<u8>, CheckpointError> {
        let len = self.u32()? as usize;
        Ok(self.take(len)?.to_vec())
    }
}

fn put_shading(shading: &VmShading, out: &mut Vec<u8>) -> Result<(), CheckpointError> {
    match &shading.kind {
        VmShadingKind::Axial { start, end } => {
            out.push(2);
            for value in [start[0], start[1], end[0], end[1]] {
                put_u32(out, value.to_bits());
            }
        }
        VmShadingKind::Radial {
            start,
            start_radius,
            end,
            end_radius,
        } => {
            out.push(3);
            for value in [
                start[0],
                start[1],
                *start_radius,
                end[0],
                end[1],
                *end_radius,
            ] {
                put_u32(out, value.to_bits());
            }
        }
        VmShadingKind::Raster {
            width,
            height,
            bottom_up,
            bounds,
            pixels,
        } => {
            out.push(4);
            put_u32(out, *width);
            put_u32(out, *height);
            out.push(u8::from(*bottom_up));
            for value in bounds {
                put_u32(out, value.to_bits());
            }
            out.extend_from_slice(pixels);
        }
    }
    for value in shading.matrix {
        put_u32(out, value.to_bits());
    }
    put_var_len(out, shading.stops.len())?;
    for (offset, color) in &shading.stops {
        put_u32(out, offset.to_bits());
        for value in color {
            put_u32(out, value.to_bits());
        }
    }
    out.push(u8::from(shading.extend[0]) | (u8::from(shading.extend[1]) << 1));
    match shading.background {
        Some(color) => {
            out.push(1);
            for value in color {
                put_u32(out, value.to_bits());
            }
        }
        None => out.push(0),
    }
    match shading.bbox {
        Some(bbox) => {
            out.push(1);
            for value in bbox {
                put_u32(out, value.to_bits());
            }
        }
        None => out.push(0),
    }
    Ok(())
}

fn get_shading(reader: &mut CpReader<'_>) -> Result<VmShading, CheckpointError> {
    let kind = match reader.u8()? {
        2 => {
            let start = [f32::from_bits(reader.u32()?), f32::from_bits(reader.u32()?)];
            let end = [f32::from_bits(reader.u32()?), f32::from_bits(reader.u32()?)];
            VmShadingKind::Axial { start, end }
        }
        3 => {
            let start = [f32::from_bits(reader.u32()?), f32::from_bits(reader.u32()?)];
            let start_radius = f32::from_bits(reader.u32()?);
            let end = [f32::from_bits(reader.u32()?), f32::from_bits(reader.u32()?)];
            let end_radius = f32::from_bits(reader.u32()?);
            VmShadingKind::Radial {
                start,
                start_radius,
                end,
                end_radius,
            }
        }
        4 => {
            let width = reader.u32()?;
            let height = reader.u32()?;
            let pixel_count = (width as usize)
                .checked_mul(height as usize)
                .ok_or_else(|| CheckpointError("shading raster size overflow".to_string()))?;
            if width == 0 || height == 0 || pixel_count > SHADING_RASTER_MAX_PIXELS {
                return Err(CheckpointError(
                    "shading raster dimensions are invalid".to_string(),
                ));
            }
            let bottom_up = match reader.u8()? {
                0 => false,
                1 => true,
                _ => {
                    return Err(CheckpointError(
                        "shading raster row order is invalid".to_string(),
                    ))
                }
            };
            let mut bounds = [0.0f32; 4];
            for value in &mut bounds {
                *value = f32::from_bits(reader.u32()?);
            }
            if !bounds.iter().all(|value| value.is_finite()) {
                return Err(CheckpointError(
                    "shading raster bounds are invalid".to_string(),
                ));
            }
            let byte_len = pixel_count
                .checked_mul(4)
                .ok_or_else(|| CheckpointError("shading raster size overflow".to_string()))?;
            let bytes = reader.take(byte_len)?;
            VmShadingKind::Raster {
                width,
                height,
                bottom_up,
                bounds,
                pixels: Arc::from(bytes),
            }
        }
        tag => return Err(CheckpointError(format!("unknown shading kind tag {tag}"))),
    };
    let mut matrix = [0.0f32; 6];
    for value in &mut matrix {
        *value = f32::from_bits(reader.u32()?);
    }
    let stop_count = reader.var_len()?;
    if stop_count > reader.bytes.len().saturating_sub(reader.pos) / 20 {
        return Err(CheckpointError("shading stop table is invalid".to_string()));
    }
    let mut stops = Vec::with_capacity(stop_count);
    for _ in 0..stop_count {
        let offset = f32::from_bits(reader.u32()?);
        let color = [
            f32::from_bits(reader.u32()?),
            f32::from_bits(reader.u32()?),
            f32::from_bits(reader.u32()?),
            f32::from_bits(reader.u32()?),
        ];
        stops.push((offset, color));
    }
    let extend_bits = reader.u8()?;
    if extend_bits & !0b11 != 0 {
        return Err(CheckpointError(
            "shading extend flags are invalid".to_string(),
        ));
    }
    let extend = [extend_bits & 1 != 0, extend_bits & 2 != 0];
    let background = if reader.u8()? != 0 {
        Some([
            f32::from_bits(reader.u32()?),
            f32::from_bits(reader.u32()?),
            f32::from_bits(reader.u32()?),
            f32::from_bits(reader.u32()?),
        ])
    } else {
        None
    };
    let bbox = if reader.u8()? != 0 {
        Some([
            f32::from_bits(reader.u32()?),
            f32::from_bits(reader.u32()?),
            f32::from_bits(reader.u32()?),
            f32::from_bits(reader.u32()?),
        ])
    } else {
        None
    };
    Ok(VmShading {
        kind,
        matrix,
        stops,
        extend,
        background,
        bbox,
    })
}

fn put_tile_style(style: &VmTileStyle, out: &mut Vec<u8>) {
    for value in style.ctm {
        put_u32(out, value.to_bits());
    }
    for value in style.fill {
        put_u32(out, value.to_bits());
    }
    for value in style.stroke {
        put_u32(out, value.to_bits());
    }
    for value in [
        style.line_width,
        style.miter_limit,
        style.line_cap,
        style.line_join,
        style.dash_phase,
    ] {
        put_u32(out, value.to_bits());
    }
    out.push(style.dash_count);
    for value in style.dash {
        put_u32(out, value.to_bits());
    }
    for value in [
        style.fill_alpha,
        style.stroke_alpha,
        style.blend_mode,
        style.fill_profile,
        style.stroke_profile,
        style.render_intent,
        style.black_point,
    ] {
        put_u32(out, value.to_bits());
    }
    for value in style.text {
        put_u32(out, value.to_bits());
    }
}

fn read_finite_f32(reader: &mut CpReader<'_>) -> Result<f32, CheckpointError> {
    let value = f32::from_bits(reader.u32()?);
    if !value.is_finite() {
        return Err(CheckpointError(
            "tiling pattern style has a non-finite value".to_string(),
        ));
    }
    Ok(value)
}

fn get_tile_style(reader: &mut CpReader<'_>) -> Result<VmTileStyle, CheckpointError> {
    let mut ctm = [0.0f32; 6];
    for value in &mut ctm {
        *value = read_finite_f32(reader)?;
    }
    let mut fill = [0.0f32; 8];
    for value in &mut fill {
        *value = read_finite_f32(reader)?;
    }
    let mut stroke = [0.0f32; 8];
    for value in &mut stroke {
        *value = read_finite_f32(reader)?;
    }
    let line_width = read_finite_f32(reader)?;
    let miter_limit = read_finite_f32(reader)?;
    let line_cap = read_finite_f32(reader)?;
    let line_join = read_finite_f32(reader)?;
    let dash_phase = read_finite_f32(reader)?;
    let dash_count = reader.u8()?;
    if usize::from(dash_count) > 8 {
        return Err(CheckpointError(
            "tiling pattern dash count is invalid".to_string(),
        ));
    }
    let mut dash = [0.0f32; 8];
    for value in &mut dash {
        *value = read_finite_f32(reader)?;
    }
    let fill_alpha = read_finite_f32(reader)?;
    let stroke_alpha = read_finite_f32(reader)?;
    let blend_mode = read_finite_f32(reader)?;
    let fill_profile = read_finite_f32(reader)?;
    let stroke_profile = read_finite_f32(reader)?;
    let render_intent = read_finite_f32(reader)?;
    let black_point = read_finite_f32(reader)?;
    let mut text = [0.0f32; 13];
    for value in &mut text {
        *value = read_finite_f32(reader)?;
    }
    Ok(VmTileStyle {
        ctm,
        fill,
        stroke,
        line_width,
        miter_limit,
        line_cap,
        line_join,
        dash_phase,
        dash_count,
        dash,
        fill_alpha,
        stroke_alpha,
        blend_mode,
        fill_profile,
        stroke_profile,
        render_intent,
        black_point,
        text,
    })
}

fn tile_command_style_kind(opcode: u16) -> Option<bool> {
    match opcode {
        0..=5 | 20 | 21 | 24 | 25 | 35 | 36 | 38 | 39 | 40 | 41 | 45 => Some(false),
        6 | 7 | 8 | 9 | 11 | 12 | 13 | 19 | 34 | 37 | 42 | 43 | 44 => Some(true),
        _ => None,
    }
}

#[cold]
fn tile_codec_error(label: &str, detail: &str) -> CheckpointError {
    CheckpointError(format!("{label} {detail}"))
}

#[cold]
fn tile_opcode_codec_error(label: &str, opcode: u16) -> CheckpointError {
    CheckpointError(format!("{label} command opcode {opcode} is invalid"))
}

fn put_tile_commands(
    commands: &[VmTileCommand],
    label: &str,
    out: &mut Vec<u8>,
) -> Result<(), CheckpointError> {
    put_var_len(out, commands.len())?;
    for command in commands {
        let Some(expects_style) = tile_command_style_kind(command.opcode) else {
            return Err(tile_opcode_codec_error(label, command.opcode));
        };
        if expects_style != command.style.is_some() {
            return Err(tile_codec_error(label, "command style presence is invalid"));
        }
        if !command.args.iter().all(|value| value.is_finite()) {
            return Err(tile_codec_error(label, "command argument is not finite"));
        }
        put_u32(out, u32::from(command.opcode));
        for value in command.args {
            put_u32(out, value.to_bits());
        }
        if let Some(style) = &command.style {
            let finite = style.ctm.iter().all(|value| value.is_finite())
                && style.fill.iter().all(|value| value.is_finite())
                && style.stroke.iter().all(|value| value.is_finite())
                && style.line_width.is_finite()
                && style.miter_limit.is_finite()
                && style.line_cap.is_finite()
                && style.line_join.is_finite()
                && style.dash_phase.is_finite()
                && style.dash_count <= 8
                && style.dash.iter().all(|value| value.is_finite())
                && style.fill_alpha.is_finite()
                && style.stroke_alpha.is_finite()
                && style.blend_mode.is_finite()
                && style.fill_profile.is_finite()
                && style.stroke_profile.is_finite()
                && style.render_intent.is_finite()
                && style.black_point.is_finite()
                && style.text.iter().all(|value| value.is_finite());
            if !finite {
                return Err(tile_codec_error(label, "style is invalid"));
            }
            put_tile_style(style, out);
        }
    }
    Ok(())
}

fn get_tile_commands(
    reader: &mut CpReader<'_>,
    label: &str,
) -> Result<Vec<VmTileCommand>, CheckpointError> {
    let command_count = reader.var_len()?;
    if command_count > TILE_PATTERN_MAX_COMMANDS
        || command_count > reader.bytes.len().saturating_sub(reader.pos)
    {
        return Err(tile_codec_error(label, "command table is invalid"));
    }
    let mut commands = Vec::with_capacity(command_count.min(1024));
    for _ in 0..command_count {
        let opcode =
            u16::try_from(reader.u32()?).map_err(|_| tile_codec_error(label, "opcode overflow"))?;
        let Some(expects_style) = tile_command_style_kind(opcode) else {
            return Err(tile_opcode_codec_error(label, opcode));
        };
        let mut args = [0.0f32; 8];
        for value in &mut args {
            let number = f32::from_bits(reader.u32()?);
            if !number.is_finite() {
                return Err(tile_codec_error(label, "command argument is not finite"));
            }
            *value = number;
        }
        let style = if expects_style {
            Some(get_tile_style(reader)?)
        } else {
            None
        };
        commands.push(VmTileCommand {
            opcode,
            args,
            style,
        });
    }
    Ok(commands)
}

pub(crate) fn put_pattern(pattern: &VmPattern, out: &mut Vec<u8>) -> Result<(), CheckpointError> {
    if !pattern.matrix.iter().all(|value| value.is_finite())
        || !pattern.bbox.iter().all(|value| value.is_finite())
        || !pattern.x_step.is_finite()
        || !pattern.y_step.is_finite()
        || pattern.x_step <= 0.0
        || pattern.y_step <= 0.0
        || pattern.bbox[2] <= pattern.bbox[0]
        || pattern.bbox[3] <= pattern.bbox[1]
    {
        return Err(CheckpointError(
            "tiling pattern geometry is invalid".to_string(),
        ));
    }
    for value in pattern.matrix {
        put_u32(out, value.to_bits());
    }
    for value in pattern.bbox {
        put_u32(out, value.to_bits());
    }
    put_u32(out, pattern.x_step.to_bits());
    put_u32(out, pattern.y_step.to_bits());
    out.push(u8::from(pattern.colored));
    put_tile_commands(&pattern.commands, "tiling pattern", out)
}

fn get_pattern(reader: &mut CpReader<'_>) -> Result<VmPattern, CheckpointError> {
    let mut matrix = [0.0f32; 6];
    for value in &mut matrix {
        *value = f32::from_bits(reader.u32()?);
    }
    let mut bbox = [0.0f32; 4];
    for value in &mut bbox {
        *value = f32::from_bits(reader.u32()?);
    }
    let x_step = f32::from_bits(reader.u32()?);
    let y_step = f32::from_bits(reader.u32()?);
    if !matrix.iter().all(|value| value.is_finite())
        || !bbox.iter().all(|value| value.is_finite())
        || !x_step.is_finite()
        || !y_step.is_finite()
        || x_step <= 0.0
        || y_step <= 0.0
        || bbox[2] <= bbox[0]
        || bbox[3] <= bbox[1]
    {
        return Err(CheckpointError(
            "tiling pattern geometry is invalid".to_string(),
        ));
    }
    let colored = match reader.u8()? {
        0 => false,
        1 => true,
        _ => {
            return Err(CheckpointError(
                "tiling pattern paint type is invalid".to_string(),
            ))
        }
    };
    let commands = get_tile_commands(reader, "tiling pattern")?;
    Ok(VmPattern {
        matrix,
        bbox,
        x_step,
        y_step,
        colored,
        commands,
    })
}

pub(crate) fn put_soft_mask(mask: &VmSoftMask, out: &mut Vec<u8>) -> Result<(), CheckpointError> {
    if !mask.bbox.iter().all(|value| value.is_finite())
        || mask.bbox[2] <= mask.bbox[0]
        || mask.bbox[3] <= mask.bbox[1]
        || mask
            .backdrop
            .is_some_and(|backdrop| !backdrop.iter().all(|value| value.is_finite()))
    {
        return Err(CheckpointError("soft mask geometry is invalid".to_string()));
    }
    for value in mask.bbox {
        put_u32(out, value.to_bits());
    }
    out.push(u8::from(mask.luminosity));
    match mask.backdrop {
        Some(backdrop) => {
            out.push(1);
            for value in backdrop {
                put_u32(out, value.to_bits());
            }
        }
        None => out.push(0),
    }
    match &mask.transfer {
        Some(table) => {
            out.push(1);
            out.extend_from_slice(table);
        }
        None => out.push(0),
    }
    put_tile_commands(&mask.commands, "soft mask", out)
}

pub(crate) fn get_soft_mask(reader: &mut CpReader<'_>) -> Result<VmSoftMask, CheckpointError> {
    let mut bbox = [0.0f32; 4];
    for value in &mut bbox {
        *value = f32::from_bits(reader.u32()?);
    }
    if !bbox.iter().all(|value| value.is_finite()) || bbox[2] <= bbox[0] || bbox[3] <= bbox[1] {
        return Err(CheckpointError("soft mask geometry is invalid".to_string()));
    }
    let luminosity = match reader.u8()? {
        0 => false,
        1 => true,
        _ => {
            return Err(CheckpointError(
                "soft mask luminosity flag is invalid".to_string(),
            ))
        }
    };
    let backdrop = match reader.u8()? {
        0 => None,
        1 => {
            let mut backdrop = [0.0f32; 4];
            for value in &mut backdrop {
                *value = f32::from_bits(reader.u32()?);
            }
            if !backdrop.iter().all(|value| value.is_finite()) {
                return Err(CheckpointError("soft mask backdrop is invalid".to_string()));
            }
            Some(backdrop)
        }
        _ => {
            return Err(CheckpointError(
                "soft mask backdrop flag is invalid".to_string(),
            ))
        }
    };
    let transfer = match reader.u8()? {
        0 => None,
        1 => {
            let bytes = reader.take(256)?;
            let mut table = [0u8; 256];
            table.copy_from_slice(bytes);
            Some(table)
        }
        _ => {
            return Err(CheckpointError(
                "soft mask transfer flag is invalid".to_string(),
            ))
        }
    };
    let commands = get_tile_commands(reader, "soft mask")?;
    Ok(VmSoftMask {
        bbox,
        luminosity,
        backdrop,
        transfer,
        commands,
    })
}

/// Serializes the FontMetrics fields appended after the dense width table
/// in PSVC/PSPS/PSPC.
fn put_font_metrics_extra(metrics: &FontMetrics, out: &mut Vec<u8>) -> Result<(), CheckpointError> {
    put_var_len(out, metrics.codespaces.len())?;
    for range in &metrics.codespaces {
        put_var_u32(out, range.low);
        put_var_u32(out, range.high);
        out.push(range.bytes);
    }
    put_var_len(out, metrics.width_overrides.len())?;
    for (code, width) in &metrics.width_overrides {
        put_var_u32(out, *code);
        put_u32(out, width.to_bits());
    }
    put_var_len(out, metrics.vertical_origins.len())?;
    for (code, x, y) in &metrics.vertical_origins {
        put_var_u32(out, *code);
        put_u32(out, x.to_bits());
        put_u32(out, y.to_bits());
    }
    put_u32(out, metrics.default_vertical_origin_y.to_bits());
    put_u32(out, metrics.default_horizontal_width.to_bits());
    put_var_len(out, metrics.horizontal_width_overrides.len())?;
    for (code, width) in &metrics.horizontal_width_overrides {
        put_var_u32(out, *code);
        put_u32(out, width.to_bits());
    }
    put_var_len(out, metrics.text_map.len())?;
    for (code, text) in &metrics.text_map {
        put_var_u32(out, *code);
        put_bytes(out, text.as_bytes())?;
    }
    match &metrics.font_program {
        Some(program) => {
            out.push(1);
            out.push(program.format);
            put_bytes(out, &program.data)?;
        }
        None => out.push(0),
    }
    out.push((!metrics.base_name.is_empty()) as u8);
    if !metrics.base_name.is_empty() {
        put_bytes(out, metrics.base_name.as_bytes())?;
    }
    put_u8(out, u8::from(metrics.has_descriptor));
    put_u32(out, metrics.flags);
    for value in [metrics.font_weight, metrics.italic_angle] {
        match value {
            Some(value) => {
                out.push(1);
                put_u64(out, value.to_bits());
            }
            None => out.push(0),
        }
    }
    put_u8(out, u8::from(metrics.has_widths));
    put_var_len(out, metrics.glyph_names.len())?;
    for (code, name) in &metrics.glyph_names {
        put_var_u32(out, *code);
        put_bytes(out, name.as_bytes())?;
    }
    put_optional_cid_pairs(&metrics.cid_from_code, out)?;
    put_optional_cid_pairs(&metrics.embedded_cmap, out)?;
    match &metrics.cid_to_gid {
        Some(map) => {
            out.push(1);
            put_var_len(out, map.len())?;
            for gid in map {
                put_var_u32(out, u32::from(*gid));
            }
        }
        None => out.push(0),
    }
    out.push(
        u8::from(metrics.identity_encoding)
            | (u8::from(metrics.unicode_utf16) << 1)
            | (u8::from(metrics.standard_font_cid) << 2),
    );
    match &metrics.cid_ordering {
        Some(ordering) => {
            out.push(1);
            put_bytes(out, ordering.as_bytes())?;
        }
        None => out.push(0),
    }
    Ok(())
}

fn put_optional_cid_pairs(
    entries: &Option<Vec<(u32, u32)>>,
    out: &mut Vec<u8>,
) -> Result<(), CheckpointError> {
    match entries {
        Some(entries) => {
            out.push(1);
            put_var_len(out, entries.len())?;
            for (code, cid) in entries {
                put_var_u32(out, *code);
                put_var_u32(out, *cid);
            }
        }
        None => out.push(0),
    }
    Ok(())
}

fn get_optional_cid_pairs(
    reader: &mut CpReader<'_>,
) -> Result<Option<Vec<(u32, u32)>>, CheckpointError> {
    match reader.u8()? {
        0 => Ok(None),
        1 => {
            let count = reader.var_len()?;
            if count > reader.bytes.len() {
                return Err(CheckpointError(
                    "font metric CID map is invalid".to_string(),
                ));
            }
            let mut entries = Vec::with_capacity(count.min(1024));
            for _ in 0..count {
                entries.push((reader.var_u32()?, reader.var_u32()?));
            }
            entries.sort_by_key(|(code, _)| *code);
            entries.dedup_by_key(|(code, _)| *code);
            Ok(Some(entries))
        }
        _ => Err(CheckpointError(
            "font metric CID map tag is invalid".to_string(),
        )),
    }
}

/// Decodes the extra FontMetrics metadata written by
/// [`put_font_metrics_extra`].
fn get_font_metrics_extra(
    metrics: &mut FontMetrics,
    reader: &mut CpReader<'_>,
) -> Result<(), CheckpointError> {
    let codespace_count = reader.var_len()?;
    if codespace_count > reader.bytes.len() {
        return Err(CheckpointError(
            "font metric codespace table is invalid".to_string(),
        ));
    }
    let mut codespaces = Vec::with_capacity(codespace_count);
    for _ in 0..codespace_count {
        let range = CodespaceRange::new(reader.var_u32()?, reader.var_u32()?, reader.u8()?);
        if !range.is_supported() {
            return Err(CheckpointError(
                "font metric codespace range is unsupported".to_string(),
            ));
        }
        codespaces.push(range);
    }
    let width_count = reader.var_len()?;
    if width_count > reader.bytes.len() {
        return Err(CheckpointError(
            "font metric width override table is invalid".to_string(),
        ));
    }
    let mut width_overrides = Vec::with_capacity(width_count);
    for _ in 0..width_count {
        let code = reader.var_u32()?;
        width_overrides.push((code, f32::from_bits(reader.u32()?)));
    }
    width_overrides.sort_by_key(|(code, _)| *code);
    width_overrides.dedup_by_key(|(code, _)| *code);
    let origin_count = reader.var_len()?;
    if origin_count > reader.bytes.len() {
        return Err(CheckpointError(
            "font metric origin table is invalid".to_string(),
        ));
    }
    let mut vertical_origins = Vec::with_capacity(origin_count);
    for _ in 0..origin_count {
        let code = reader.var_u32()?;
        let x = f32::from_bits(reader.u32()?);
        let y = f32::from_bits(reader.u32()?);
        vertical_origins.push((code, x, y));
    }
    vertical_origins.sort_by_key(|(code, _, _)| *code);
    vertical_origins.dedup_by_key(|(code, _, _)| *code);
    let default_vertical_origin_y = f32::from_bits(reader.u32()?);
    let default_horizontal_width = f32::from_bits(reader.u32()?);
    let horizontal_count = reader.var_len()?;
    if horizontal_count > reader.bytes.len() {
        return Err(CheckpointError(
            "font metric horizontal width table is invalid".to_string(),
        ));
    }
    let mut horizontal_width_overrides = Vec::with_capacity(horizontal_count);
    for _ in 0..horizontal_count {
        let code = reader.var_u32()?;
        horizontal_width_overrides.push((code, f32::from_bits(reader.u32()?)));
    }
    horizontal_width_overrides.sort_by_key(|(code, _)| *code);
    horizontal_width_overrides.dedup_by_key(|(code, _)| *code);
    let text_count = reader.var_len()?;
    if text_count > reader.bytes.len() {
        return Err(CheckpointError(
            "font metric text map is invalid".to_string(),
        ));
    }
    let mut text_map = Vec::with_capacity(text_count.min(256));
    for _ in 0..text_count {
        let code = reader.var_u32()?;
        let bytes = reader.bytes()?;
        let text = String::from_utf8(bytes)
            .map_err(|_| CheckpointError("font metric text map is not UTF-8".to_string()))?;
        text_map.push((code, text));
    }
    text_map.sort_by_key(|(code, _)| *code);
    text_map.dedup_by_key(|(code, _)| *code);
    metrics.codespaces = codespaces;
    metrics.width_overrides = width_overrides;
    metrics.vertical_origins = vertical_origins;
    metrics.default_vertical_origin_y = default_vertical_origin_y;
    metrics.default_horizontal_width = default_horizontal_width;
    metrics.horizontal_width_overrides = horizontal_width_overrides;
    metrics.text_map = text_map;
    metrics.font_program = match reader.u8()? {
        0 => None,
        1 => {
            let format = reader.u8()?;
            let data = reader.bytes()?;
            Some(FontProgram { format, data })
        }
        _ => {
            return Err(CheckpointError(
                "font metric program tag is invalid".to_string(),
            ))
        }
    };
    metrics.base_name = match reader.u8()? {
        0 => String::new(),
        1 => String::from_utf8(reader.bytes()?)
            .map_err(|_| CheckpointError("font metric base name is not UTF-8".to_string()))?,
        _ => {
            return Err(CheckpointError(
                "font metric base name tag is invalid".to_string(),
            ))
        }
    };
    metrics.has_descriptor = match reader.u8()? {
        0 => false,
        1 => true,
        _ => {
            return Err(CheckpointError(
                "font metric descriptor flag is invalid".to_string(),
            ))
        }
    };
    metrics.flags = reader.u32()?;
    let read_optional_f64 = |reader: &mut CpReader<'_>| -> Result<Option<f64>, CheckpointError> {
        match reader.u8()? {
            0 => Ok(None),
            1 => Ok(Some(f64::from_bits(reader.u64()?))),
            _ => Err(CheckpointError(
                "font metric optional number tag is invalid".to_string(),
            )),
        }
    };
    metrics.font_weight = read_optional_f64(reader)?;
    metrics.italic_angle = read_optional_f64(reader)?;
    metrics.has_widths = match reader.u8()? {
        0 => false,
        1 => true,
        _ => {
            return Err(CheckpointError(
                "font metric widths flag is invalid".to_string(),
            ))
        }
    };
    let glyph_count = reader.var_len()?;
    if glyph_count > reader.bytes.len() {
        return Err(CheckpointError(
            "font metric glyph name table is invalid".to_string(),
        ));
    }
    let mut glyph_names = Vec::with_capacity(glyph_count.min(256));
    for _ in 0..glyph_count {
        let code = reader.var_u32()?;
        let name = String::from_utf8(reader.bytes()?)
            .map_err(|_| CheckpointError("font metric glyph name is not UTF-8".to_string()))?;
        glyph_names.push((code, name));
    }
    glyph_names.sort_by_key(|(code, _)| *code);
    glyph_names.dedup_by_key(|(code, _)| *code);
    metrics.glyph_names = glyph_names;
    metrics.cid_from_code = get_optional_cid_pairs(reader)?;
    metrics.embedded_cmap = get_optional_cid_pairs(reader)?;
    metrics.cid_to_gid = match reader.u8()? {
        0 => None,
        1 => {
            let count = reader.var_len()?;
            if count > reader.bytes.len() {
                return Err(CheckpointError(
                    "font metric CIDToGID map is invalid".to_string(),
                ));
            }
            let mut map = Vec::with_capacity(count.min(1024));
            for _ in 0..count {
                map.push(u16::try_from(reader.var_u32()?).map_err(|_| {
                    CheckpointError("font metric CIDToGID entry overflows u16".to_string())
                })?);
            }
            Some(map)
        }
        _ => {
            return Err(CheckpointError(
                "font metric CIDToGID tag is invalid".to_string(),
            ))
        }
    };
    let flags = reader.u8()?;
    if flags & !0x07 != 0 {
        return Err(CheckpointError(
            "font metric encoding flags are invalid".to_string(),
        ));
    }
    metrics.identity_encoding = flags & 1 != 0;
    metrics.unicode_utf16 = flags & 2 != 0;
    metrics.standard_font_cid = flags & 4 != 0;
    metrics.cid_ordering =
        match reader.u8()? {
            0 => None,
            1 => Some(String::from_utf8(reader.bytes()?).map_err(|_| {
                CheckpointError("font metric CID ordering is not UTF-8".to_string())
            })?),
            _ => {
                return Err(CheckpointError(
                    "font metric CID ordering tag is invalid".to_string(),
                ))
            }
        };
    Ok(())
}

fn get_value(reader: &mut CpReader<'_>) -> Result<Value, CheckpointError> {
    Ok(match reader.u8()? {
        0 => Value::Number(f32::from_bits(reader.u32()?)),
        1 => Value::Bool(reader.u8()? != 0),
        2 => {
            let bytes = reader.bytes()?;
            let name = String::from_utf8(bytes)
                .map_err(|_| CheckpointError("checkpoint name is not UTF-8".to_string()))?;
            Value::Name(Arc::from(name))
        }
        3 => Value::string(reader.bytes()?),
        4 => Value::Exec(reader.u32()?),
        5 => {
            let len = reader.u32()? as usize;
            let mut values = Vec::with_capacity(len);
            for _ in 0..len {
                values.push(get_value(reader)?);
            }
            Value::array(values)
        }
        6 => Value::Dict(get_dict(reader)?),
        7 => Value::Mark,
        8 => Value::Save(reader.u32()?),
        9 => Value::Null,
        tag => {
            return Err(CheckpointError(format!(
                "unknown checkpoint value tag {tag}"
            )))
        }
    })
}

fn get_dict(reader: &mut CpReader<'_>) -> Result<PsDict, CheckpointError> {
    let len = reader.u32()? as usize;
    let capacity = reader.var_len()?;
    let mut dict = PsDict::with_capacity(capacity);
    for _ in 0..len {
        let key = String::from_utf8(reader.bytes()?)
            .map_err(|_| CheckpointError("checkpoint dict key is not UTF-8".to_string()))?;
        let value = get_value(reader)?;
        dict.0.borrow_mut().insert(key, value);
    }
    Ok(dict)
}

fn get_exec(reader: &mut CpReader<'_>) -> Result<ExecFrame, CheckpointError> {
    Ok(match reader.u8()? {
        0 => ExecFrame::Proc {
            proc: reader.u32()?,
            pc: reader.u32()?,
            remaining: reader.u32()?,
        },
        1 => ExecFrame::Loop {
            proc: reader.u32()?,
            pc: reader.u32()?,
        },
        2 => {
            let stride = reader.u32()?;
            let next = reader.u32()?;
            let proc = reader.u32()?;
            let len = reader.u32()? as usize;
            let mut items = Vec::with_capacity(len);
            for _ in 0..len {
                items.push(get_value(reader)?);
            }
            ExecFrame::Forall {
                items: Arc::new(items),
                stride,
                next,
                proc,
            }
        }
        3 => ExecFrame::For {
            current: f32::from_bits(reader.u32()?),
            step: f32::from_bits(reader.u32()?),
            limit: f32::from_bits(reader.u32()?),
            proc: reader.u32()?,
        },
        4 => ExecFrame::Stopped,
        tag => {
            return Err(CheckpointError(format!(
                "unknown checkpoint frame tag {tag}"
            )))
        }
    })
}

fn get_undo(reader: &mut CpReader<'_>) -> Result<Undo, CheckpointError> {
    Ok(match reader.u8()? {
        0 => {
            let dict = get_dict(reader)?;
            let key = String::from_utf8(reader.bytes()?)
                .map_err(|_| CheckpointError("checkpoint undo key is not UTF-8".to_string()))?;
            let old = if reader.u8()? != 0 {
                Some(get_value(reader)?)
            } else {
                None
            };
            Undo::Dict { dict, key, old }
        }
        1 => {
            let len = reader.u32()? as usize;
            let mut values = Vec::with_capacity(len);
            for _ in 0..len {
                values.push(get_value(reader)?);
            }
            let index = reader.u32()? as usize;
            let old = get_value(reader)?;
            Undo::Array {
                array: Arc::new(RefCell::new(values)),
                index,
                old,
            }
        }
        2 => {
            let bytes = reader.bytes()?;
            let index = reader.u32()? as usize;
            let old = reader.u8()?;
            Undo::String {
                bytes: Arc::new(RefCell::new(bytes)),
                index,
                old,
            }
        }
        tag => {
            return Err(CheckpointError(format!(
                "unknown checkpoint undo tag {tag}"
            )))
        }
    })
}

/// PSVC v22 adds VM colour/group metadata (ICC profiles, CMYK shading
/// source samples) and profile/intent fields on tiled-cell style snapshots.
const CHECKPOINT_VERSION: u32 = 22;

impl<G: Clone + CheckpointHostCodec> VmCheckpoint<G> {
    /// Serializes a checkpoint (program, stacks, dictionaries, save chain,
    /// numeric host/device registers, numeric host-command queue, host/gsave
    /// state, page/control state).  Transient debug counters are reset on
    /// load.  Host state uses the [`CheckpointHostCodec`] impl.
    pub fn encode(&self) -> Result<Vec<u8>, CheckpointError> {
        let mut out = Vec::new();
        out.extend_from_slice(b"PSVC");
        put_u32(&mut out, CHECKPOINT_VERSION);
        put_u8(&mut out, self.mode as u8);
        self.context.encode(&mut out);
        self.host_registers.encode(&mut out);
        put_u64(&mut out, self.device_flags);
        put_u32(
            &mut out,
            u32::try_from(self.host_commands.len())
                .map_err(|_| CheckpointError("too many host commands".to_string()))?,
        );
        for command in &self.host_commands {
            put_u32(&mut out, u32::from(command.opcode));
            for arg in command.args {
                put_u32(&mut out, arg.to_bits());
            }
        }
        put_u32(&mut out, self.fonts.len() as u32);
        for (id, metrics) in &self.fonts {
            put_u32(&mut out, *id);
            put_u32(&mut out, metrics.default_width.to_bits());
            put_u8(&mut out, metrics.encoded_code_bytes());
            put_u32(&mut out, metrics.widths.len() as u32);
            for width in &metrics.widths {
                put_u32(&mut out, width.to_bits());
            }
            put_font_metrics_extra(metrics, &mut out)?;
        }
        put_u32(&mut out, self.images.len() as u32);
        for (id, image) in &self.images {
            put_u32(&mut out, *id);
            put_u32(&mut out, image.width);
            put_u32(&mut out, image.height);
            put_u8(&mut out, image.components);
            put_u8(&mut out, image.filter as u8);
            put_bytes(&mut out, &image.data)?;
            put_image_alpha(image.alpha.as_ref(), &mut out)?;
        }
        put_u32(&mut out, self.shadings.len() as u32);
        for (id, shading) in &self.shadings {
            put_u32(&mut out, *id);
            put_shading(shading, &mut out)?;
        }
        put_u32(&mut out, self.patterns.len() as u32);
        for (id, pattern) in &self.patterns {
            put_u32(&mut out, *id);
            put_pattern(pattern, &mut out)?;
        }
        put_u32(&mut out, self.soft_masks.len() as u32);
        for (id, mask) in &self.soft_masks {
            put_u32(&mut out, *id);
            put_soft_mask(mask, &mut out)?;
        }
        color_metadata::put_page_metadata(&self.metadata, &mut out)?;
        put_file_table(&self.files, &mut out)?;
        put_bytes(&mut out, &self.program.encode()?)?;
        put_u32(&mut out, self.operands.len() as u32);
        for value in &self.operands {
            put_value(&mut out, value)?;
        }
        put_u32(&mut out, self.exec.len() as u32);
        for frame in &self.exec {
            put_exec(&mut out, frame);
        }
        put_u32(&mut out, self.dicts.len() as u32);
        for dict in &self.dicts {
            put_dict(&mut out, dict)?;
        }
        put_u32(&mut out, self.dict_bindings as u32);
        put_u32(&mut out, self.saves.len() as u32);
        for frame in &self.saves {
            put_u32(&mut out, frame.id);
            put_u32(&mut out, frame.dicts.len() as u32);
            for dict in &frame.dicts {
                put_dict(&mut out, dict)?;
            }
            put_file_table(&frame.files, &mut out)?;
            put_u32(&mut out, frame.undo.len() as u32);
            for undo in &frame.undo {
                put_undo(&mut out, undo)?;
            }
        }
        put_u32(&mut out, self.next_save);
        put_u32(&mut out, self.pages_emitted);
        put_u64(&mut out, self.step_limit);
        put_u8(&mut out, u8::from(self.debug_enabled));
        put_u32(&mut out, self.sample_period);
        put_u32(&mut out, self.breakpoints.len() as u32);
        for breakpoint in &self.breakpoints {
            put_u64(&mut out, *breakpoint);
        }
        let mut host_bytes = Vec::new();
        self.host.encode_checkpoint(&mut host_bytes)?;
        put_bytes(&mut out, &host_bytes)?;
        put_u32(&mut out, self.gstates.len() as u32);
        for state in &self.gstates {
            let mut state_bytes = Vec::new();
            state.encode_checkpoint(&mut state_bytes)?;
            put_bytes(&mut out, &state_bytes)?;
        }
        put_u32(&mut out, self.numeric_gstates.len() as u32);
        for state in &self.numeric_gstates {
            state.context.encode(&mut out);
            state.host_registers.encode(&mut out);
            put_u64(&mut out, state.device_flags);
        }
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, CheckpointError> {
        let mut reader = CpReader { bytes, pos: 0 };
        if reader.take(4)? != b"PSVC" {
            return Err(CheckpointError("bad checkpoint magic".to_string()));
        }
        let version = reader.u32()?;
        if version != CHECKPOINT_VERSION {
            return Err(CheckpointError(
                "unsupported checkpoint version".to_string(),
            ));
        }
        let mode = match reader.u8()? {
            0 => VmMode::PostScript,
            1 => VmMode::Type4,
            other => return Err(CheckpointError(format!("unknown VM mode {other}"))),
        };
        let context = ContextRegisters::decode(&mut reader)?;
        let host_registers = HostRegisters::decode(&mut reader)?;
        let device_flags = reader.u64()?;
        let host_command_count = reader.u32()? as usize;
        let mut host_commands = Vec::with_capacity(host_command_count);
        for _ in 0..host_command_count {
            let opcode = u16::try_from(reader.u32()?)
                .map_err(|_| CheckpointError("host command opcode overflow".to_string()))?;
            let mut args = [0.0; HOST_COMMAND_ARGS];
            for slot in &mut args {
                *slot = f32::from_bits(reader.u32()?);
            }
            host_commands.push(HostCommand::from_raw(opcode, args));
        }
        let font_count = reader.u32()? as usize;
        let mut fonts = Vec::with_capacity(font_count);
        for _ in 0..font_count {
            let id = reader.u32()?;
            let default_width = f32::from_bits(reader.u32()?);
            let code_bytes = reader.u8()?;
            let width_count = reader.u32()? as usize;
            let mut widths = Vec::with_capacity(width_count);
            for _ in 0..width_count {
                widths.push(f32::from_bits(reader.u32()?));
            }
            let mut metrics =
                FontMetrics::from_encoded_code_bytes(widths, default_width, code_bytes);
            get_font_metrics_extra(&mut metrics, &mut reader)?;
            fonts.push((id, metrics));
        }
        let image_count = reader.u32()? as usize;
        let mut images = Vec::with_capacity(image_count.min(1024));
        for _ in 0..image_count {
            let id = reader.u32()?;
            let width = reader.u32()?;
            let height = reader.u32()?;
            let components = reader.u8()?;
            let filter = ImageFilter::from_u8(reader.u8()?)
                .ok_or_else(|| CheckpointError("unknown image filter".to_string()))?;
            let data = reader.bytes()?;
            let alpha = get_image_alpha(&mut reader)?;
            images.push((
                id,
                ImageSpec {
                    width,
                    height,
                    components,
                    filter,
                    data,
                    alpha,
                },
            ));
        }
        let shading_count = reader.u32()? as usize;
        let mut shadings = Vec::with_capacity(shading_count.min(1024));
        for _ in 0..shading_count {
            let id = reader.u32()?;
            shadings.push((id, get_shading(&mut reader)?));
        }
        let pattern_count = reader.u32()? as usize;
        if pattern_count > bytes.len() {
            return Err(CheckpointError(
                "checkpoint tiling pattern table is invalid".to_string(),
            ));
        }
        let mut patterns = Vec::with_capacity(pattern_count.min(1024));
        for _ in 0..pattern_count {
            let id = reader.u32()?;
            patterns.push((id, get_pattern(&mut reader)?));
        }
        let soft_mask_count = reader.u32()? as usize;
        if soft_mask_count > bytes.len() {
            return Err(CheckpointError(
                "checkpoint soft mask table is invalid".to_string(),
            ));
        }
        let mut soft_masks = Vec::with_capacity(soft_mask_count.min(1024));
        for _ in 0..soft_mask_count {
            let id = reader.u32()?;
            soft_masks.push((id, get_soft_mask(&mut reader)?));
        }
        let metadata = color_metadata::get_page_metadata(&mut reader, bytes.len())?;
        let files = get_file_table(&mut reader)?;
        let program_bytes = reader.bytes()?;
        let program = Arc::new(PsProgram::decode(&program_bytes)?);
        let operand_count = reader.u32()? as usize;
        let mut operands = Vec::with_capacity(operand_count);
        for _ in 0..operand_count {
            operands.push(get_value(&mut reader)?);
        }
        let exec_count = reader.u32()? as usize;
        let mut exec = Vec::with_capacity(exec_count);
        for _ in 0..exec_count {
            exec.push(get_exec(&mut reader)?);
        }
        let dict_count = reader.u32()? as usize;
        let mut dicts = Vec::with_capacity(dict_count);
        for _ in 0..dict_count {
            dicts.push(get_dict(&mut reader)?);
        }
        let dict_bindings = reader.u32()? as usize;
        let save_count = reader.u32()? as usize;
        let mut saves = Vec::with_capacity(save_count);
        for _ in 0..save_count {
            let id = reader.u32()?;
            let dict_count = reader.u32()? as usize;
            let mut dicts = Vec::with_capacity(dict_count);
            for _ in 0..dict_count {
                dicts.push(get_dict(&mut reader)?);
            }
            let files = get_file_table(&mut reader)?;
            let undo_count = reader.u32()? as usize;
            let mut undo = Vec::with_capacity(undo_count);
            for _ in 0..undo_count {
                undo.push(get_undo(&mut reader)?);
            }
            saves.push(SaveFrame {
                id,
                dicts,
                files,
                undo,
            });
        }
        let next_save = reader.u32()?;
        let pages_emitted = reader.u32()?;
        let step_limit = reader.u64()?;
        let debug_enabled = reader.u8()? != 0;
        let sample_period = reader.u32()?;
        let breakpoint_count = reader.u32()? as usize;
        let mut breakpoints = Vec::with_capacity(breakpoint_count);
        for _ in 0..breakpoint_count {
            breakpoints.push(reader.u64()?);
        }
        let host_bytes = reader.bytes()?;
        let host = G::decode_checkpoint(&host_bytes)?;
        let gstate_count = reader.u32()? as usize;
        let mut gstates = Vec::with_capacity(gstate_count);
        for _ in 0..gstate_count {
            let state_bytes = reader.bytes()?;
            gstates.push(G::decode_checkpoint(&state_bytes)?);
        }
        let numeric_gstate_count = reader.u32()? as usize;
        let mut numeric_gstates = Vec::with_capacity(numeric_gstate_count);
        for _ in 0..numeric_gstate_count {
            let context = ContextRegisters::decode(&mut reader)?;
            let host_registers = HostRegisters::decode(&mut reader)?;
            let device_flags = reader.u64()?;
            numeric_gstates.push(NumericGState {
                context,
                host_registers,
                device_flags,
            });
        }
        if reader.pos != bytes.len() {
            return Err(CheckpointError("trailing bytes in checkpoint".to_string()));
        }
        Ok(Self {
            mode,
            program,
            operands,
            exec,
            dicts,
            dict_bindings,
            saves,
            next_save,
            host,
            gstates,
            context,
            host_registers,
            device_flags,
            numeric_gstates,
            host_commands,
            fonts,
            images,
            shadings,
            patterns,
            soft_masks,
            metadata,
            files,
            pages_emitted,
            step_limit,
            debug_enabled,
            sample_period,
            breakpoints,
            debug: DebugRegisters::default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eval(source: &str, inputs: &[f32], outputs: usize) -> Vec<f32> {
        let program = parse_ps_program(source).expect("parse");
        eval_type4_vm(&program, inputs, outputs)
    }

    #[test]
    fn vm_is_the_default_mode() {
        assert_eq!(crate::postscript_mode(), crate::PostScriptMode::Vm);
    }

    #[test]
    fn type4_vm_matches_legacy_examples() {
        assert_eq!(
            eval(
                "{1.000000 2 1 roll 1.000000 2 1 roll 1.000000 2 1 roll 0 index 1.000000 cvr exch sub 2 1 roll 5 -1 roll 1.000000 cvr exch sub 5 1 roll 4 -1 roll 1.000000 cvr exch sub 4 1 roll 3 -1 roll 1.000000 cvr exch sub 3 1 roll 2 -1 roll 1.000000 cvr exch sub 2 1 roll pop}",
                &[0.5],
                4,
            ),
            vec![0.0, 0.0, 0.0, 0.5]
        );
        assert_eq!(eval("{dup mul}", &[-2.0], 1), vec![4.0]);
        assert_eq!(eval("{dup mul}", &[3.0], 1), vec![9.0]);
        assert_eq!(eval("{not}", &[0.0], 1), vec![1.0]);
        assert_eq!(eval("{not}", &[2.0], 1), vec![0.0]);
        assert_eq!(
            eval("{dup 0 lt {pop 0} {pop 1} ifelse}", &[-1.0], 1),
            vec![0.0]
        );
        assert_eq!(
            eval("{dup 0 lt {pop 0} {pop 1} ifelse}", &[2.0], 1),
            vec![1.0]
        );
        assert_eq!(eval("{3 {2 mul} repeat}", &[1.0], 1), vec![8.0]);
    }

    #[test]
    fn compiled_program_batches_reuse_one_vm() {
        let program = compile_program(&parse_ps_program("{dup mul}").expect("parse"));
        assert_eq!(
            eval_type4_vm_batch(&program, &[2.0, 3.0, -4.0], 1, 1),
            Some(vec![4.0, 9.0, 16.0])
        );
        assert_eq!(eval_type4_vm_batch(&program, &[2.0], 0, 1), None);
        let inputs = vec![2.0f32; 1000];
        let _budget = crate::Type4StepBudget::enter(1000);
        assert_eq!(eval_type4_vm_batch(&program, &inputs, 1, 1), None);
    }

    #[test]
    fn binary_ir_executes_through_vm() {
        let program = compile_program(
            &parse_ps_program("/x 2 def x 3 add showpage x 4 add showpage").expect("parse"),
        );
        let bytes = program.encode().expect("encode");
        let decoded = Arc::new(PsProgram::decode(&bytes).expect("decode"));
        let mut vm = Vm::<()>::default();
        vm.push_compiled(decoded);
        assert_eq!(vm.run().unwrap(), RunOutcome::PageBoundary);
        assert_eq!(vm.operands(), &[Value::Number(5.0)]);
        assert_eq!(vm.run().unwrap(), RunOutcome::PageBoundary);
        assert_eq!(vm.operands(), &[Value::Number(5.0), Value::Number(6.0)]);
    }

    #[test]
    fn dictionaries_arrays_strings_and_loops() {
        let program = parse_ps_program(
            "2 dict /m exch def /xs [1 2 3] def m /v xs 1 get put m /v get 10 add",
        )
        .expect("parse");
        let mut vm = Vm::<()>::default();
        vm.push_program(&program);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        assert_eq!(vm.operands(), &[Value::Number(12.0)]);

        let program =
            parse_ps_program("0 [1 2 3] {add} forall [10 20] {add} forall (ab) {add} forall")
                .expect("parse");
        let mut vm = Vm::<()>::default();
        vm.push_program(&program);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        assert_eq!(vm.operands(), &[Value::Number(231.0)]);

        let program =
            parse_ps_program("0 1 1 3 {add} for /i 0 def {/i i 1 add def i 3 ge {exit} if} loop i")
                .expect("parse");
        let mut vm = Vm::<()>::default();
        vm.push_program(&program);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        assert_eq!(vm.operands(), &[Value::Number(6.0), Value::Number(3.0)]);
    }

    #[test]
    fn postscript_domain_errors_raise_and_are_catchable_by_stopped() {
        for source in [
            "{1 0 div pop} stopped",
            "{1 0 mod pop} stopped",
            "{1 0 idiv pop} stopped",
            "{-1 sqrt pop} stopped",
            "{-1 ln pop} stopped",
            "{0 0 atan pop} stopped",
        ] {
            let program = parse_ps_program(source).expect("parse");
            let mut vm = Vm::<()>::default();
            vm.push_program(&program);
            assert_eq!(vm.run().unwrap(), RunOutcome::Completed, "{source}");
            assert_eq!(vm.operands(), &[Value::Bool(true)], "{source}");
        }
        let program = parse_ps_program("{7 -2 {pop 1} repeat pop} stopped").expect("parse");
        let mut vm = Vm::<()>::default();
        vm.push_program(&program);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        assert_eq!(vm.operands().last(), Some(&Value::Bool(true)));
    }

    #[test]
    fn stopped_catches_errors_and_records_registers() {
        let program = parse_ps_program("{bad-name} stopped").expect("parse");
        let mut vm = Vm::<()>::default();
        vm.write_control(ControlRegister::DebugEnabled, 1).unwrap();
        vm.push_program(&program);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        assert_eq!(vm.operands(), &[Value::Bool(true)]);
        assert!(vm.read_debug(DebugRegister::Steps) > 0);
        assert!(vm.read_debug(DebugRegister::Errors) > 0);
    }

    #[test]
    fn dictionaries_and_save_restore() {
        let program =
            parse_ps_program("/x 1 def save /s exch def 2 dict begin /y 3 def end s restore x")
                .expect("parse");
        let mut vm = Vm::<()>::default();
        vm.push_program(&program);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        assert_eq!(vm.operands(), &[Value::Number(1.0)]);
    }

    #[test]
    fn checkpoint_at_page_boundary_resumes_without_replaying_page_one() {
        let program =
            parse_ps_program("/base 1 def base 10 add showpage /base 2 def base 10 add showpage")
                .expect("parse");
        let mut vm = Vm::<u32>::with_host(0);
        vm.push_program(&program);
        assert_eq!(vm.run().unwrap(), RunOutcome::PageBoundary);
        assert_eq!(vm.page_count(), 1);
        assert_eq!(vm.operands(), &[Value::Number(11.0)]);
        let page_two = vm.checkpoint();

        *vm.host_mut() = 7;
        assert_eq!(vm.run().unwrap(), RunOutcome::PageBoundary);
        assert_eq!(vm.page_count(), 2);
        assert_eq!(vm.operands(), &[Value::Number(11.0), Value::Number(12.0)]);
        assert_eq!(*vm.host(), 7);

        vm.restore_checkpoint(page_two);
        assert_eq!(vm.page_count(), 1);
        assert_eq!(vm.operands(), &[Value::Number(11.0)]);
        assert_eq!(*vm.host(), 0);
        assert_eq!(vm.run().unwrap(), RunOutcome::PageBoundary);
        assert_eq!(vm.page_count(), 2);
        assert_eq!(vm.operands(), &[Value::Number(11.0), Value::Number(12.0)]);
    }

    #[test]
    fn breakpoint_step_sampling_and_source_spans() {
        let (tokens, spans) = parse_ps_program_spanned("1 2 add\n3 mul").expect("parse");
        let program = compile_program_spanned(&tokens, &spans);
        let entry = program.entry();
        assert_eq!(program.span(entry, 4).unwrap().line, 2);
        assert_eq!(program.span(entry, 4).unwrap().column, 3);
        let mut vm = Vm::<()>::with_program((), program, VmMode::PostScript);
        vm.write_control(ControlRegister::DebugEnabled, 1).unwrap();
        vm.write_control(ControlRegister::SamplePeriod, 2).unwrap();
        vm.set_breakpoint(entry, 4);
        assert_eq!(vm.run().unwrap(), RunOutcome::Breakpoint);
        assert_eq!(vm.operands(), &[Value::Number(3.0), Value::Number(3.0)]);
        assert_eq!(vm.read_debug(DebugRegister::BreakpointHits), 1);
        assert_eq!(vm.step().unwrap(), StepOutcome::Executed);
        assert_eq!(vm.operands(), &[Value::Number(9.0)]);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        assert!(vm.read_debug(DebugRegister::SampleCount) > 0);
        assert!(!vm.samples().is_empty());
    }

    #[test]
    fn trace_opcode_histogram_and_error_report_are_observable() {
        let program = parse_ps_program("1 2 add 10 mul").expect("parse");
        let mut vm = Vm::<()>::default();
        vm.write_control(ControlRegister::DebugEnabled, 1).unwrap();
        vm.push_program(&program);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        assert_eq!(vm.read_opcode_count(OpCode::Add as u8), 1);
        assert_eq!(vm.read_opcode_count(OpCode::Mul as u8), 1);
        let trace = vm.trace();
        assert!(!trace.is_empty());
        assert!(trace.len() <= TRACE_CAPACITY);
        assert_eq!(trace.last().unwrap().opcode, OpCode::Mul as u8);

        let program = parse_ps_program("bad-name").expect("parse");
        let mut vm = Vm::<()>::default();
        vm.write_control(ControlRegister::DebugEnabled, 1).unwrap();
        vm.push_program(&program);
        assert!(matches!(vm.run(), Err(VmError::Undefined(_))));
        let report = vm.last_error().expect("error report");
        assert!(matches!(report.error, VmError::Undefined(_)));
        assert_eq!(report.execution_depth, 1);
    }

    #[derive(Clone, Debug, PartialEq)]
    struct TestHost {
        value: f32,
        tag: u8,
    }

    impl CheckpointHostCodec for TestHost {
        fn encode_checkpoint(&self, out: &mut Vec<u8>) -> Result<(), CheckpointError> {
            out.extend_from_slice(&self.value.to_le_bytes());
            out.push(self.tag);
            Ok(())
        }

        fn decode_checkpoint(bytes: &[u8]) -> Result<Self, CheckpointError> {
            if bytes.len() != 5 {
                return Err(CheckpointError("bad test host payload".to_string()));
            }
            let value = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            Ok(Self {
                value,
                tag: bytes[4],
            })
        }

        fn estimated_checkpoint_bytes(&self) -> usize {
            5
        }
    }

    #[test]
    fn checkpoint_serializes_non_unit_host_and_gstates() {
        let mut vm = Vm::<TestHost>::with_host(TestHost { value: 1.5, tag: 7 });
        vm.push_program(&parse_ps_program("gsave 2 3 add").expect("parse"));
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        assert_eq!(vm.host().value, 1.5);
        *vm.host_mut() = TestHost { value: 4.0, tag: 9 };
        let checkpoint = vm.checkpoint();
        let bytes = checkpoint.encode().expect("encode checkpoint");
        let decoded = VmCheckpoint::<TestHost>::decode(&bytes).expect("decode checkpoint");
        assert_eq!(decoded.host(), TestHost { value: 4.0, tag: 9 });
        let mut restored = Vm::<TestHost>::with_host(TestHost { value: 0.0, tag: 0 });
        restored.restore_checkpoint(decoded);
        assert_eq!(*restored.host(), TestHost { value: 4.0, tag: 9 });
        restored.push_program(&parse_ps_program("grestore").expect("parse"));
        assert_eq!(restored.run().unwrap(), RunOutcome::Completed);
        assert_eq!(*restored.host(), TestHost { value: 1.5, tag: 7 });
    }

    #[test]
    fn checkpoint_serialization_roundtrip() {
        let program = parse_ps_program(
            "/a [1 2] def /s (ab) def /d 1 dict def save /saved exch def a 0 9 put s 0 65 put d /k 7 put showpage saved restore a 0 get s 0 get",
        )
        .expect("parse");
        let mut vm = Vm::<()>::default();
        vm.push_program(&program);
        assert_eq!(vm.run().unwrap(), RunOutcome::PageBoundary);
        let checkpoint = vm.checkpoint();
        let bytes = checkpoint.encode().expect("encode checkpoint");
        let decoded = VmCheckpoint::<()>::decode(&bytes).expect("decode checkpoint");
        assert_eq!(decoded.estimated_bytes(), checkpoint.estimated_bytes());
        let mut restored = Vm::<()>::default();
        restored.restore_checkpoint(decoded);
        // The checkpoint is at the showpage boundary; the post-showpage
        // restore path runs with the saved dictionary/array/string.
        assert_eq!(restored.run().unwrap(), RunOutcome::Completed);
    }

    #[test]
    fn checkpoint_cache_enforces_budget_and_lru() {
        let mut vm = Vm::<()>::default();
        vm.push_program(&parse_ps_program("1 showpage 2 showpage").expect("parse"));
        assert_eq!(vm.run().unwrap(), RunOutcome::PageBoundary);
        let first = vm.checkpoint();
        assert_eq!(vm.run().unwrap(), RunOutcome::PageBoundary);
        let second = vm.checkpoint();
        let mut cache = CheckpointCache::<()>::new(2, 1 << 20);
        assert!(cache.insert(0x100, first));
        assert!(cache.insert(0x200, second));
        assert_eq!(cache.len(), 2);
        assert!(cache.get(0x100).is_some());
        let third = vm.checkpoint();
        assert!(cache.insert(0x300, third));
        assert_eq!(cache.len(), 2);
        assert!(cache.get(0x200).is_none());
        assert!(cache.get(0x100).is_some());
        cache.set_limits(1, 1 << 20);
        assert_eq!(cache.len(), 1);
        assert!(cache.bytes() > 0);
    }

    #[test]
    fn save_restore_rolls_back_array_and_string_mutations() {
        let program = parse_ps_program(
            "/a [1 2] def /s (ab) def /d 1 dict def save /saved exch def a 0 9 put s 0 65 put d /k 7 put saved restore a 0 get s 0 get d /k known",
        )
        .expect("parse");
        let mut vm = Vm::<()>::default();
        vm.push_program(&program);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        assert_eq!(
            vm.operands(),
            &[Value::Number(1.0), Value::Number(97.0), Value::Bool(false)]
        );
    }

    #[test]
    fn gsave_grestore_snapshots_host_state_and_checkpoint() {
        let mut vm = Vm::<u32>::with_host(1);
        vm.write_context(ContextRegister::LineWidth, 2.0);
        vm.write_host(HostRegister::TextSize, 10.0);
        vm.set_device_flags(3);
        vm.push_program(&parse_ps_program("gsave").expect("parse"));
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        *vm.host_mut() = 9;
        vm.write_context(ContextRegister::LineWidth, 7.0);
        vm.write_host(HostRegister::TextSize, 24.0);
        vm.set_device_flags(5);
        let checkpoint = vm.checkpoint();
        vm.push_program(&parse_ps_program("grestore").expect("parse"));
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        assert_eq!(*vm.host(), 1);
        assert_eq!(vm.read_context(ContextRegister::LineWidth), 2.0);
        assert_eq!(vm.read_host(HostRegister::TextSize), 10.0);
        assert_eq!(vm.device_flags(), 3);
        *vm.host_mut() = 5;
        vm.restore_checkpoint(checkpoint);
        assert_eq!(*vm.host(), 9);
        assert_eq!(vm.read_context(ContextRegister::LineWidth), 7.0);
        assert_eq!(vm.read_host(HostRegister::TextSize), 24.0);
        assert_eq!(vm.device_flags(), 5);
    }

    #[test]
    fn two_independent_vms_run_original_and_translated_programs() {
        let original =
            compile_program(&parse_ps_program("/side 1 def side 10 add showpage").expect("parse"));
        let translated =
            compile_program(&parse_ps_program("/side 2 def side 10 add showpage").expect("parse"));
        let mut original_vm = Vm::<()>::with_program((), original, VmMode::PostScript);
        let mut translated_vm = Vm::<()>::with_program((), translated, VmMode::PostScript);

        assert_eq!(original_vm.run().unwrap(), RunOutcome::PageBoundary);
        assert_eq!(translated_vm.run().unwrap(), RunOutcome::PageBoundary);
        assert_eq!(original_vm.operands(), &[Value::Number(11.0)]);
        assert_eq!(translated_vm.operands(), &[Value::Number(12.0)]);
        let original_checkpoint = original_vm.checkpoint();

        original_vm.push_program(&parse_ps_program("/side 3 def side side add").expect("parse"));
        assert_eq!(original_vm.run().unwrap(), RunOutcome::Completed);
        assert_eq!(
            original_vm.operands(),
            &[Value::Number(11.0), Value::Number(6.0)]
        );
        assert_eq!(translated_vm.operands(), &[Value::Number(12.0)]);

        original_vm.restore_checkpoint(original_checkpoint);
        assert_eq!(original_vm.operands(), &[Value::Number(11.0)]);
        assert_eq!(translated_vm.operands(), &[Value::Number(12.0)]);
        assert_eq!(original_vm.run().unwrap(), RunOutcome::Completed);
        assert_eq!(original_vm.operands(), &[Value::Number(11.0)]);
        assert_eq!(translated_vm.operands(), &[Value::Number(12.0)]);
    }

    #[test]
    fn postscript_mode_is_strict_and_has_bitwise_not() {
        let program = parse_ps_program("0 not").expect("parse");
        let mut vm = Vm::<()>::default();
        vm.push_program(&program);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        assert_eq!(vm.operands(), &[Value::Number(-1.0)]);

        let program = parse_ps_program("-5 3 mod 5 -3 mod -5 -3 mod 13 5 mod").expect("parse");
        vm.push_program(&program);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        assert_eq!(
            &vm.operands()[1..],
            &[
                Value::Number(-2.0),
                Value::Number(2.0),
                Value::Number(-2.0),
                Value::Number(3.0)
            ]
        );

        let program = parse_ps_program("unknown-op").expect("parse");
        vm.push_program(&program);
        assert!(matches!(vm.run(), Err(VmError::Undefined(_))));
    }

    #[test]
    fn execution_stack_is_explicit_and_resumable() {
        let program = parse_ps_program("/p {1 showpage 2 3 add} def p").expect("parse");
        let mut vm = Vm::<()>::default();
        vm.push_program(&program);
        assert_eq!(vm.run().unwrap(), RunOutcome::PageBoundary);
        assert_eq!(vm.operands(), &[Value::Number(1.0)]);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        assert_eq!(vm.operands(), &[Value::Number(1.0), Value::Number(5.0)]);
    }

    #[test]
    fn context_register_bank_names_and_mask_round_trip() {
        assert_eq!(ContextRegister::ALL.len(), CONTEXT_REGISTER_COUNT);
        for register in ContextRegister::ALL {
            assert_eq!(ContextRegister::from_name(register.name()), Some(register));
        }
        let mut vm = Vm::<()>::default();
        vm.write_context(ContextRegister::PageWidth, 612.0);
        vm.write_context(ContextRegister::FillAlpha, 0.5);
        assert_eq!(vm.read_context(ContextRegister::PageWidth), 612.0);
        assert_eq!(vm.read_context(ContextRegister::FillAlpha), 0.5);
        assert_eq!(vm.context_registers().present_mask().count_ones(), 2);

        let program = parse_ps_program("/x 1 def x showpage x 2 add").expect("parse");
        vm.push_program(&program);
        assert_eq!(vm.run().unwrap(), RunOutcome::PageBoundary);
        let checkpoint = vm.checkpoint();
        let decoded =
            VmCheckpoint::<()>::decode(&checkpoint.encode().expect("encode")).expect("decode");
        let mut restored = Vm::<()>::default();
        restored.restore_checkpoint(decoded);
        assert_eq!(restored.read_context(ContextRegister::PageWidth), 612.0);
        assert_eq!(restored.read_context(ContextRegister::FillAlpha), 0.5);
        restored.clear_context();
        assert_eq!(restored.read_context(ContextRegister::PageWidth), 0.0);
        assert_eq!(restored.context_registers().present_mask(), 0);
    }

    #[test]
    fn compact_page_snapshot_resumes_and_restores_context() {
        let source = "/x 1 def /c 0.25 def x showpage /x 2 def x 10 add";
        let tokens = parse_ps_program(source).expect("parse");
        let program = compile_program(&tokens);
        let mut vm = Vm::<u32>::with_program(0, Arc::clone(&program), VmMode::PostScript);
        vm.write_context(ContextRegister::PageIndex, 0.0);
        vm.write_context(ContextRegister::PageWidth, 612.0);
        vm.write_context(ContextRegister::MatrixA, 1.0);
        assert_eq!(vm.run().unwrap(), RunOutcome::PageBoundary);
        assert_eq!(vm.page_count(), 1);
        let snapshot = vm.page_snapshot().expect("snapshot");
        assert_eq!(snapshot.page_count().unwrap(), 1);
        assert_eq!(snapshot.program_digest(), program_digest(&program));

        let mut jumped = Vm::<u32>::with_program(99, Arc::clone(&program), VmMode::PostScript);
        jumped.write_context(ContextRegister::PageIndex, 7.0);
        jumped
            .restore_page_snapshot(&snapshot, Arc::clone(&program))
            .expect("restore");
        assert_eq!(jumped.page_count(), 1);
        assert_eq!(jumped.read_context(ContextRegister::PageIndex), 0.0);
        assert_eq!(jumped.read_context(ContextRegister::PageWidth), 612.0);
        assert_eq!(jumped.read_context(ContextRegister::MatrixA), 1.0);
        assert_eq!(jumped.read_context(ContextRegister::FillAlpha), 0.0);
        assert_eq!(*jumped.host(), 0);
        assert_eq!(jumped.run().unwrap(), RunOutcome::Completed);
        assert_eq!(
            jumped.operands(),
            &[Value::Number(1.0), Value::Number(12.0)]
        );
    }

    #[test]
    fn page_snapshot_preserves_shared_mutable_values() {
        let tokens = parse_ps_program("/x [1 2] def x showpage x 0 9 put x 0 get").expect("parse");
        let program = compile_program(&tokens);
        let mut vm = Vm::<()>::with_program((), Arc::clone(&program), VmMode::PostScript);
        assert_eq!(vm.run().unwrap(), RunOutcome::PageBoundary);
        let snapshot = vm.page_snapshot().expect("snapshot");
        let mut jumped = Vm::<()>::with_program((), Arc::clone(&program), VmMode::PostScript);
        jumped
            .restore_page_snapshot(&snapshot, program)
            .expect("restore");
        assert_eq!(jumped.run().unwrap(), RunOutcome::Completed);
        let operands = jumped.operands();
        assert_eq!(operands[1], Value::Number(9.0));
        let Value::Array(array) = &operands[0] else {
            panic!("an array operand survives the snapshot");
        };
        assert_eq!(array.borrow()[0], Value::Number(9.0));
    }

    #[test]
    fn page_snapshot_handles_cyclic_arrays() {
        let tokens = parse_ps_program("/a 1 array def a 0 a put showpage a pop a 0 get length")
            .expect("parse");
        let program = compile_program(&tokens);
        let mut vm = Vm::<()>::with_program((), Arc::clone(&program), VmMode::PostScript);
        assert_eq!(vm.run().unwrap(), RunOutcome::PageBoundary);
        let snapshot = vm.page_snapshot().expect("snapshot");
        let mut jumped = Vm::<()>::with_program((), Arc::clone(&program), VmMode::PostScript);
        jumped
            .restore_page_snapshot(&snapshot, program)
            .expect("restore");
        assert_eq!(jumped.run().unwrap(), RunOutcome::Completed);
        assert_eq!(jumped.operands(), &[Value::Number(1.0)]);
    }

    #[test]
    fn page_snapshot_stays_small_with_a_large_program() {
        let mut source = String::from("/x 7 def /shape 1 array def x showpage x");
        for index in 0..4000 {
            source.push_str(&format!(" pop {index}"));
        }
        let tokens = parse_ps_program(&source).expect("parse");
        let program = compile_program(&tokens);
        let program_bytes = program.encode().expect("encode");
        assert!(program_bytes.len() > 8000, "program has a large IR");
        let mut vm = Vm::<()>::with_program((), Arc::clone(&program), VmMode::PostScript);
        vm.write_context(ContextRegister::PageIndex, 0.0);
        vm.write_context(ContextRegister::PageWidth, 612.0);
        vm.write_context(ContextRegister::FillAlpha, 0.25);
        assert_eq!(vm.run().unwrap(), RunOutcome::PageBoundary);
        let snapshot = vm.page_snapshot().expect("snapshot");
        assert!(
            snapshot.len() < 512,
            "snapshot is {} bytes, program is {} bytes",
            snapshot.len(),
            program_bytes.len()
        );
        assert!(snapshot.len() < program_bytes.len() / 16);
    }

    #[test]
    fn page_snapshot_rejects_a_different_program_and_cache_evicts_lru() {
        let first = compile_program(&parse_ps_program("/x 1 def x showpage x").expect("parse"));
        let second = compile_program(&parse_ps_program("1 2 add").expect("parse"));
        let mut vm = Vm::<()>::with_program((), Arc::clone(&first), VmMode::PostScript);
        assert_eq!(vm.run().unwrap(), RunOutcome::PageBoundary);
        let snapshot = vm.page_snapshot().expect("snapshot");
        let mut other = Vm::<()>::with_program((), Arc::clone(&second), VmMode::PostScript);
        assert!(other.restore_page_snapshot(&snapshot, second).is_err());
    }

    #[test]
    fn save_gc_drops_unreachable_frames_and_keeps_live_targets() {
        let mut vm = Vm::<()>::default();
        vm.push_program(&parse_ps_program("save pop").expect("parse"));
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        assert_eq!(vm.save_frame_count(), 1);
        vm.gc_saves();
        assert_eq!(vm.save_frame_count(), 0);

        let mut vm = Vm::<()>::default();
        vm.push_program(&parse_ps_program("save pop save").expect("parse"));
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        assert_eq!(vm.save_frame_count(), 2);
        vm.gc_saves();
        assert_eq!(vm.save_frame_count(), 1);
        vm.push_program(&parse_ps_program("restore").expect("parse"));
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        assert_eq!(vm.save_frame_count(), 0);

        let mut vm = Vm::<()>::default();
        vm.push_program(&parse_ps_program("save").expect("parse"));
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        vm.gc_saves();
        assert_eq!(vm.save_frame_count(), 1);
    }

    #[test]
    fn pdf_text_lowering_uses_resolved_font_metrics() {
        let content = b"BT /F1 12 Tf 10 20 Td (AB) Tj 5 0 Td (C) Tj ET";
        let (program, fonts) =
            compile_pdf_content_with_fonts(content, VmMode::PostScript, |name| {
                if name != "F1" {
                    return None;
                }
                let mut widths = vec![0.0; 68];
                widths[65] = 0.5;
                widths[66] = 0.6;
                widths[67] = 0.4;
                Some((7, FontMetrics::new(widths, 0.0)))
            })
            .expect("lower text");
        assert_eq!(fonts.len(), 1);
        let mut vm = Vm::<()>::default();
        for (id, metrics) in fonts {
            vm.define_font(id, metrics);
        }
        vm.push_compiled(program);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        let commands = vm.host_commands();
        assert_eq!(commands.len(), 4);
        assert_eq!(commands[0].opcode_name(), Some("show_text"));
        assert_eq!(commands[0].args[0], 7.0);
        assert_eq!(commands[0].args[5], 10.0);
        assert_eq!(commands[0].args[6], 20.0);
        assert_eq!(commands[0].args[7], 65.0);
        assert_eq!(commands[1].args[5], 16.0);
        assert_eq!(commands[1].args[7], 66.0);
        assert!((commands[2].args[5] - 15.0).abs() < 1e-4);
        assert_eq!(commands[2].args[7], 67.0);
        assert_eq!(commands[3].opcode_name(), Some("end_text"));

        let page = PageContent::from_pdf_content_with_fonts(
            content,
            ContextRegisters::default(),
            VmMode::PostScript,
            |name| {
                if name != "F1" {
                    return None;
                }
                let mut widths = vec![0.0; 68];
                widths[65] = 0.5;
                Some((7, FontMetrics::new(widths, 0.0)))
            },
        )
        .expect("page content");
        assert_eq!(page.fonts().len(), 1);
    }

    #[test]
    fn pdf_page_adapter_builds_content_with_page_fonts() {
        use torcular_syntax::lopdf::{dictionary, Object, Stream};
        let mut document = torcular_syntax::Document::with_version("1.7");
        let pages_id = document.new_object_id();
        let content_id = document.add_object(Stream::new(
            dictionary! {},
            b"q 10 0 0 10 0 0 cm /Im1 Do Q BT /F1 12 Tf (Hi) Tj ET".to_vec(),
        ));
        let image_id = document.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "ColorSpace" => "DeviceGray",
                "BitsPerComponent" => 8,
            },
            vec![128],
        ));
        let font_id = document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let resources = dictionary! {
            "Font" => dictionary! { "F1" => font_id },
            "XObject" => dictionary! { "Im1" => image_id },
        };
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
            "Resources" => resources,
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        document.trailer.set("Root", catalog_id);

        let content = pdf_page_content(
            &document,
            page_id,
            ContextRegisters::default(),
            VmMode::PostScript,
        )
        .expect("pdf page content");
        assert!(!content.fonts().is_empty());
        let bytes = content.encode().expect("encode page content");
        let decoded = PageContent::decode(&bytes).expect("decode page content");
        assert_eq!(decoded.images().len(), 1);
        let mut vm = Vm::<()>::default();
        decoded.restore_vm(&mut vm).expect("restore page content");
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        let names: Vec<&str> = vm
            .host_commands()
            .iter()
            .filter_map(HostCommand::opcode_name)
            .collect();
        assert!(names.contains(&"show_image"));
        assert!(names.contains(&"show_text"));
    }

    #[test]
    fn ps_image_dictionary_registers_and_emits_show_image() {
        let tokens = parse_ps_program(
            "<< /Width 2 /Height 2 /BitsPerComponent 8 /DataSource (abcd) /ImageMatrix [1 2 3 4 5 6] >> image",
        )
        .expect("parse");
        let mut vm = Vm::<()>::default();
        vm.push_program(&tokens);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        let commands = vm.host_commands();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].opcode_name(), Some("show_image"));
        assert_eq!(commands[0].args[0], 1.0);
        assert_eq!(commands[0].args[1], 1.0);
        assert_eq!(commands[0].args[6], 6.0);
        assert_eq!(
            vm.image_spec(1).expect("registered image").data,
            b"abcd".to_vec()
        );
    }

    #[test]
    fn image_registry_and_pdf_do_emit_show_image() {
        let mut vm = Vm::<()>::default();
        vm.define_image(
            7,
            ImageSpec {
                width: 2,
                height: 2,
                components: 1,
                filter: ImageFilter::Raw,
                data: vec![0, 64, 128, 255],
                alpha: None,
            },
        );
        vm.push_program(&parse_ps_program("7 showimageid").expect("parse"));
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        let commands = vm.host_commands();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].opcode_name(), Some("show_image"));
        assert_eq!(commands[0].args[0], 7.0);
        assert_eq!(commands[0].args[1], 1.0);
        assert_eq!(commands[0].args[4], 1.0);

        let content = b"q 100 0 0 100 10 20 cm /Im1 Do Q";
        let (program, fonts) = compile_pdf_content_with_resources(
            content,
            VmMode::PostScript,
            |_| None,
            |name| (name == "Im1").then_some(7),
        )
        .expect("lower image");
        assert!(fonts.is_empty());
        let mut vm = Vm::<()>::default();
        vm.define_image(
            7,
            ImageSpec {
                width: 2,
                height: 2,
                components: 1,
                filter: ImageFilter::Raw,
                data: vec![0, 64, 128, 255],
                alpha: None,
            },
        );
        vm.push_compiled(program);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        let page = PageContent::from_vm_minimal(&vm);
        let bytes = page.encode().expect("encode image content");
        let decoded = PageContent::decode(&bytes).expect("decode image content");
        assert_eq!(decoded.images().len(), 1);
        let mut restored = Vm::<()>::default();
        decoded
            .restore_vm(&mut restored)
            .expect("restore image content");
        assert_eq!(
            restored.image_spec(7).expect("image survived").data,
            vec![0, 64, 128, 255]
        );
        let commands = vm.host_commands();
        let names: Vec<&str> = commands
            .iter()
            .filter_map(HostCommand::opcode_name)
            .collect();
        assert_eq!(
            names,
            vec!["save_state", "concat", "show_image", "restore_state"]
        );
        assert_eq!(commands[2].args[0], 7.0);
        assert_eq!(commands[2].args[1], 100.0);
        assert_eq!(commands[2].args[5], 10.0);
        assert_eq!(commands[2].args[6], 20.0);
    }

    #[test]
    fn font_metrics_show_and_text_matrix_roundtrip() {
        let mut vm = Vm::<()>::default();
        let mut widths = vec![0.0; 67];
        widths[65] = 0.5;
        widths[66] = 1.0;
        vm.define_font(1, FontMetrics::new(widths, 0.0));
        let tokens = parse_ps_program("1 setfontid 10 setfontsize (AB) show").expect("parse");
        vm.push_program(&tokens);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        let commands = vm.host_commands();
        assert_eq!(commands.len(), 2);
        assert!(commands
            .iter()
            .all(|command| command.opcode_name() == Some("show_text")));
        assert_eq!(commands[0].args[0], 1.0);
        assert_eq!(commands[0].args[7], 65.0);
        assert_eq!(commands[0].args[5], 0.0);
        assert_eq!(commands[0].args[6], 0.0);
        assert_eq!(commands[1].args[7], 66.0);
        assert_eq!(commands[1].args[5], 5.0);
        assert_eq!(vm.read_host(HostRegister::TextMatrixE), 15.0);
        assert_eq!(vm.read_host(HostRegister::TextMatrixF), 0.0);

        let checkpoint = vm.checkpoint();
        let bytes = checkpoint.encode().expect("encode");
        let mut restored = Vm::<()>::default();
        restored.restore_checkpoint(VmCheckpoint::<()>::decode(&bytes).expect("decode"));
        assert_eq!(
            restored
                .font_metrics(1)
                .expect("font survived checkpoint")
                .width(65),
            0.5
        );

        let snapshot = vm.page_snapshot().expect("snapshot");
        let mut jumped = Vm::<()>::default();
        jumped
            .restore_page_snapshot(&snapshot, vm.program.clone())
            .expect("restore snapshot");
        assert_eq!(
            jumped
                .font_metrics(1)
                .expect("font survived snapshot")
                .width(66),
            1.0
        );

        let minimal = PageContent::from_vm_minimal(&vm);
        let encoded = minimal.encode().expect("encode content");
        let decoded = PageContent::decode(&encoded).expect("decode content");
        let mut content_vm = Vm::<()>::default();
        decoded
            .restore_vm(&mut content_vm)
            .expect("restore content");
        assert_eq!(
            content_vm
                .font_metrics(1)
                .expect("font survived content")
                .width(65),
            0.5
        );
    }

    #[test]
    fn two_byte_show_emits_big_endian_codes_and_advances() {
        let mut vm = Vm::<()>::default();
        let mut widths = vec![0.0; 65536];
        widths[0x0102] = 0.25;
        widths[0x0041] = 0.5;
        widths[0x0020] = 0.75;
        vm.define_font(1, FontMetrics::new_with_code_bytes(widths, 0.0, 2));
        let tokens =
            parse_ps_program("1 setfontid 10 setfontsize (\\001\\002\\000A) show").expect("parse");
        vm.push_program(&tokens);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        let commands = vm.host_commands();
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0].args[7], 0x0102 as f32);
        assert_eq!(commands[1].args[7], 0x0041 as f32);
        assert_eq!(commands[0].args[5], 0.0);
        assert_eq!(commands[1].args[5], 2.5);
        assert_eq!(vm.read_host(HostRegister::TextMatrixE), 7.5);

        let mut vm = Vm::<()>::default();
        let mut widths = vec![0.0; 65536];
        widths[0x0020] = 0.75;
        vm.define_font(1, FontMetrics::new_with_code_bytes(widths, 0.0, 2));
        let tokens =
            parse_ps_program("1 setfontid 10 setfontsize 100 setwordspacing (\\000\\040) show")
                .expect("parse");
        vm.push_program(&tokens);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        let commands = vm.host_commands();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].args[7], 0x0020 as f32);
        assert_eq!(vm.read_host(HostRegister::TextMatrixE), 7.5);
    }

    #[test]
    fn setfont_dictionary_can_switch_to_two_byte_codes() {
        let mut vm = Vm::<()>::default();
        vm.define_font(1, FontMetrics::new(vec![0.0; 256], 7.0));
        let tokens = parse_ps_program(
            "1 setfontid 10 setfontsize << /FontId 1 /CodeBytes 2 >> setfont (\\001\\002) show",
        )
        .expect("parse");
        vm.push_program(&tokens);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        let commands = vm.host_commands();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].args[7], 0x0102 as f32);
        assert_eq!(vm.read_host(HostRegister::TextMatrixE), 70.0);
        assert_eq!(vm.font_metrics(1).unwrap().code_bytes(), 2);
    }

    #[test]
    fn mixed_shift_jis_and_gbk_codes_advance_by_source_code() {
        let mut vm = Vm::<()>::default();
        let mut widths = vec![0.0; 65536];
        widths[0x82a0] = 0.75;
        widths[0x0041] = 0.5;
        vm.define_font(1, FontMetrics::new_with_encoding(widths, 0.0, 3, false));
        let tokens = parse_ps_program("1 setfontid 10 setfontsize (\\202\\240A) show")
            .expect("parse shift-jis");
        vm.push_program(&tokens);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        let commands = vm.host_commands();
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0].args[7], 0x82a0 as f32);
        assert_eq!(commands[1].args[7], 0x0041 as f32);
        assert_eq!(commands[1].args[5], 7.5);
        assert_eq!(vm.read_host(HostRegister::TextMatrixE), 12.5);

        let mut vm = Vm::<()>::default();
        let mut widths = vec![0.0; 65536];
        widths[0xb0a1] = 0.25;
        widths[0x0042] = 0.5;
        vm.define_font(1, FontMetrics::new_with_encoding(widths, 0.0, 4, false));
        let tokens =
            parse_ps_program("1 setfontid 10 setfontsize (\\260\\241B) show").expect("parse gbk");
        vm.push_program(&tokens);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        let commands = vm.host_commands();
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0].args[7], 0xb0a1 as f32);
        assert_eq!(commands[1].args[7], 0x0042 as f32);
        assert_eq!(commands[1].args[5], 2.5);
        assert_eq!(vm.read_host(HostRegister::TextMatrixE), 7.5);
    }

    #[test]
    fn vertical_font_metrics_advance_along_the_text_matrix_vertical_axis() {
        let mut vm = Vm::<()>::default();
        let mut widths = vec![0.0; 65536];
        widths[1] = -1.0;
        vm.define_font(1, FontMetrics::new_with_encoding(widths, 0.0, 2, true));
        let tokens = parse_ps_program(
            "1 0 1 0 10 20 settextmatrix 1 setfontid 10 setfontsize (\\000\\001) show",
        )
        .expect("parse vertical show");
        vm.push_program(&tokens);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        let commands = vm.host_commands();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].args[7], 1.0);
        assert_eq!(commands[0].args[5], 10.0);
        assert_eq!(commands[0].args[6], 20.0);
        assert_eq!(vm.read_host(HostRegister::TextMatrixE), 0.0);
        assert_eq!(vm.read_host(HostRegister::TextMatrixF), 20.0);
    }

    #[test]
    fn two_byte_font_metrics_roundtrip_serialization() {
        let tokens = parse_ps_program("/x 1 def").expect("parse");
        let program = compile_program(&tokens);
        let mut vm = Vm::<()>::with_program((), Arc::clone(&program), VmMode::PostScript);
        vm.define_font(7, FontMetrics::new_with_code_bytes(vec![0.1, 0.2], 0.3, 2));
        vm.define_font(
            8,
            FontMetrics::new_with_encoding(vec![0.4, 0.5], 0.6, 3, true),
        );
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);

        let checkpoint = vm.checkpoint();
        let bytes = checkpoint.encode().expect("encode checkpoint");
        let mut restored = Vm::<()>::default();
        restored.restore_checkpoint(VmCheckpoint::<()>::decode(&bytes).expect("decode"));
        let metrics = restored.font_metrics(7).expect("font checkpoint");
        assert_eq!(metrics.code_bytes(), 2);
        assert_eq!(metrics.width(0), 0.1);
        assert_eq!(metrics.default_width, 0.3);
        let metrics = restored.font_metrics(8).expect("variable font checkpoint");
        assert_eq!(metrics.code_bytes(), 3);
        assert!(metrics.is_vertical());

        let snapshot = vm.page_snapshot().expect("snapshot");
        let mut jumped = Vm::<()>::default();
        jumped
            .restore_page_snapshot(&snapshot, Arc::clone(&program))
            .expect("restore page snapshot");
        let metrics = jumped.font_metrics(7).expect("font snapshot");
        assert_eq!(metrics.code_bytes(), 2);
        assert_eq!(metrics.width(1), 0.2);
        let metrics = jumped.font_metrics(8).expect("variable font snapshot");
        assert_eq!(metrics.code_bytes(), 3);
        assert!(metrics.is_vertical());

        let page = PageContent::from_vm_minimal(&vm);
        let encoded = page.encode().expect("encode page content");
        let decoded = PageContent::decode(&encoded).expect("decode page content");
        let mut content_vm = Vm::<()>::default();
        decoded.restore_vm(&mut content_vm).expect("restore page");
        let metrics = content_vm.font_metrics(7).expect("font page content");
        assert_eq!(metrics.code_bytes(), 2);
        assert_eq!(metrics.default_width, 0.3);
        let metrics = content_vm.font_metrics(8).expect("variable font page");
        assert_eq!(metrics.code_bytes(), 3);
        assert!(metrics.is_vertical());
    }

    #[test]
    fn pdf_text_lowering_shares_codespace_splitting_with_vm() {
        let metrics = FontMetrics::new(Vec::new(), 0.25)
            .with_codespaces(vec![
                CodespaceRange::new(0x00, 0x7f, 1),
                CodespaceRange::new(0x8000, 0xffff, 2),
                CodespaceRange::new(0x810000, 0x81ffff, 3),
            ])
            .with_width_overrides(vec![(0x41, 0.5), (0x8001, 0.6), (0x810203, 0.8)]);
        let content = b"BT /F1 10 Tf <418001810203> Tj <41> Tj ET";
        let (program, fonts) =
            compile_pdf_content_with_fonts(content, VmMode::PostScript, |name| {
                (name == "F1").then(|| (1, metrics.clone()))
            })
            .expect("lower codespace text");
        assert_eq!(fonts, vec![(1, metrics)]);
        let mut vm = Vm::<()>::default();
        for (id, metrics) in fonts {
            vm.define_font(id, metrics);
        }
        vm.push_compiled(program);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        let commands = vm.host_commands();
        assert_eq!(commands.len(), 5);
        assert_eq!(commands[0].args[7] as u32, 0x41);
        assert_eq!(commands[1].args[7] as u32, 0x8001);
        assert_eq!(commands[2].args[7] as u32, 0x810203);
        assert_eq!(commands[3].args[7] as u32, 0x41);
        assert_eq!(commands[4].opcode_name(), Some("end_text"));
        assert!((commands[0].args[5] - 0.0).abs() < 1e-4);
        assert!((commands[3].args[5] - 19.0).abs() < 1e-4);
        assert!((vm.read_host(HostRegister::TextMatrixE) - 24.0).abs() < 1e-4);
    }

    #[test]
    fn four_byte_codespaces_split_emit_show_text_wide_and_advance() {
        assert!(CodespaceRange::new(0, MAX_SHOW_TEXT_CODE, 4).is_supported());
        assert!(CodespaceRange::new(0, u32::MAX, 4).is_supported());
        assert!(!CodespaceRange::new(0, u32::MAX, 5).is_supported());
        assert!(!CodespaceRange::new(2, 1, 1).is_supported());
        assert!(!CodespaceRange::new(0, 0x100, 1).is_supported());

        let metrics = FontMetrics::new(Vec::new(), 0.25)
            .with_codespaces(vec![
                CodespaceRange::new(0x00, 0xff, 1),
                CodespaceRange::new(0x0100_0000, 0x01ff_ffff, 4),
            ])
            .with_width_overrides(vec![(0x41, 0.5), (0x0102_0304, 0.75)]);
        assert_eq!(
            metrics
                .split_codes(&[0x01, 0x02, 0x03, 0x04, 0x41])
                .collect::<Vec<_>>(),
            vec![0x0102_0304, 0x41]
        );
        assert_eq!(metrics.width_for_code(0x0102_0304), 0.75);
        assert_eq!(metrics.width_for_code(0x99), 0.25);

        let mut vm = Vm::<()>::default();
        vm.define_font(1, metrics);
        vm.push_program(
            &parse_ps_program("1 setfontid 10 setfontsize (\\001\\002\\003\\004A) show")
                .expect("parse wide show"),
        );
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        let commands = vm.host_commands();
        assert_eq!(commands.len(), 3);
        assert_eq!(commands[0].opcode_name(), Some("set_text_matrix"));
        assert_eq!(commands[0].args, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0]);
        assert_eq!(commands[1].opcode, HostCommandOpcode::ShowTextWide as u16);
        assert_eq!(commands[1].opcode_name(), Some("show_text_wide"));
        assert_eq!(
            commands[1].args,
            [1.0, 0x0102 as f32, 0x0304 as f32, 0.0, 0.0, 0.0, 0.0, 0.0]
        );
        assert_eq!(commands[2].opcode_name(), Some("show_text"));
        assert_eq!(commands[2].args[7], 0x41 as f32);
        assert_eq!(commands[2].args[5], 7.5);
        assert!((vm.read_host(HostRegister::TextMatrixE) - 12.5).abs() < 1e-4);
    }

    #[test]
    fn exact_f32_limit_code_stays_on_normal_show_text() {
        let metrics = FontMetrics::new(Vec::new(), 0.25)
            .with_codespaces(vec![CodespaceRange::new(0x0100_0000, 0x01ff_ffff, 4)])
            .with_width_overrides(vec![(0x0100_0000, 0.4), (0x0100_0001, 0.6)]);
        let mut vm = Vm::<()>::default();
        vm.define_font(1, metrics);
        vm.push_program(
            &parse_ps_program(
                "1 setfontid 10 setfontsize (\\001\\000\\000\\000\\001\\000\\000\\001) show",
            )
            .expect("parse boundary show"),
        );
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        let commands = vm.host_commands();
        assert_eq!(commands.len(), 3);
        assert_eq!(commands[0].opcode_name(), Some("show_text"));
        assert_eq!(commands[0].args[7], MAX_SHOW_TEXT_CODE as f32);
        assert_eq!(commands[1].opcode_name(), Some("set_text_matrix"));
        assert_eq!(commands[1].args, [1.0, 0.0, 0.0, 1.0, 4.0, 0.0, 0.0, 0.0]);
        assert_eq!(commands[2].opcode_name(), Some("show_text_wide"));
        assert_eq!(
            commands[2].args,
            [1.0, 0x0100 as f32, 0x0001 as f32, 0.0, 0.0, 0.0, 0.0, 0.0]
        );
        assert!((vm.read_host(HostRegister::TextMatrixE) - 10.0).abs() < 1e-4);
    }

    #[test]
    fn invalid_codespaces_stay_on_legacy_shape_fallback() {
        let invalid = CodespaceRange::new(0, u32::MAX, 5);
        assert!(!invalid.is_supported());
        let metrics = FontMetrics::new(vec![0.5; 256], 0.0).with_codespaces(vec![invalid]);
        assert!(metrics.codespaces.is_empty());
        assert_eq!(metrics.code_bytes(), 1);
        let mut vm = Vm::<()>::default();
        vm.define_font(1, metrics);
        vm.push_program(&parse_ps_program("1 setfontid 10 setfontsize (A) show").expect("parse"));
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        let commands = vm.host_commands();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].args[7], 65.0);
        assert!((vm.read_host(HostRegister::TextMatrixE) - 5.0).abs() < 1e-4);
    }

    #[test]
    fn font_metrics_codespaces_and_origins_roundtrip_serialization() {
        let metrics = FontMetrics::new_with_encoding(vec![0.1, 0.2], 0.3, 1, true)
            .with_codespaces(vec![
                CodespaceRange::new(0x00, 0x7f, 1),
                CodespaceRange::new(0x810000, 0x81ffff, 3),
                CodespaceRange::new(0x0100_0000, 0x01ff_ffff, 4),
            ])
            .with_width_overrides(vec![(0x810203, 0.75), (0x0102_0304, 0.5)])
            .with_vertical_origins(vec![(1, 0.25, 0.75)], 0.9, 1.0, vec![(2, 0.6)]);
        let tokens = parse_ps_program("/x 1 def").expect("parse");
        let program = compile_program(&tokens);
        let mut vm = Vm::<()>::with_program((), Arc::clone(&program), VmMode::PostScript);
        vm.define_font(9, metrics.clone());
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);

        let bytes = vm.checkpoint().encode().expect("encode checkpoint");
        assert_eq!(&bytes[..4], b"PSVC");
        assert_eq!(
            u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            CHECKPOINT_VERSION
        );
        let checkpoint = VmCheckpoint::<()>::decode(&bytes).expect("decode checkpoint");
        let mut restored = Vm::<()>::default();
        restored.restore_checkpoint(checkpoint);
        assert_eq!(restored.font_metrics(9), Some(&metrics));

        let snapshot = vm.page_snapshot().expect("snapshot");
        assert_eq!(&snapshot.as_bytes()[..4], b"PSPS");
        assert_eq!(snapshot.as_bytes()[4], 19);
        let mut jumped = Vm::<()>::default();
        jumped
            .restore_page_snapshot(&snapshot, Arc::clone(&program))
            .expect("restore snapshot");
        assert_eq!(jumped.font_metrics(9), Some(&metrics));

        let page = PageContent::from_vm_minimal(&vm);
        let encoded = page.encode().expect("encode page content");
        assert_eq!(&encoded[..4], b"PSPC");
        assert_eq!(encoded[4], 21);
        let decoded = PageContent::decode(&encoded).expect("decode page content");
        assert_eq!(decoded.fonts(), &[(9, metrics.clone())]);
        let mut content_vm = Vm::<()>::default();
        decoded.restore_vm(&mut content_vm).expect("restore page");
        assert_eq!(content_vm.font_metrics(9), Some(&metrics));
    }

    #[cfg(feature = "ps-jit")]
    #[test]
    fn jit_bakes_codespace_and_vertical_origin_fonts() {
        let source = "{1 setfontid 10 setfontsize (A) show}";
        let codespace = FontMetrics::new(vec![0.5; 256], 0.0)
            .with_codespaces(vec![CodespaceRange::new(0x00, 0x7f, 1)]);
        crate::ps_jit::compile_with_mode_and_fonts(
            source,
            1,
            1,
            crate::ps_jit::MemoryMode::Owned,
            VmMode::PostScript,
            &[(1, codespace)],
        )
        .expect("JIT must bake codespace fonts");

        let origins = FontMetrics::new_with_encoding(vec![0.0; 65536], 0.0, 2, true)
            .with_vertical_origins(vec![(1, 0.25, 0.75)], 0.88, 1.0, vec![]);
        crate::ps_jit::compile_with_mode_and_fonts(
            source,
            1,
            1,
            crate::ps_jit::MemoryMode::Owned,
            VmMode::PostScript,
            &[(1, origins)],
        )
        .expect("JIT must bake vertical-origin fonts");
    }

    #[cfg(feature = "ps-jit")]
    #[test]
    fn jit_accepts_show_without_baked_fonts_for_valid_code_widths() {
        for source in ["1 setfontid 10 setfontsize (AB) show", "(\\001\\002) show"] {
            let program = compile_program(&parse_ps_program(source).expect("parse"));
            crate::ps_jit::compile_ir(&program, 1, 1)
                .unwrap_or_else(|error| panic!("JIT must accept show for {source}: {error:?}"));
        }
    }

    #[test]
    fn shading_registry_host_commands_and_protocol_roundtrip() {
        let axial = VmShading {
            kind: VmShadingKind::Axial {
                start: [0.0, 0.0],
                end: [100.0, 0.0],
            },
            matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            stops: vec![
                (0.0, [0.0, 0.0, 0.0, 1.0]),
                (0.5, [1.0, 0.0, 0.0, 1.0]),
                (1.0, [1.0, 1.0, 1.0, 1.0]),
            ],
            extend: [true, false],
            background: Some([0.25, 0.5, 0.75, 1.0]),
            bbox: Some([0.0, -10.0, 100.0, 10.0]),
        };
        let radial = VmShading {
            kind: VmShadingKind::Radial {
                start: [10.0, 20.0],
                start_radius: 5.0,
                end: [10.0, 20.0],
                end_radius: 40.0,
            },
            matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            stops: vec![(0.0, [1.0, 1.0, 1.0, 1.0]), (1.0, [0.0, 0.0, 1.0, 1.0])],
            extend: [false, false],
            background: None,
            bbox: None,
        };
        let raster = VmShading {
            kind: VmShadingKind::Raster {
                width: 2,
                height: 2,
                bottom_up: false,
                bounds: [0.0, 0.0, 10.0, 20.0],
                pixels: Arc::from(vec![
                    255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 128, 255, 255, 255, 0,
                ]),
            },
            matrix: [1.0, 0.0, 0.0, -1.0, 0.0, 20.0],
            stops: Vec::new(),
            extend: [false, false],
            background: Some([0.1, 0.2, 0.3, 1.0]),
            bbox: Some([0.0, 0.0, 10.0, 20.0]),
        };
        let mut vm = Vm::<()>::default();
        vm.define_shading(1, axial.clone());
        vm.define_shading(2, radial.clone());
        vm.define_shading(3, raster.clone());
        assert_eq!(vm.shading_spec(1), Some(&axial));
        assert_eq!(vm.shadings().len(), 3);
        vm.push_program(
            &parse_ps_program(
                "1 2 0 0 2 10 20 setfillshading 2 0 1 1 0 3 4 setstrokeshading                  2 0 0 2 10 20 concat 2 showshading",
            )
            .expect("parse shading pseudo ops"),
        );
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        let commands = vm.host_commands();
        let names: Vec<&str> = commands
            .iter()
            .filter_map(HostCommand::opcode_name)
            .collect();
        assert_eq!(
            names,
            vec![
                "set_fill_shading",
                "set_stroke_shading",
                "concat",
                "show_shading",
            ]
        );
        assert_eq!(commands[0].args[..7], [1.0, 2.0, 0.0, 0.0, 2.0, 10.0, 20.0]);
        assert_eq!(commands[0].args[7], 1.0);
        assert_eq!(commands[1].args[..7], [2.0, 0.0, 1.0, 1.0, 0.0, 3.0, 4.0]);
        assert_eq!(commands[1].args[7], 1.0);
        assert_eq!(commands[3].args[..7], [2.0, 2.0, 0.0, 0.0, 2.0, 10.0, 20.0]);
        assert_eq!(commands[3].args[7], 0.0);

        let checkpoint_bytes = vm.checkpoint().encode().expect("encode checkpoint");
        assert_eq!(&checkpoint_bytes[..4], b"PSVC");
        assert_eq!(
            u32::from_le_bytes([
                checkpoint_bytes[4],
                checkpoint_bytes[5],
                checkpoint_bytes[6],
                checkpoint_bytes[7],
            ]),
            CHECKPOINT_VERSION
        );
        let checkpoint = VmCheckpoint::<()>::decode(&checkpoint_bytes).expect("decode checkpoint");
        let mut restored = Vm::<()>::default();
        restored.restore_checkpoint(checkpoint);
        assert_eq!(restored.shading_spec(1), Some(&axial));
        assert_eq!(restored.shading_spec(2), Some(&radial));
        assert_eq!(restored.shading_spec(3), Some(&raster));

        let snapshot = vm.page_snapshot().expect("page snapshot");
        assert_eq!(&snapshot.as_bytes()[..4], b"PSPS");
        assert_eq!(snapshot.as_bytes()[4], 19);
        let mut jumped = Vm::<()>::with_program((), vm.program.clone(), VmMode::PostScript);
        jumped
            .restore_page_snapshot(&snapshot, vm.program.clone())
            .expect("restore page snapshot");
        assert_eq!(jumped.shading_spec(1), Some(&axial));
        assert_eq!(jumped.shading_spec(2), Some(&radial));
        assert_eq!(jumped.shading_spec(3), Some(&raster));

        let content = PageContent::from_vm_minimal(&vm);
        let encoded = content.encode().expect("encode page content");
        assert_eq!(&encoded[..4], b"PSPC");
        assert_eq!(encoded[4], 21);
        let decoded = PageContent::decode(&encoded).expect("decode page content");
        assert_eq!(decoded.shadings(), vm.shadings());
        let mut content_vm = Vm::<()>::default();
        decoded
            .restore_vm(&mut content_vm)
            .expect("restore content");
        assert_eq!(content_vm.shading_spec(1), Some(&axial));
        assert_eq!(content_vm.shading_spec(2), Some(&radial));
        assert_eq!(content_vm.shading_spec(3), Some(&raster));

        let mut old_checkpoint = checkpoint_bytes.clone();
        old_checkpoint[4..8].copy_from_slice(&19u32.to_le_bytes());
        assert!(VmCheckpoint::<()>::decode(&old_checkpoint).is_err());
        let mut old_snapshot = snapshot.as_bytes().to_vec();
        old_snapshot[4] = 16;
        assert!(PageSnapshot::from_bytes(old_snapshot).is_err());
        let mut old_content = encoded.clone();
        old_content[4] = 18;
        assert!(PageContent::decode(&old_content).is_err());
    }

    #[test]
    fn raster_shading_codec_rejects_invalid_payloads() {
        let shading = VmShading {
            kind: VmShadingKind::Raster {
                width: 2,
                height: 1,
                bottom_up: true,
                bounds: [0.0, 0.0, 1.0, 1.0],
                pixels: Arc::from(vec![1, 2, 3, 4, 5, 6, 7, 8]),
            },
            matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            stops: Vec::new(),
            extend: [false, false],
            background: None,
            bbox: Some([0.0, 0.0, 1.0, 1.0]),
        };
        let mut bytes = Vec::new();
        put_shading(&shading, &mut bytes).expect("encode raster shading");
        let decoded = get_shading(&mut CpReader {
            bytes: &bytes,
            pos: 0,
        })
        .expect("decode raster shading");
        assert_eq!(decoded, shading);

        let mut huge = bytes.clone();
        huge[1..5].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(get_shading(&mut CpReader {
            bytes: &huge,
            pos: 0
        })
        .is_err());

        let mut bad_row_order = bytes.clone();
        bad_row_order[9] = 2;
        assert!(get_shading(&mut CpReader {
            bytes: &bad_row_order,
            pos: 0
        })
        .is_err());

        let truncated = &bytes[..bytes.len() - 1];
        assert!(get_shading(&mut CpReader {
            bytes: truncated,
            pos: 0
        })
        .is_err());
    }

    #[test]
    fn host_registers_commands_and_device_flags_roundtrip() {
        let tokens = parse_ps_program("/x 1 def x showpage").expect("parse");
        let program = compile_program(&tokens);
        let mut vm = Vm::<()>::with_program((), Arc::clone(&program), VmMode::PostScript);
        for (index, register) in HostRegister::ALL.into_iter().enumerate() {
            assert_eq!(HostRegister::from_name(register.name()), Some(register));
            vm.write_host(register, index as f32 + 0.5);
        }
        vm.set_device_flags(0b101);
        for (index, opcode) in HostCommandOpcode::ALL.into_iter().enumerate() {
            assert_eq!(HostCommandOpcode::from_u16(opcode as u16), Some(opcode));
            let args = [
                index as f32,
                opcode.name().len() as f32,
                3.0,
                4.0,
                5.0,
                6.0,
                7.0,
                8.0,
            ];
            vm.emit_host_command(opcode, &args).unwrap();
        }
        let command_count = HostCommandOpcode::ALL.len();
        assert_eq!(
            vm.read_control(ControlRegister::HostCommandCount),
            command_count as u64
        );
        assert_eq!(vm.read_control(ControlRegister::DeviceFlags), 5);
        assert!(vm
            .write_control(ControlRegister::HostCommandCount, 0)
            .is_err());
        vm.write_control(ControlRegister::DeviceFlags, 7).unwrap();
        assert_eq!(vm.device_flags(), 7);

        let checkpoint = vm.checkpoint();
        let bytes = checkpoint.encode().expect("encode checkpoint");
        let decoded = VmCheckpoint::<()>::decode(&bytes).expect("decode checkpoint");
        let mut restored = Vm::<()>::default();
        restored.restore_checkpoint(decoded);
        for (index, register) in HostRegister::ALL.into_iter().enumerate() {
            assert_eq!(restored.read_host(register), index as f32 + 0.5);
        }
        assert_eq!(restored.device_flags(), 7);
        assert_eq!(restored.host_command_count(), command_count);
        for (index, opcode) in HostCommandOpcode::ALL.into_iter().enumerate() {
            let command = &restored.host_commands()[index];
            assert_eq!(command.opcode, opcode as u16);
            assert_eq!(command.args[0], index as f32);
            assert_eq!(command.args[7], 8.0);
        }

        let snapshot = vm.page_snapshot().expect("snapshot");
        let mut jumped = Vm::<()>::with_program((), Arc::clone(&program), VmMode::PostScript);
        jumped
            .restore_page_snapshot(&snapshot, Arc::clone(&program))
            .expect("restore snapshot");
        for (index, register) in HostRegister::ALL.into_iter().enumerate() {
            assert_eq!(jumped.read_host(register), index as f32 + 0.5);
        }
        assert_eq!(jumped.device_flags(), 7);
        assert_eq!(jumped.host_command_count(), command_count);

        let minimal = PageContent::from_vm_minimal(&vm);
        assert_eq!(minimal.host_registers(), vm.host_registers());
        assert_eq!(minimal.device_flags(), 7);
        let minimal_bytes = minimal.encode().expect("encode minimal content");
        let decoded = PageContent::decode(&minimal_bytes).expect("decode minimal content");
        let mut content_vm = Vm::<()>::default();
        decoded
            .restore_vm(&mut content_vm)
            .expect("restore content");
        for (index, register) in HostRegister::ALL.into_iter().enumerate() {
            assert_eq!(content_vm.read_host(register), index as f32 + 0.5);
        }
        assert_eq!(content_vm.device_flags(), 7);
        assert_eq!(content_vm.host_command_count(), 0);

        let full = PageContent::from_vm(&vm).expect("full content");
        assert_eq!(full.host_registers(), vm.host_registers());
        assert_eq!(full.device_flags(), 7);
        let mut out = Vec::new();
        vm.drain_host_commands(&mut out);
        assert_eq!(out.len(), command_count);
        assert_eq!(vm.host_command_count(), 0);
    }

    #[test]
    fn fidelity_state_operators_write_registers_and_survive_gsave_grestore() {
        let tokens = parse_ps_program(
            "0.5 setfillalpha 0.25 setstrokealpha /Multiply setblendmode 2 settextrendermode \
             currentfillalpha currentstrokealpha currentblendmode currenttextrendermode",
        )
        .expect("parse");
        let mut vm = Vm::<()>::default();
        vm.push_program(&tokens);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        assert_eq!(
            vm.operands(),
            &[
                Value::Number(0.5),
                Value::Number(0.25),
                Value::Number(1.0),
                Value::Number(2.0),
            ]
        );
        assert_eq!(vm.read_context(ContextRegister::FillAlpha), 0.5);
        assert_eq!(vm.read_context(ContextRegister::StrokeAlpha), 0.25);
        assert_eq!(vm.read_host(HostRegister::BlendMode), 1.0);
        assert_eq!(vm.read_host(HostRegister::TextRenderMode), 2.0);

        let tokens = parse_ps_program(
            "0.3 setfillalpha 0.4 setstrokealpha /Screen setblendmode 5 settextrendermode \
             gsave 0.9 setfillalpha 1 setstrokealpha /Multiply setblendmode 0 settextrendermode \
             grestore",
        )
        .expect("parse");
        let mut vm = Vm::<()>::default();
        vm.push_program(&tokens);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        assert_eq!(vm.read_context(ContextRegister::FillAlpha), 0.3);
        assert_eq!(vm.read_context(ContextRegister::StrokeAlpha), 0.4);
        assert_eq!(
            vm.read_host(HostRegister::BlendMode),
            blend_mode_code(b"Screen")
        );
        assert_eq!(vm.read_host(HostRegister::TextRenderMode), 5.0);
    }

    #[test]
    fn fidelity_state_registers_roundtrip_through_checkpoints_and_pages() {
        let tokens = parse_ps_program(
            "0.5 setfillalpha 0.25 setstrokealpha /Multiply setblendmode 3 settextrendermode",
        )
        .expect("parse");
        let mut vm = Vm::<()>::default();
        vm.push_program(&tokens);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        let checkpoint = vm.checkpoint();
        let bytes = checkpoint.encode().expect("encode");
        let mut restored = Vm::<()>::default();
        restored.restore_checkpoint(VmCheckpoint::<()>::decode(&bytes).expect("decode"));
        assert_eq!(restored.read_context(ContextRegister::FillAlpha), 0.5);
        assert_eq!(restored.read_context(ContextRegister::StrokeAlpha), 0.25);
        assert_eq!(restored.read_host(HostRegister::BlendMode), 1.0);
        assert_eq!(restored.read_host(HostRegister::TextRenderMode), 3.0);

        let snapshot = vm.page_snapshot().expect("snapshot");
        let mut jumped = Vm::<()>::default();
        jumped
            .restore_page_snapshot(&snapshot, vm.program.clone())
            .expect("restore snapshot");
        assert_eq!(jumped.read_context(ContextRegister::FillAlpha), 0.5);
        assert_eq!(jumped.read_context(ContextRegister::StrokeAlpha), 0.25);
        assert_eq!(jumped.read_host(HostRegister::BlendMode), 1.0);
        assert_eq!(jumped.read_host(HostRegister::TextRenderMode), 3.0);
    }

    #[test]
    fn graphics_state_operators_write_registers_and_host_commands() {
        let tokens = parse_ps_program(
            "0.5 setgray 1 0 0 setrgbcolor 3 setlinewidth 2 setlinecap 1 setlinejoin 4 setflat true setstrokeadjust false setoverprint newpath 1 2 moveto 3 4 lineto 5 6 7 8 9 10 curveto closepath 0 0 10 20 rect fill stroke clip showpage",
        )
        .expect("parse");
        let mut vm = Vm::<()>::default();
        vm.push_program(&tokens);
        assert_eq!(vm.run().unwrap(), RunOutcome::PageBoundary);
        assert_eq!(vm.read_context(ContextRegister::LineWidth), 3.0);
        assert_eq!(vm.read_context(ContextRegister::FillRed), 1.0);
        assert_eq!(vm.read_context(ContextRegister::FillGreen), 0.0);
        assert_eq!(vm.read_context(ContextRegister::FillBlue), 0.0);
        assert_eq!(vm.read_host(HostRegister::LineCap), 2.0);
        assert_eq!(vm.read_host(HostRegister::LineJoin), 1.0);
        assert_eq!(vm.read_host(HostRegister::Flatness), 4.0);
        assert_eq!(vm.read_host(HostRegister::StrokeAdjust), 1.0);
        assert_eq!(vm.read_host(HostRegister::Overprint), 0.0);
        assert_eq!(vm.read_host(HostRegister::PathX), 0.0);
        assert_eq!(vm.read_host(HostRegister::PathY), 0.0);
        assert_eq!(vm.read_host(HostRegister::PathSubpathCount), 2.0);
        let commands = vm.host_commands();
        let names: Vec<&str> = commands
            .iter()
            .filter_map(HostCommand::opcode_name)
            .collect();
        assert_eq!(
            names,
            vec![
                "set_fill_color_space",
                "set_fill_color",
                "set_stroke_color_space",
                "set_stroke_color",
                "set_fill_color_space",
                "set_fill_color",
                "set_stroke_color_space",
                "set_stroke_color",
                "set_line_width",
                "set_line_cap",
                "set_line_join",
                "set_flat",
                "set_stroke_adjust",
                "set_overprint",
                "newpath",
                "moveto",
                "lineto",
                "curveto",
                "closepath",
                "rect",
                "fill",
                "stroke",
                "clip",
                "showpage",
            ]
        );
        assert_eq!(commands[15].args[..2], [1.0, 2.0]);
        assert_eq!(commands[17].args[..6], [5.0, 6.0, 7.0, 8.0, 9.0, 10.0]);
        assert_eq!(commands[19].args[..4], [0.0, 0.0, 10.0, 20.0]);
    }

    #[test]
    fn pdf_content_subset_lowers_to_vm_host_commands() {
        let content = b"10 20 m 30 40 l 50 60 70 80 90 100 c h 1 2 3 4 re f* n 5 w [1 2] 0 d 2 J 1 j 4 M 1 0 0 1 5 6 cm S";
        let program = compile_pdf_content(content, VmMode::PostScript).expect("lower");
        let mut vm = Vm::<()>::default();
        vm.push_compiled(program);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        let names: Vec<&str> = vm
            .host_commands()
            .iter()
            .filter_map(HostCommand::opcode_name)
            .collect();
        assert_eq!(
            names,
            vec![
                "moveto",
                "lineto",
                "curveto",
                "closepath",
                "rect",
                "eofill",
                "newpath",
                "set_line_width",
                "set_dash",
                "set_line_cap",
                "set_line_join",
                "set_miter_limit",
                "concat",
                "stroke",
            ]
        );
        assert_eq!(vm.read_context(ContextRegister::LineWidth), 5.0);
        assert_eq!(vm.read_host(HostRegister::LineCap), 2.0);
        assert_eq!(vm.read_host(HostRegister::LineJoin), 1.0);
        assert_eq!(vm.read_context(ContextRegister::MiterLimit), 4.0);
        assert_eq!(vm.read_host(HostRegister::DashCount), 2.0);
        assert_eq!(vm.read_host(HostRegister::Dash0), 1.0);
        assert_eq!(vm.read_host(HostRegister::Dash1), 2.0);

        let minimal =
            PageContent::from_pdf_content(content, ContextRegisters::default(), VmMode::PostScript)
                .expect("page content");
        let bytes = minimal.encode().expect("encode");
        let decoded = PageContent::decode(&bytes).expect("decode");
        assert!(decoded.program_digest() == minimal.program_digest());

        assert!(compile_pdf_content(b"BT /F1 12 Tf ET", VmMode::PostScript).is_err());
    }

    #[test]
    fn pdf_color_and_curve_variants_lower_to_vm_state() {
        let content = b"0.5 g 1 0 0 rg 0.1 0.2 0.3 0.4 k 0.2 G 0 1 0 RG 1 0 0 0 K 10 20 m 30 40 50 60 v 70 80 90 100 y f";
        let program = compile_pdf_content(content, VmMode::PostScript).expect("lower");
        let mut vm = Vm::<()>::default();
        vm.push_compiled(program);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        assert_eq!(vm.read_host(HostRegister::FillCyan), 0.1);
        assert_eq!(vm.read_host(HostRegister::FillMagenta), 0.2);
        assert_eq!(vm.read_host(HostRegister::FillYellow), 0.3);
        assert_eq!(vm.read_host(HostRegister::FillBlack), 0.4);
        assert_eq!(vm.read_host(HostRegister::StrokeCyan), 1.0);
        assert_eq!(vm.read_host(HostRegister::StrokeBlack), 0.0);
        assert_eq!(vm.read_host(HostRegister::FillColorSpace), COLOR_SPACE_CMYK);
        assert_eq!(
            vm.read_host(HostRegister::StrokeColorSpace),
            COLOR_SPACE_CMYK
        );
        assert_eq!(vm.read_context(ContextRegister::StrokeGreen), 1.0);
        let commands = vm.host_commands();
        let names: Vec<&str> = commands
            .iter()
            .filter_map(HostCommand::opcode_name)
            .collect();
        assert_eq!(
            names,
            vec![
                "set_fill_color_space",
                "set_fill_color",
                "set_fill_color_space",
                "set_fill_color",
                "set_fill_color_space",
                "set_fill_color",
                "set_stroke_color_space",
                "set_stroke_color",
                "set_stroke_color_space",
                "set_stroke_color",
                "set_stroke_color_space",
                "set_stroke_color",
                "moveto",
                "curveto",
                "curveto",
                "fill",
            ]
        );
        assert_eq!(commands[13].args[..6], [10.0, 20.0, 30.0, 40.0, 50.0, 60.0]);
        assert_eq!(
            commands[14].args[..6],
            [70.0, 80.0, 90.0, 100.0, 90.0, 100.0]
        );
    }

    #[test]
    fn pdf_even_odd_clip_maps_to_eoclip() {
        let program = compile_pdf_content(b"0 0 10 10 re W* n", VmMode::PostScript).expect("lower");
        let mut vm = Vm::<()>::default();
        vm.push_compiled(program);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        let names: Vec<&str> = vm
            .host_commands()
            .iter()
            .filter_map(HostCommand::opcode_name)
            .collect();
        assert_eq!(names, vec!["rect", "eoclip", "newpath"]);
    }

    #[test]
    fn concat_updates_the_matrix_and_emits_a_host_command() {
        let tokens =
            parse_ps_program("2 0 0 2 1 2 concat 1 0 0 1 3 4 concat currentmatrix").expect("parse");
        let mut vm = Vm::<()>::default();
        vm.write_context(ContextRegister::MatrixA, 1.0);
        vm.write_context(ContextRegister::MatrixD, 1.0);
        vm.push_program(&tokens);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        assert_eq!(
            vm.operands(),
            &[
                Value::Number(2.0),
                Value::Number(0.0),
                Value::Number(0.0),
                Value::Number(2.0),
                Value::Number(7.0),
                Value::Number(10.0),
            ]
        );
        let commands = vm.host_commands();
        assert_eq!(commands.len(), 2);
        assert!(commands
            .iter()
            .all(|command| command.opcode_name() == Some("concat")));
        assert_eq!(commands[0].args[..6], [2.0, 0.0, 0.0, 2.0, 1.0, 2.0]);
        assert_eq!(commands[1].args[..6], [1.0, 0.0, 0.0, 1.0, 3.0, 4.0]);
    }

    #[test]
    fn dash_and_text_state_operators_write_numeric_banks() {
        let tokens = parse_ps_program(
            "[1 2 3] 4 setdash 0.1 0.2 0.3 0.4 setcmykcolor 5 setcharspacing 6 setwordspacing 90 sethorizontalscale 1 2 3 4 5 6 settextmatrix",
        )
        .expect("parse");
        let mut vm = Vm::<()>::default();
        vm.push_program(&tokens);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        assert_eq!(vm.read_context(ContextRegister::DashPhase), 4.0);
        assert_eq!(vm.read_host(HostRegister::DashCount), 3.0);
        assert_eq!(vm.read_host(HostRegister::Dash0), 1.0);
        assert_eq!(vm.read_host(HostRegister::Dash2), 3.0);
        assert_eq!(vm.read_host(HostRegister::FillCyan), 0.1);
        assert_eq!(vm.read_host(HostRegister::FillMagenta), 0.2);
        assert_eq!(vm.read_host(HostRegister::FillYellow), 0.3);
        assert_eq!(vm.read_host(HostRegister::FillBlack), 0.4);
        assert_eq!(vm.read_host(HostRegister::TextCharSpacing), 5.0);
        assert_eq!(vm.read_host(HostRegister::TextWordSpacing), 6.0);
        assert_eq!(vm.read_host(HostRegister::TextHorizontalScale), 90.0);
        assert_eq!(vm.read_host(HostRegister::TextMatrixA), 1.0);
        assert_eq!(vm.read_host(HostRegister::TextMatrixF), 6.0);
    }

    #[test]
    fn gsave_grestore_restores_graphics_state_operators() {
        let tokens = parse_ps_program(
            "0 setgray 2 setlinewidth gsave 1 0 0 setrgbcolor 9 setlinewidth grestore showpage",
        )
        .expect("parse");
        let mut vm = Vm::<()>::default();
        vm.push_program(&tokens);
        assert_eq!(vm.run().unwrap(), RunOutcome::PageBoundary);
        assert_eq!(vm.read_context(ContextRegister::FillRed), 0.0);
        assert_eq!(vm.read_context(ContextRegister::FillGreen), 0.0);
        assert_eq!(vm.read_context(ContextRegister::FillBlue), 0.0);
        assert_eq!(vm.read_context(ContextRegister::LineWidth), 2.0);
    }

    #[test]
    fn minimal_page_content_is_program_plus_context() {
        let tokens = parse_ps_program("/x 1 def x showpage x 10 add").expect("parse");
        let program = compile_program(&tokens);
        let mut vm = Vm::<u32>::with_program(7, Arc::clone(&program), VmMode::PostScript);
        vm.write_context(ContextRegister::PageIndex, 0.0);
        vm.write_context(ContextRegister::PageWidth, 612.0);
        vm.write_context(ContextRegister::FillAlpha, 0.5);
        assert_eq!(vm.run().unwrap(), RunOutcome::PageBoundary);

        let full = PageContent::from_vm(&vm).expect("full content");
        let minimal = PageContent::from_vm_minimal(&vm);
        assert!(minimal.is_minimal());
        assert!(minimal.vm_snapshot().is_none());
        assert_eq!(minimal.target(), PageTarget::Vm);
        assert_eq!(minimal.mode(), VmMode::PostScript);
        assert_eq!(minimal.program_digest(), program.digest());
        assert_eq!(minimal.context(), vm.context_registers());
        assert!(minimal.estimated_bytes() < full.estimated_bytes());

        let bytes = minimal.encode().expect("encode minimal");
        let mut old_version = bytes.clone();
        old_version[4] = 2;
        assert!(PageContent::decode(&old_version).is_err());
        let decoded = PageContent::decode(&bytes).expect("decode minimal");
        assert!(decoded.is_minimal());
        assert_eq!(decoded.context(), vm.context_registers());
        let mut fresh = Vm::<u32>::with_host(99);
        decoded.restore_vm(&mut fresh).expect("restore minimal");
        assert_eq!(*fresh.host(), 99);
        assert_eq!(fresh.read_context(ContextRegister::PageWidth), 612.0);
        assert_eq!(fresh.run().unwrap(), RunOutcome::PageBoundary);
        assert_eq!(fresh.run().unwrap(), RunOutcome::Completed);
        assert_eq!(fresh.operands(), &[Value::Number(1.0), Value::Number(11.0)]);
    }

    #[test]
    fn context_and_host_watchpoints_stop_after_a_change() {
        let tokens = parse_ps_program("3 setlinewidth 5").expect("parse");
        let mut vm = Vm::<()>::default();
        vm.push_program(&tokens);
        vm.set_context_watchpoint(ContextRegister::LineWidth);
        assert_eq!(vm.run().unwrap(), RunOutcome::Breakpoint);
        assert_eq!(vm.read_context(ContextRegister::LineWidth), 3.0);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        vm.clear_watchpoints();
        assert_eq!(vm.context_watchpoints(), 0);

        let tokens = parse_ps_program("1 2 moveto 3").expect("parse");
        let mut vm = Vm::<()>::default();
        vm.push_program(&tokens);
        vm.set_host_watchpoint(HostRegister::PathX);
        assert_eq!(vm.step().unwrap(), StepOutcome::Executed);
        assert_eq!(vm.step().unwrap(), StepOutcome::Executed);
        assert_eq!(vm.step().unwrap(), StepOutcome::Breakpoint);
        assert_eq!(vm.read_host(HostRegister::PathX), 1.0);
        assert_eq!(vm.step().unwrap(), StepOutcome::Executed);
        assert_eq!(vm.step().unwrap(), StepOutcome::Completed);
    }

    #[test]
    fn page_source_compiles_to_minimal_page_content() {
        let mut context = ContextRegisters::default();
        context.write(ContextRegister::PageIndex, 4.0);
        context.write(ContextRegister::PageWidth, 612.0);
        let content = PageContent::from_page_source(
            "/x 1 def x 2 add showpage",
            context.clone(),
            VmMode::PostScript,
        )
        .expect("compile page source");
        assert!(content.is_minimal());
        assert_eq!(content.context(), &context);
        let bytes = content.encode().expect("encode");
        let decoded = PageContent::decode(&bytes).expect("decode");
        let mut vm = Vm::<()>::default();
        decoded.restore_vm(&mut vm).expect("restore");
        assert_eq!(vm.run().unwrap(), RunOutcome::PageBoundary);
        assert_eq!(vm.operands(), &[Value::Number(3.0)]);

        let spanned = PageContent::from_page_source_spanned(
            "/x 1 def x 2 add",
            ContextRegisters::default(),
            VmMode::PostScript,
        )
        .expect("spanned page source");
        assert!(spanned
            .program()
            .instructions(spanned.program().entry())
            .enumerate()
            .any(|(pc, _)| spanned
                .program()
                .span(spanned.program().entry(), pc as u32)
                .is_some()));
    }

    #[test]
    fn page_content_roundtrip_vm_target() {
        let tokens = parse_ps_program("/x 1 def x showpage /x 2 def x 10 add").expect("parse");
        let program = compile_program(&tokens);
        let mut vm = Vm::<u32>::with_program(7, Arc::clone(&program), VmMode::PostScript);
        vm.write_context(ContextRegister::PageIndex, 0.0);
        vm.write_context(ContextRegister::PageWidth, 612.0);
        vm.write_context(ContextRegister::FillAlpha, 0.5);
        assert_eq!(vm.run().unwrap(), RunOutcome::PageBoundary);
        let content = PageContent::from_vm(&vm).expect("page content");
        assert_eq!(content.target(), PageTarget::Vm);
        assert_eq!(content.program_digest(), program.digest());
        assert_eq!(content.context(), vm.context_registers());
        assert_eq!(content.vm_snapshot().unwrap().page_count().unwrap(), 1);
        let bytes = content.encode().expect("encode page content");
        let decoded = PageContent::decode(&bytes).expect("decode page content");
        assert_eq!(decoded.target(), PageTarget::Vm);
        assert_eq!(decoded.program_digest(), program.digest());
        assert_eq!(decoded.context(), vm.context_registers());

        let mut jumped = Vm::<u32>::with_host(99);
        decoded.restore_vm(&mut jumped).expect("restore vm content");
        assert_eq!(jumped.page_count(), 1);
        assert_eq!(*jumped.host(), 7);
        assert_eq!(jumped.read_context(ContextRegister::PageWidth), 612.0);
        assert_eq!(jumped.run().unwrap(), RunOutcome::Completed);
        assert_eq!(
            jumped.operands(),
            &[Value::Number(1.0), Value::Number(12.0)]
        );

        let mut bad = bytes.clone();
        bad.push(0);
        assert!(PageContent::decode(&bad).is_err());
        let mut bad_magic = bytes.clone();
        bad_magic[0] = b'X';
        assert!(PageContent::decode(&bad_magic).is_err());
    }

    #[cfg(feature = "ps-jit")]
    #[test]
    fn jit_compiles_fidelity_state_operators() {
        for source in [
            "0.5 setfillalpha",
            "0.5 setstrokealpha",
            "/Multiply setblendmode",
            "2 settextrendermode",
            "currentfillalpha",
        ] {
            let program = compile_program(&parse_ps_program(source).expect("parse"));
            crate::ps_jit::compile_ir(&program, 1, 1)
                .unwrap_or_else(|error| panic!("JIT should compile {source}: {error:?}"));
        }
    }

    #[cfg(feature = "ps-jit")]
    #[test]
    fn jit_compiles_runtime_non_power_of_two_mod_and_arithmetic() {
        for (mode, source) in [
            (VmMode::PostScript, "1 mod 7 add 2 mul 3 sub 2 div"),
            (VmMode::PostScript, "-5 3 mod pop 13 7 mod 2 add"),
            (VmMode::Type4, "1 mod 2 mul 3 add"),
        ] {
            crate::ps_jit::compile_with_mode_and_fonts(
                source,
                1,
                1,
                crate::ps_jit::MemoryMode::Owned,
                mode,
                &[],
            )
            .unwrap_or_else(|error| panic!("JIT must compile {mode:?} {source}: {error:?}"));
        }
    }

    #[cfg(feature = "ps-jit")]
    #[test]
    fn jit_stack_shape_scan_accepts_deep_operand_stacks() {
        let mut source = String::new();
        for _ in 0..600 {
            source.push_str("0 ");
        }
        for _ in 0..600 {
            source.push_str("pop ");
        }
        source.push_str("<< >> image");
        let program = compile_program(&parse_ps_program(&source).expect("parse"));
        let options = crate::ps_jit::CompileOptions {
            host_image_decode: true,
            ..crate::ps_jit::CompileOptions::postscript(crate::ps_jit::MemoryMode::Owned)
        };
        crate::ps_jit::compile_ir_with_compile_options(&program, 1, 1, options)
            .expect("JIT must accept a 600-deep operand stack");
    }

    #[test]
    fn type4_batch_reuses_digest_and_produces_values() {
        let program = compile_program(&parse_ps_program("dup mul 1 add").expect("parse"));
        let mut vm = Vm::new_type4();
        let mut out = Vec::new();
        for value in [2.0f32, -3.0, 0.5] {
            vm.type4_sample_into(&program, &[value], 1, &mut out);
        }
        assert_eq!(out, vec![5.0, 10.0, 1.25]);
        assert_eq!(vm.program_digest, Some(program_digest(&program)));
    }

    #[test]
    fn host_protocol_reports_colour_and_line_state_in_order() {
        let source = "1 0 0 setfillrgbcolor 0.25 setlinewidth newpath 0 0 moveto 10 0 lineto fill \
            0 1 0 setstrokergbcolor 3 setlinecap 2 setlinejoin [4 2] 1 setdash newpath 0 0 moveto 5 5 lineto stroke";
        let tokens = parse_ps_program(source).expect("parse");
        let mut vm = Vm::<()>::default();
        vm.push_program(&tokens);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        let names: Vec<&str> = vm
            .host_commands()
            .iter()
            .filter_map(HostCommand::opcode_name)
            .collect();
        assert_eq!(
            names,
            vec![
                "set_fill_color_space",
                "set_fill_color",
                "set_line_width",
                "newpath",
                "moveto",
                "lineto",
                "fill",
                "set_stroke_color_space",
                "set_stroke_color",
                "set_line_cap",
                "set_line_join",
                "set_dash",
                "newpath",
                "moveto",
                "lineto",
                "stroke",
            ]
        );
        let commands = vm.host_commands();
        assert_eq!(commands[0].args[0], COLOR_SPACE_RGB);
        assert_eq!(commands[1].args[..4], [COLOR_SPACE_RGB, 1.0, 0.0, 0.0]);
        assert_eq!(commands[2].args[0], 0.25);
        assert_eq!(commands[7].args[0], COLOR_SPACE_RGB);
        assert_eq!(commands[8].args[..4], [COLOR_SPACE_RGB, 0.0, 1.0, 0.0]);
        assert_eq!(commands[9].args[0], 3.0);
        assert_eq!(commands[10].args[0], 2.0);
        assert_eq!(commands[11].args[..4], [1.0, 2.0, 4.0, 2.0]);
    }

    #[test]
    fn host_protocol_brackets_state_changes_with_save_and_restore() {
        let tokens = parse_ps_program(
            "0.5 setgray gsave 1 0 0 setfillrgbcolor 5 setlinewidth grestore showpage",
        )
        .expect("parse");
        let mut vm = Vm::<()>::default();
        vm.push_program(&tokens);
        assert_eq!(vm.run().unwrap(), RunOutcome::PageBoundary);
        let names: Vec<&str> = vm
            .host_commands()
            .iter()
            .filter_map(HostCommand::opcode_name)
            .collect();
        assert_eq!(
            names,
            vec![
                "set_fill_color_space",
                "set_fill_color",
                "set_stroke_color_space",
                "set_stroke_color",
                "save_state",
                "set_fill_color_space",
                "set_fill_color",
                "set_line_width",
                "restore_state",
                "showpage",
            ]
        );
        assert_eq!(vm.read_context(ContextRegister::FillRed), 0.5);
        assert_eq!(vm.read_context(ContextRegister::FillGreen), 0.5);
        assert_eq!(vm.read_context(ContextRegister::LineWidth), 0.0);
    }

    #[test]
    fn type4_mode_keeps_host_command_stream_free_of_state_commands() {
        let tokens = parse_ps_program(
            "1 0 0 setfillrgbcolor 2 setlinewidth gsave grestore 0 0 moveto 1 1 lineto stroke",
        )
        .expect("parse");
        let mut vm = Vm::<()>::new_type4();
        vm.push_program(&tokens);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        let names: Vec<&str> = vm
            .host_commands()
            .iter()
            .filter_map(HostCommand::opcode_name)
            .collect();
        assert_eq!(names, vec!["moveto", "lineto", "stroke"]);
    }
    #[test]
    fn font_metrics_descriptor_and_cmap_metadata_roundtrip_through_codecs() {
        let mut metrics = FontMetrics::new_with_encoding(vec![0.5; 4], 0.25, 2, false)
            .with_text_map(vec![(1, "A".to_string())])
            .with_base_name("AGaramond")
            .with_glyph_names(vec![(0, ".notdef".to_string()), (65, "B".to_string())])
            .with_cid_mapping(
                Some(vec![(0x3042, 5)]),
                Some(vec![(0x8001, 10)]),
                Some(vec![0, 2, 3]),
            );
        metrics.has_descriptor = true;
        metrics.flags = 34;
        metrics.font_weight = Some(600.0);
        metrics.italic_angle = Some(-12.0);
        metrics.has_widths = true;
        metrics.identity_encoding = true;
        metrics.unicode_utf16 = true;
        metrics.standard_font_cid = true;
        metrics.cid_ordering = Some("Japan1".to_string());

        let program = compile_program(&parse_ps_program("/x 1 def").expect("parse"));
        let mut vm = Vm::<()>::with_program((), Arc::clone(&program), VmMode::PostScript);
        vm.define_font(9, metrics.clone());
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);

        let checkpoint_bytes = vm.checkpoint().encode().expect("encode PSVC");
        let checkpoint = VmCheckpoint::<()>::decode(&checkpoint_bytes).expect("decode checkpoint");
        let mut restored = Vm::<()>::default();
        restored.restore_checkpoint(checkpoint);
        assert_eq!(restored.font_metrics(9), Some(&metrics));

        let snapshot = vm.page_snapshot().expect("PSPS");
        let mut jumped = Vm::<()>::with_program((), Arc::clone(&program), VmMode::PostScript);
        jumped
            .restore_page_snapshot(&snapshot, Arc::clone(&program))
            .expect("restore PSPS");
        assert_eq!(jumped.font_metrics(9), Some(&metrics));

        let content = PageContent::from_vm_minimal(&vm);
        let encoded = content.encode().expect("encode PSPC");
        let decoded = PageContent::decode(&encoded).expect("decode PSPC");
        assert_eq!(decoded.fonts(), &[(9, metrics.clone())]);
        let mut content_vm = Vm::<()>::default();
        decoded.restore_vm(&mut content_vm).expect("restore page");
        assert_eq!(content_vm.font_metrics(9), Some(&metrics));
    }
}
