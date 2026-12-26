//! Shared binary-encodable PostScript IR for the VM and the wasm JIT.
//!
//! An IR program has no pointers: instructions are fixed-size numeric words,
//! names/strings live in index tables, and procedures are `(start, len)`
//! ranges into one flat code vector.  `PsProgram::encode`/`decode` round-trip
//! the same representation as a compact little-endian byte stream.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, OnceLock};

use sha2::{Digest, Sha256};

use crate::interp::PsToken;

/// Shared opcode table.  The numeric discriminants are part of the binary IR
/// format (never reorder; append new opcodes at the end).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OpCode {
    Cvr = 0,
    Add,
    Sub,
    Mul,
    Div,
    Idiv,
    Mod,
    Exp,
    Neg,
    Abs,
    Sqrt,
    Sin,
    Cos,
    Ln,
    Log,
    Floor,
    Ceiling,
    Round,
    Truncate,
    Atan,
    Dup,
    Exch,
    Pop,
    Copy,
    Index,
    Roll,
    True,
    False,
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
    And,
    Or,
    Bitshift,
    Not,
    If,
    Ifelse,
    Exec,
    Repeat,
    Dict,
    Begin,
    End,
    Def,
    Load,
    Where,
    Known,
    Get,
    Put,
    Currentdict,
    Countdictstack,
    Cleardictstack,
    Save,
    Restore,
    Showpage,
    // Extended PostScript core (VM full-feature path).
    Cvi,
    Count,
    Clear,
    Mark,
    Counttomark,
    Cleartomark,
    Loop,
    Exit,
    Stopped,
    Bind,
    Forall,
    For,
    Store,
    Undef,
    Maxlength,
    Length,
    LeftArray,
    RightArray,
    LeftDict,
    RightDict,
    Array,
    Gsave,
    Grestore,
    // Graphics/device state and path construction (numeric host protocol).
    SetLineWidth,
    SetMiterLimit,
    SetLineCap,
    SetLineJoin,
    SetFlat,
    SetStrokeAdjust,
    SetOverprint,
    SetGray,
    SetRgbColor,
    NewPath,
    MoveTo,
    LineTo,
    CurveTo,
    ClosePath,
    Rect,
    Fill,
    Eofill,
    Stroke,
    Clip,
    SetDash,
    SetCmykColor,
    SetCharSpacing,
    SetWordSpacing,
    SetHorizontalScale,
    SetTextMatrix,
    CurrentLineWidth,
    CurrentMiterLimit,
    CurrentLineCap,
    CurrentLineJoin,
    CurrentFlat,
    CurrentStrokeAdjust,
    CurrentOverprint,
    CurrentRgbColor,
    CurrentCmykColor,
    CurrentPoint,
    Concat,
    CurrentMatrix,
    SetFillGray,
    SetStrokeGray,
    SetFillRgbColor,
    SetStrokeRgbColor,
    SetFillCmykColor,
    SetStrokeCmykColor,
    Eoclip,
    SetFontId,
    SetFontSize,
    SetFont,
    Show,
    // Graphics/text fidelity state (numeric register slots).
    SetFillAlpha,
    SetStrokeAlpha,
    SetBlendMode,
    SetTextRenderMode,
    CurrentFillAlpha,
    CurrentStrokeAlpha,
    CurrentBlendMode,
    CurrentTextRenderMode,
    // PDF lowering graphics group/pattern/shading operators.
    FillStroke,
    EofillStroke,
    BeginGroup,
    EndGroup,
    SetSoftMask,
    ClearSoftMask,
    SetFillPattern,
    SetStrokePattern,
    SetFillShading,
    SetStrokeShading,
    ShowShading,
    /// Ends a PDF text object; emits the numeric host `EndText` event.
    EndText,
    // Colour-space/group profile and rendering-intent state (numeric register slots).
    SetFillProfile,
    SetStrokeProfile,
    SetRenderIntent,
    SetBlackPoint,
    BeginGroupMeta,
}

impl OpCode {
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "cvr" => Self::Cvr,
            "add" => Self::Add,
            "sub" => Self::Sub,
            "mul" => Self::Mul,
            "div" => Self::Div,
            "idiv" => Self::Idiv,
            "mod" => Self::Mod,
            "exp" => Self::Exp,
            "neg" => Self::Neg,
            "abs" => Self::Abs,
            "sqrt" => Self::Sqrt,
            "sin" => Self::Sin,
            "cos" => Self::Cos,
            "ln" => Self::Ln,
            "log" => Self::Log,
            "floor" => Self::Floor,
            "ceiling" => Self::Ceiling,
            "round" => Self::Round,
            "truncate" => Self::Truncate,
            "atan" => Self::Atan,
            "dup" => Self::Dup,
            "exch" => Self::Exch,
            "pop" => Self::Pop,
            "copy" => Self::Copy,
            "index" => Self::Index,
            "roll" => Self::Roll,
            "true" => Self::True,
            "false" => Self::False,
            "eq" => Self::Eq,
            "ne" => Self::Ne,
            "gt" => Self::Gt,
            "ge" => Self::Ge,
            "lt" => Self::Lt,
            "le" => Self::Le,
            "and" => Self::And,
            "or" => Self::Or,
            "bitshift" => Self::Bitshift,
            "not" => Self::Not,
            "if" => Self::If,
            "ifelse" => Self::Ifelse,
            "exec" => Self::Exec,
            "repeat" => Self::Repeat,
            "dict" => Self::Dict,
            "begin" => Self::Begin,
            "end" => Self::End,
            "def" => Self::Def,
            "load" => Self::Load,
            "where" => Self::Where,
            "known" => Self::Known,
            "get" => Self::Get,
            "put" => Self::Put,
            "currentdict" => Self::Currentdict,
            "countdictstack" => Self::Countdictstack,
            "cleardictstack" => Self::Cleardictstack,
            "save" => Self::Save,
            "restore" => Self::Restore,
            "showpage" => Self::Showpage,
            "cvi" => Self::Cvi,
            "count" => Self::Count,
            "clear" => Self::Clear,
            "mark" => Self::Mark,
            "counttomark" => Self::Counttomark,
            "cleartomark" => Self::Cleartomark,
            "loop" => Self::Loop,
            "exit" => Self::Exit,
            "stopped" => Self::Stopped,
            "bind" => Self::Bind,
            "forall" => Self::Forall,
            "for" => Self::For,
            "store" => Self::Store,
            "undef" => Self::Undef,
            "maxlength" => Self::Maxlength,
            "length" => Self::Length,
            "[" => Self::LeftArray,
            "]" => Self::RightArray,
            "<<" => Self::LeftDict,
            ">>" => Self::RightDict,
            "array" => Self::Array,
            "gsave" => Self::Gsave,
            "grestore" => Self::Grestore,
            "setlinewidth" => Self::SetLineWidth,
            "setmiterlimit" => Self::SetMiterLimit,
            "setlinecap" => Self::SetLineCap,
            "setlinejoin" => Self::SetLineJoin,
            "setflat" => Self::SetFlat,
            "setstrokeadjust" => Self::SetStrokeAdjust,
            "setoverprint" => Self::SetOverprint,
            "setgray" => Self::SetGray,
            "setrgbcolor" => Self::SetRgbColor,
            "newpath" => Self::NewPath,
            "moveto" => Self::MoveTo,
            "lineto" => Self::LineTo,
            "curveto" => Self::CurveTo,
            "closepath" => Self::ClosePath,
            "rect" => Self::Rect,
            "fill" => Self::Fill,
            "eofill" => Self::Eofill,
            "stroke" => Self::Stroke,
            "clip" => Self::Clip,
            "setdash" => Self::SetDash,
            "setcmykcolor" => Self::SetCmykColor,
            "setcharspacing" => Self::SetCharSpacing,
            "setwordspacing" => Self::SetWordSpacing,
            "sethorizontalscale" => Self::SetHorizontalScale,
            "settextmatrix" => Self::SetTextMatrix,
            "currentlinewidth" => Self::CurrentLineWidth,
            "currentmiterlimit" => Self::CurrentMiterLimit,
            "currentlinecap" => Self::CurrentLineCap,
            "currentlinejoin" => Self::CurrentLineJoin,
            "currentflat" => Self::CurrentFlat,
            "currentstrokeadjust" => Self::CurrentStrokeAdjust,
            "currentoverprint" => Self::CurrentOverprint,
            "currentrgbcolor" => Self::CurrentRgbColor,
            "currentcmykcolor" => Self::CurrentCmykColor,
            "currentpoint" => Self::CurrentPoint,
            "concat" => Self::Concat,
            "currentmatrix" => Self::CurrentMatrix,
            "setfillgray" => Self::SetFillGray,
            "setstrokegray" => Self::SetStrokeGray,
            "setfillrgbcolor" => Self::SetFillRgbColor,
            "setstrokergbcolor" => Self::SetStrokeRgbColor,
            "setfillcmykcolor" => Self::SetFillCmykColor,
            "setstrokecmykcolor" => Self::SetStrokeCmykColor,
            "eoclip" => Self::Eoclip,
            "setfontid" => Self::SetFontId,
            "setfontsize" => Self::SetFontSize,
            "setfont" => Self::SetFont,
            "show" => Self::Show,
            "setfillalpha" => Self::SetFillAlpha,
            "setstrokealpha" => Self::SetStrokeAlpha,
            "setblendmode" => Self::SetBlendMode,
            "settextrendermode" => Self::SetTextRenderMode,
            "currentfillalpha" => Self::CurrentFillAlpha,
            "currentstrokealpha" => Self::CurrentStrokeAlpha,
            "currentblendmode" => Self::CurrentBlendMode,
            "currenttextrendermode" => Self::CurrentTextRenderMode,
            "fillstroke" => Self::FillStroke,
            "eofillstroke" => Self::EofillStroke,
            "begingroup" => Self::BeginGroup,
            "endgroup" => Self::EndGroup,
            "setsoftmask" => Self::SetSoftMask,
            "clearsoftmask" => Self::ClearSoftMask,
            "setfillpattern" => Self::SetFillPattern,
            "setstrokepattern" => Self::SetStrokePattern,
            "setfillshading" => Self::SetFillShading,
            "setstrokeshading" => Self::SetStrokeShading,
            "showshading" => Self::ShowShading,
            "endtext" => Self::EndText,
            "setfillprofile" => Self::SetFillProfile,
            "setstrokeprofile" => Self::SetStrokeProfile,
            "setrenderintent" => Self::SetRenderIntent,
            "setblackpoint" => Self::SetBlackPoint,
            "begingroupmeta" => Self::BeginGroupMeta,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Cvr => "cvr",
            Self::Add => "add",
            Self::Sub => "sub",
            Self::Mul => "mul",
            Self::Div => "div",
            Self::Idiv => "idiv",
            Self::Mod => "mod",
            Self::Exp => "exp",
            Self::Neg => "neg",
            Self::Abs => "abs",
            Self::Sqrt => "sqrt",
            Self::Sin => "sin",
            Self::Cos => "cos",
            Self::Ln => "ln",
            Self::Log => "log",
            Self::Floor => "floor",
            Self::Ceiling => "ceiling",
            Self::Round => "round",
            Self::Truncate => "truncate",
            Self::Atan => "atan",
            Self::Dup => "dup",
            Self::Exch => "exch",
            Self::Pop => "pop",
            Self::Copy => "copy",
            Self::Index => "index",
            Self::Roll => "roll",
            Self::True => "true",
            Self::False => "false",
            Self::Eq => "eq",
            Self::Ne => "ne",
            Self::Gt => "gt",
            Self::Ge => "ge",
            Self::Lt => "lt",
            Self::Le => "le",
            Self::And => "and",
            Self::Or => "or",
            Self::Bitshift => "bitshift",
            Self::Not => "not",
            Self::If => "if",
            Self::Ifelse => "ifelse",
            Self::Exec => "exec",
            Self::Repeat => "repeat",
            Self::Dict => "dict",
            Self::Begin => "begin",
            Self::End => "end",
            Self::Def => "def",
            Self::Load => "load",
            Self::Where => "where",
            Self::Known => "known",
            Self::Get => "get",
            Self::Put => "put",
            Self::Currentdict => "currentdict",
            Self::Countdictstack => "countdictstack",
            Self::Cleardictstack => "cleardictstack",
            Self::Save => "save",
            Self::Restore => "restore",
            Self::Showpage => "showpage",
            Self::Cvi => "cvi",
            Self::Count => "count",
            Self::Clear => "clear",
            Self::Mark => "mark",
            Self::Counttomark => "counttomark",
            Self::Cleartomark => "cleartomark",
            Self::Loop => "loop",
            Self::Exit => "exit",
            Self::Stopped => "stopped",
            Self::Bind => "bind",
            Self::Forall => "forall",
            Self::For => "for",
            Self::Store => "store",
            Self::Undef => "undef",
            Self::Maxlength => "maxlength",
            Self::Length => "length",
            Self::LeftArray => "[",
            Self::RightArray => "]",
            Self::LeftDict => "<<",
            Self::RightDict => ">>",
            Self::Array => "array",
            Self::Gsave => "gsave",
            Self::Grestore => "grestore",
            Self::SetLineWidth => "setlinewidth",
            Self::SetMiterLimit => "setmiterlimit",
            Self::SetLineCap => "setlinecap",
            Self::SetLineJoin => "setlinejoin",
            Self::SetFlat => "setflat",
            Self::SetStrokeAdjust => "setstrokeadjust",
            Self::SetOverprint => "setoverprint",
            Self::SetGray => "setgray",
            Self::SetRgbColor => "setrgbcolor",
            Self::NewPath => "newpath",
            Self::MoveTo => "moveto",
            Self::LineTo => "lineto",
            Self::CurveTo => "curveto",
            Self::ClosePath => "closepath",
            Self::Rect => "rect",
            Self::Fill => "fill",
            Self::Eofill => "eofill",
            Self::Stroke => "stroke",
            Self::Clip => "clip",
            Self::SetDash => "setdash",
            Self::SetCmykColor => "setcmykcolor",
            Self::SetCharSpacing => "setcharspacing",
            Self::SetWordSpacing => "setwordspacing",
            Self::SetHorizontalScale => "sethorizontalscale",
            Self::SetTextMatrix => "settextmatrix",
            Self::CurrentLineWidth => "currentlinewidth",
            Self::CurrentMiterLimit => "currentmiterlimit",
            Self::CurrentLineCap => "currentlinecap",
            Self::CurrentLineJoin => "currentlinejoin",
            Self::CurrentFlat => "currentflat",
            Self::CurrentStrokeAdjust => "currentstrokeadjust",
            Self::CurrentOverprint => "currentoverprint",
            Self::CurrentRgbColor => "currentrgbcolor",
            Self::CurrentCmykColor => "currentcmykcolor",
            Self::CurrentPoint => "currentpoint",
            Self::Concat => "concat",
            Self::CurrentMatrix => "currentmatrix",
            Self::SetFillGray => "setfillgray",
            Self::SetStrokeGray => "setstrokegray",
            Self::SetFillRgbColor => "setfillrgbcolor",
            Self::SetStrokeRgbColor => "setstrokergbcolor",
            Self::SetFillCmykColor => "setfillcmykcolor",
            Self::SetStrokeCmykColor => "setstrokecmykcolor",
            Self::Eoclip => "eoclip",
            Self::SetFontId => "setfontid",
            Self::SetFontSize => "setfontsize",
            Self::SetFont => "setfont",
            Self::Show => "show",
            Self::SetFillAlpha => "setfillalpha",
            Self::SetStrokeAlpha => "setstrokealpha",
            Self::SetBlendMode => "setblendmode",
            Self::SetTextRenderMode => "settextrendermode",
            Self::CurrentFillAlpha => "currentfillalpha",
            Self::CurrentStrokeAlpha => "currentstrokealpha",
            Self::CurrentBlendMode => "currentblendmode",
            Self::CurrentTextRenderMode => "currenttextrendermode",
            Self::FillStroke => "fillstroke",
            Self::EofillStroke => "eofillstroke",
            Self::BeginGroup => "begingroup",
            Self::EndGroup => "endgroup",
            Self::SetSoftMask => "setsoftmask",
            Self::ClearSoftMask => "clearsoftmask",
            Self::SetFillPattern => "setfillpattern",
            Self::SetStrokePattern => "setstrokepattern",
            Self::SetFillShading => "setfillshading",
            Self::SetStrokeShading => "setstrokeshading",
            Self::ShowShading => "showshading",
            Self::EndText => "endtext",
            Self::SetFillProfile => "setfillprofile",
            Self::SetStrokeProfile => "setstrokeprofile",
            Self::SetRenderIntent => "setrenderintent",
            Self::SetBlackPoint => "setblackpoint",
            Self::BeginGroupMeta => "begingroupmeta",
        }
    }

    fn from_u8(value: u8) -> Option<Self> {
        Some(match value {
            0 => Self::Cvr,
            1 => Self::Add,
            2 => Self::Sub,
            3 => Self::Mul,
            4 => Self::Div,
            5 => Self::Idiv,
            6 => Self::Mod,
            7 => Self::Exp,
            8 => Self::Neg,
            9 => Self::Abs,
            10 => Self::Sqrt,
            11 => Self::Sin,
            12 => Self::Cos,
            13 => Self::Ln,
            14 => Self::Log,
            15 => Self::Floor,
            16 => Self::Ceiling,
            17 => Self::Round,
            18 => Self::Truncate,
            19 => Self::Atan,
            20 => Self::Dup,
            21 => Self::Exch,
            22 => Self::Pop,
            23 => Self::Copy,
            24 => Self::Index,
            25 => Self::Roll,
            26 => Self::True,
            27 => Self::False,
            28 => Self::Eq,
            29 => Self::Ne,
            30 => Self::Gt,
            31 => Self::Ge,
            32 => Self::Lt,
            33 => Self::Le,
            34 => Self::And,
            35 => Self::Or,
            36 => Self::Bitshift,
            37 => Self::Not,
            38 => Self::If,
            39 => Self::Ifelse,
            40 => Self::Exec,
            41 => Self::Repeat,
            42 => Self::Dict,
            43 => Self::Begin,
            44 => Self::End,
            45 => Self::Def,
            46 => Self::Load,
            47 => Self::Where,
            48 => Self::Known,
            49 => Self::Get,
            50 => Self::Put,
            51 => Self::Currentdict,
            52 => Self::Countdictstack,
            53 => Self::Cleardictstack,
            54 => Self::Save,
            55 => Self::Restore,
            56 => Self::Showpage,
            57 => Self::Cvi,
            58 => Self::Count,
            59 => Self::Clear,
            60 => Self::Mark,
            61 => Self::Counttomark,
            62 => Self::Cleartomark,
            63 => Self::Loop,
            64 => Self::Exit,
            65 => Self::Stopped,
            66 => Self::Bind,
            67 => Self::Forall,
            68 => Self::For,
            69 => Self::Store,
            70 => Self::Undef,
            71 => Self::Maxlength,
            72 => Self::Length,
            73 => Self::LeftArray,
            74 => Self::RightArray,
            75 => Self::LeftDict,
            76 => Self::RightDict,
            77 => Self::Array,
            78 => Self::Gsave,
            79 => Self::Grestore,
            80 => Self::SetLineWidth,
            81 => Self::SetMiterLimit,
            82 => Self::SetLineCap,
            83 => Self::SetLineJoin,
            84 => Self::SetFlat,
            85 => Self::SetStrokeAdjust,
            86 => Self::SetOverprint,
            87 => Self::SetGray,
            88 => Self::SetRgbColor,
            89 => Self::NewPath,
            90 => Self::MoveTo,
            91 => Self::LineTo,
            92 => Self::CurveTo,
            93 => Self::ClosePath,
            94 => Self::Rect,
            95 => Self::Fill,
            96 => Self::Eofill,
            97 => Self::Stroke,
            98 => Self::Clip,
            99 => Self::SetDash,
            100 => Self::SetCmykColor,
            101 => Self::SetCharSpacing,
            102 => Self::SetWordSpacing,
            103 => Self::SetHorizontalScale,
            104 => Self::SetTextMatrix,
            105 => Self::CurrentLineWidth,
            106 => Self::CurrentMiterLimit,
            107 => Self::CurrentLineCap,
            108 => Self::CurrentLineJoin,
            109 => Self::CurrentFlat,
            110 => Self::CurrentStrokeAdjust,
            111 => Self::CurrentOverprint,
            112 => Self::CurrentRgbColor,
            113 => Self::CurrentCmykColor,
            114 => Self::CurrentPoint,
            115 => Self::Concat,
            116 => Self::CurrentMatrix,
            117 => Self::SetFillGray,
            118 => Self::SetStrokeGray,
            119 => Self::SetFillRgbColor,
            120 => Self::SetStrokeRgbColor,
            121 => Self::SetFillCmykColor,
            122 => Self::SetStrokeCmykColor,
            123 => Self::Eoclip,
            124 => Self::SetFontId,
            125 => Self::SetFontSize,
            126 => Self::SetFont,
            127 => Self::Show,
            128 => Self::SetFillAlpha,
            129 => Self::SetStrokeAlpha,
            130 => Self::SetBlendMode,
            131 => Self::SetTextRenderMode,
            132 => Self::CurrentFillAlpha,
            133 => Self::CurrentStrokeAlpha,
            134 => Self::CurrentBlendMode,
            135 => Self::CurrentTextRenderMode,
            136 => Self::FillStroke,
            137 => Self::EofillStroke,
            138 => Self::BeginGroup,
            139 => Self::EndGroup,
            140 => Self::SetSoftMask,
            141 => Self::ClearSoftMask,
            142 => Self::SetFillPattern,
            143 => Self::SetStrokePattern,
            144 => Self::SetFillShading,
            145 => Self::SetStrokeShading,
            146 => Self::ShowShading,
            147 => Self::EndText,
            148 => Self::SetFillProfile,
            149 => Self::SetStrokeProfile,
            150 => Self::SetRenderIntent,
            151 => Self::SetBlackPoint,
            152 => Self::BeginGroupMeta,
            _ => return None,
        })
    }
}

/// One fixed-size 32-bit instruction word:
/// `tag:8 | payload:24`.  Tags 0..=5 are encoded below; numeric literals live
/// in the program's constant table (`numbers`) and reference a 24-bit index.
/// The word is exactly 4 bytes—this is a compact stack-VM instruction, not a
/// 64-bit ISA.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inst(u32);

const INST_TAG_SHIFT: u32 = 24;
const INST_PAYLOAD_MASK: u32 = 0x00ff_ffff;
const INST_TAG_OP: u32 = 0;
const INST_TAG_NUMBER: u32 = 1;
const INST_TAG_LITERAL_NAME: u32 = 2;
const INST_TAG_NAME: u32 = 3;
const INST_TAG_STRING: u32 = 4;
const INST_TAG_PROC: u32 = 5;

/// Decoded instruction view (same variants as the source IR, on the stack only).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstKind {
    Op(OpCode),
    Number(u32),
    LiteralName(u32),
    Name(u32),
    String(u32),
    Proc(u32),
}

impl Inst {
    fn pack(tag: u32, payload: u32) -> Self {
        debug_assert!(payload <= INST_PAYLOAD_MASK);
        Self((tag << INST_TAG_SHIFT) | (payload & INST_PAYLOAD_MASK))
    }

    pub fn op(op: OpCode) -> Self {
        Self::pack(INST_TAG_OP, op as u32)
    }

    pub fn number(id: u32) -> Self {
        Self::pack(INST_TAG_NUMBER, id)
    }

    pub fn literal_name(id: u32) -> Self {
        Self::pack(INST_TAG_LITERAL_NAME, id)
    }

    pub fn name(id: u32) -> Self {
        Self::pack(INST_TAG_NAME, id)
    }

    pub fn string(id: u32) -> Self {
        Self::pack(INST_TAG_STRING, id)
    }

    pub fn proc(id: u32) -> Self {
        Self::pack(INST_TAG_PROC, id)
    }

    pub(crate) fn raw(self) -> u32 {
        self.0
    }

    fn from_word(word: u32) -> Option<Self> {
        let tag = word >> INST_TAG_SHIFT;
        let payload = word & INST_PAYLOAD_MASK;
        match tag {
            INST_TAG_OP => {
                if payload > u32::from(u8::MAX) {
                    return None;
                }
                OpCode::from_u8(payload as u8)?;
                Some(Self(word))
            }
            INST_TAG_NUMBER
            | INST_TAG_LITERAL_NAME
            | INST_TAG_NAME
            | INST_TAG_STRING
            | INST_TAG_PROC => Some(Self(word)),
            _ => None,
        }
    }

    /// Decodes the 4-byte word into a matchable instruction kind.  Words are
    /// validated at construction/decoding time.
    pub fn decode(self) -> InstKind {
        let tag = self.0 >> INST_TAG_SHIFT;
        let payload = self.0 & INST_PAYLOAD_MASK;
        match tag {
            INST_TAG_OP => InstKind::Op(OpCode::from_u8(payload as u8).unwrap_or(OpCode::Pop)),
            INST_TAG_NUMBER => InstKind::Number(payload),
            INST_TAG_LITERAL_NAME => InstKind::LiteralName(payload),
            INST_TAG_NAME => InstKind::Name(payload),
            INST_TAG_STRING => InstKind::String(payload),
            _ => InstKind::Proc(payload),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcInfo {
    pub start: u32,
    pub len: u32,
}

/// 1-based source line/column plus byte offsets for one instruction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SourceSpan {
    pub start: u32,
    pub end: u32,
    pub line: u32,
    pub column: u32,
}

impl SourceSpan {
    pub const UNKNOWN: Self = Self {
        start: 0,
        end: 0,
        line: 0,
        column: 0,
    };
}

/// Parallel source-span tree for one parsed token list (`children` mirrors
/// `PsToken::Proc`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TokenSpan {
    pub span: SourceSpan,
    pub children: Vec<TokenSpan>,
}

/// Fixed code page size.  `Inst` is one 4-byte word, so each page holds 2048
/// instructions and the arena never reallocates an existing code page.
pub const CODE_PAGE_BYTES: usize = 8 * 1024;
const _: () = assert!(std::mem::size_of::<Inst>() == 4);
const CODE_PAGE_INSTS: usize = CODE_PAGE_BYTES / std::mem::size_of::<Inst>();

#[derive(Clone, Debug, PartialEq)]
struct CodePage(Box<[Inst]>);

impl CodePage {
    fn empty() -> Self {
        Self(vec![Inst::number(0); CODE_PAGE_INSTS].into_boxed_slice())
    }
}

/// Paged code arena: pages are allocated at a fixed 8 KiB and only the page
/// table itself grows, avoiding repeated reallocation of one huge `Vec<Inst>`.
#[derive(Clone, Debug, Default, PartialEq)]
struct CodeArena {
    pages: Vec<CodePage>,
    len: u32,
}

impl CodeArena {
    fn len(&self) -> u32 {
        self.len
    }

    fn push(&mut self, inst: Inst) {
        let index = self.len as usize;
        if index % CODE_PAGE_INSTS == 0 {
            self.pages.push(CodePage::empty());
        }
        self.pages[index / CODE_PAGE_INSTS].0[index % CODE_PAGE_INSTS] = inst;
        self.len += 1;
    }

    fn get(&self, index: u32) -> Option<Inst> {
        if index >= self.len {
            return None;
        }
        let index = index as usize;
        self.pages
            .get(index / CODE_PAGE_INSTS)
            .map(|page| page.0[index % CODE_PAGE_INSTS])
    }

    fn iter(&self) -> CodeIter<'_> {
        CodeIter {
            arena: self,
            index: 0,
            end: self.len,
        }
    }
}

struct CodeIter<'a> {
    arena: &'a CodeArena,
    index: u32,
    end: u32,
}

impl Iterator for CodeIter<'_> {
    type Item = Inst;

    fn next(&mut self) -> Option<Self::Item> {
        if self.index >= self.end {
            return None;
        }
        let inst = self.arena.get(self.index)?;
        self.index += 1;
        Some(inst)
    }
}

#[derive(Debug, Default)]
pub struct PsProgram {
    code: CodeArena,
    procs: Vec<ProcInfo>,
    names: Vec<String>,
    strings: Vec<Vec<u8>>,
    numbers: Vec<f32>,
    spans: Vec<SourceSpan>,
    entry: u32,
    /// Cached SHA-256 of the canonical PSIR encoding.  Page snapshots and
    /// restores compare this digest instead of re-encoding the program.
    digest: OnceLock<[u8; 32]>,
}

impl Clone for PsProgram {
    fn clone(&self) -> Self {
        let digest = OnceLock::new();
        if let Some(value) = self.digest.get() {
            let _ = digest.set(*value);
        }
        Self {
            code: self.code.clone(),
            procs: self.procs.clone(),
            names: self.names.clone(),
            strings: self.strings.clone(),
            numbers: self.numbers.clone(),
            spans: self.spans.clone(),
            entry: self.entry,
            digest,
        }
    }
}

impl PartialEq for PsProgram {
    fn eq(&self, other: &Self) -> bool {
        self.code == other.code
            && self.procs == other.procs
            && self.names == other.names
            && self.strings == other.strings
            && self.numbers == other.numbers
            && self.spans == other.spans
            && self.entry == other.entry
    }
}

impl PsProgram {
    pub fn entry(&self) -> u32 {
        self.entry
    }

    /// Content identity of this program: SHA-256 of its canonical PSIR
    /// encoding, cached after the first call.
    pub fn digest(&self) -> [u8; 32] {
        *self.digest.get_or_init(|| {
            let bytes = self.encode().unwrap_or_default();
            let digest = Sha256::digest(&bytes);
            let mut out = [0u8; 32];
            out.copy_from_slice(&digest);
            out
        })
    }

    /// Iterates a procedure's instructions without requiring them to be a
    /// contiguous slice (procedures may cross a code-page boundary).
    pub fn instructions(&self, proc: u32) -> impl Iterator<Item = Inst> + '_ {
        let info = self.procs[proc as usize];
        let start = info.start;
        let end = start + info.len;
        let arena = &self.code;
        (start..end).filter_map(move |index| arena.get(index))
    }

    pub(crate) fn proc_info(&self, proc: u32) -> Option<ProcInfo> {
        self.procs.get(proc as usize).copied()
    }

    pub(crate) fn proc_count(&self) -> usize {
        self.procs.len()
    }

    pub(crate) fn has_spans(&self) -> bool {
        !self.spans.is_empty()
    }

    pub(crate) fn instruction_at(&self, index: u32) -> Option<Inst> {
        self.code.get(index)
    }

    pub(crate) fn instruction(&self, proc: u32, pc: u32) -> Option<Inst> {
        let info = self.procs.get(proc as usize)?;
        if pc >= info.len {
            return None;
        }
        self.code.get(info.start + pc)
    }

    #[cfg(test)]
    fn code_pages(&self) -> usize {
        self.code.pages.len()
    }

    pub(crate) fn name(&self, id: u32) -> Option<&str> {
        self.names.get(id as usize).map(String::as_str)
    }

    pub(crate) fn string(&self, id: u32) -> Option<&[u8]> {
        self.strings.get(id as usize).map(Vec::as_slice)
    }

    pub(crate) fn number(&self, id: u32) -> Option<f32> {
        self.numbers.get(id as usize).copied()
    }

    pub(crate) fn number_table(&self) -> &[f32] {
        &self.numbers
    }

    /// Returns an equality-saturation optimized copy of this program.
    ///
    /// The rewrite preserves operand-stack effects and the exact `f32`
    /// semantics of the VM/JIT; it never changes procedure ids, so callers
    /// that keep a `proc` id (entry/procedure table) stay valid.
    pub fn optimize(&self) -> PsProgram {
        crate::ps_egraph::optimize_program(self).0
    }

    /// Rebuilds the program from per-procedure instruction bodies.  Number
    /// constants are compacted and re-interned; names/strings/procedures keep
    /// their original ids.  When the original program carries source spans,
    /// `bodies` must carry a parallel span for every emitted instruction.
    pub(crate) fn rebuild_from_bodies(
        &self,
        bodies: Vec<(Vec<Inst>, Vec<SourceSpan>)>,
        extra_numbers: &[f32],
    ) -> PsProgram {
        let keep_spans = !self.spans.is_empty();
        let mut code = CodeArena::default();
        let mut procs = Vec::with_capacity(bodies.len());
        let mut spans = Vec::new();
        let mut number_ids: HashMap<u32, u32> = HashMap::new();
        let mut numbers = Vec::new();
        for (insts, inst_spans) in bodies {
            let start = code.len();
            let len = insts.len() as u32;
            for (offset, inst) in insts.into_iter().enumerate() {
                let inst = match inst.decode() {
                    InstKind::Number(old_id) => {
                        let new_id = match number_ids.get(&old_id) {
                            Some(id) => *id,
                            None => {
                                let id = numbers.len() as u32;
                                let value = if let Some(value) = self.numbers.get(old_id as usize) {
                                    *value
                                } else {
                                    old_id
                                        .checked_sub(self.numbers.len() as u32)
                                        .and_then(|index| extra_numbers.get(index as usize))
                                        .copied()
                                        .unwrap_or(0.0)
                                };
                                numbers.push(value);
                                number_ids.insert(old_id, id);
                                id
                            }
                        };
                        Inst::number(new_id)
                    }
                    _ => inst,
                };
                code.push(inst);
                if keep_spans {
                    spans.push(
                        inst_spans
                            .get(offset)
                            .copied()
                            .unwrap_or(SourceSpan::UNKNOWN),
                    );
                }
            }
            procs.push(ProcInfo { start, len });
        }
        PsProgram {
            code,
            procs,
            names: self.names.clone(),
            strings: self.strings.clone(),
            numbers,
            spans: if keep_spans { spans } else { Vec::new() },
            entry: self.entry,
            digest: OnceLock::new(),
        }
    }

    /// Source span for an instruction, when compiled from source with spans.
    pub fn span(&self, proc: u32, pc: u32) -> Option<SourceSpan> {
        let info = self.procs.get(proc as usize)?;
        if pc >= info.len {
            return None;
        }
        self.spans.get((info.start + pc) as usize).copied()
    }

    /// Encodes the complete program as a compact little-endian byte stream:
    /// names/strings/numbers tables, procedure `(start, len)` table, then
    /// fixed 4-byte instruction words (`tag:8 | payload:24`).
    pub fn encode(&self) -> Result<Vec<u8>, IrError> {
        let mut out = Vec::new();
        out.extend_from_slice(b"PSIR");
        push_u32(&mut out, 3);
        push_u32(&mut out, self.entry);
        push_u32(&mut out, u32_len(self.names.len(), "names")?);
        for name in &self.names {
            push_bytes(&mut out, name.as_bytes())?;
        }
        push_u32(&mut out, u32_len(self.strings.len(), "strings")?);
        for string in &self.strings {
            push_bytes(&mut out, string)?;
        }
        push_u32(&mut out, u32_len(self.numbers.len(), "numbers")?);
        for number in &self.numbers {
            push_u32(&mut out, number.to_bits());
        }
        push_u32(&mut out, u32_len(self.procs.len(), "procs")?);
        for proc in &self.procs {
            push_u32(&mut out, proc.start);
            push_u32(&mut out, proc.len);
        }
        push_u32(&mut out, self.code.len());
        for inst in self.code.iter() {
            push_u32(&mut out, inst.raw());
        }
        push_u32(&mut out, u32_len(self.spans.len(), "spans")?);
        for span in &self.spans {
            push_u32(&mut out, span.start);
            push_u32(&mut out, span.end);
            push_u32(&mut out, span.line);
            push_u32(&mut out, span.column);
        }
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, IrError> {
        let mut cursor = Cursor { bytes, pos: 0 };
        if cursor.take(4)? != b"PSIR" {
            return Err(IrError("bad IR magic".to_string()));
        }
        let version = cursor.u32()?;
        if version != 3 {
            return Err(IrError(format!("unsupported IR version {version}")));
        }
        let entry = cursor.u32()?;
        let name_count = cursor.u32()? as usize;
        let mut names = Vec::with_capacity(name_count);
        for _ in 0..name_count {
            let bytes = cursor.bytes()?;
            let name = String::from_utf8(bytes.to_vec())
                .map_err(|_| IrError("IR name is not UTF-8".to_string()))?;
            names.push(name);
        }
        let string_count = cursor.u32()? as usize;
        let mut strings = Vec::with_capacity(string_count);
        for _ in 0..string_count {
            strings.push(cursor.bytes()?.to_vec());
        }
        let number_count = cursor.u32()? as usize;
        let mut numbers = Vec::with_capacity(number_count);
        for _ in 0..number_count {
            numbers.push(f32::from_bits(cursor.u32()?));
        }
        let proc_count = cursor.u32()? as usize;
        let mut procs = Vec::with_capacity(proc_count);
        for _ in 0..proc_count {
            procs.push(ProcInfo {
                start: cursor.u32()?,
                len: cursor.u32()?,
            });
        }
        let code_count = cursor.u32()? as usize;
        let mut code = CodeArena::default();
        for _ in 0..code_count {
            let word = cursor.u32()?;
            let inst = Inst::from_word(word)
                .ok_or_else(|| IrError(format!("invalid instruction word {word:#x}")))?;
            code.push(inst);
        }
        let span_count = cursor.u32()? as usize;
        let mut spans = Vec::with_capacity(span_count);
        for _ in 0..span_count {
            spans.push(SourceSpan {
                start: cursor.u32()?,
                end: cursor.u32()?,
                line: cursor.u32()?,
                column: cursor.u32()?,
            });
        }
        if cursor.pos != bytes.len() {
            return Err(IrError("trailing bytes in IR".to_string()));
        }
        let program = Self {
            code,
            procs,
            names,
            strings,
            numbers,
            spans,
            entry,
            digest: OnceLock::new(),
        };
        program.validate()?;
        Ok(program)
    }

    fn validate(&self) -> Result<(), IrError> {
        if self.procs.get(self.entry as usize).is_none() {
            return Err(IrError("entry procedure out of range".to_string()));
        }
        if !self.spans.is_empty() && self.spans.len() != self.code.len() as usize {
            return Err(IrError("span table does not match code length".to_string()));
        }
        let code_len = self.code.len();
        for proc in &self.procs {
            let end = proc
                .start
                .checked_add(proc.len)
                .ok_or_else(|| IrError("procedure range overflow".to_string()))?;
            if end > code_len {
                return Err(IrError("procedure range out of bounds".to_string()));
            }
        }
        for inst in self.code.iter() {
            let invalid = match inst.decode() {
                InstKind::LiteralName(id) | InstKind::Name(id) => id as usize >= self.names.len(),
                InstKind::String(id) => id as usize >= self.strings.len(),
                InstKind::Number(id) => id as usize >= self.numbers.len(),
                InstKind::Proc(id) => id as usize >= self.procs.len(),
                InstKind::Op(_) => false,
            };
            if invalid {
                return Err(IrError("instruction index out of range".to_string()));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IrError(pub String);

impl fmt::Display for IrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for IrError {}

fn u32_len(len: usize, what: &str) -> Result<u32, IrError> {
    u32::try_from(len).map_err(|_| IrError(format!("{what} too large for IR")))
}

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn push_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), IrError> {
    push_u32(out, u32_len(bytes.len(), "bytes")?);
    out.extend_from_slice(bytes);
    Ok(())
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], IrError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| IrError("IR cursor overflow".to_string()))?;
        let slice = self
            .bytes
            .get(self.pos..end)
            .ok_or_else(|| IrError("truncated IR".to_string()))?;
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, IrError> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, IrError> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn bytes(&mut self) -> Result<&'a [u8], IrError> {
        let len = self.u32()? as usize;
        self.take(len)
    }
}

struct Builder {
    code: CodeArena,
    procs: Vec<ProcInfo>,
    names: Vec<String>,
    name_ids: HashMap<String, u32>,
    strings: Vec<Vec<u8>>,
    string_ids: HashMap<Vec<u8>, u32>,
    numbers: Vec<f32>,
    number_ids: HashMap<u32, u32>,
    spans: Vec<SourceSpan>,
    emit_spans: bool,
}

impl Builder {
    fn new(emit_spans: bool) -> Self {
        Self {
            code: CodeArena::default(),
            procs: Vec::new(),
            names: Vec::new(),
            name_ids: HashMap::new(),
            strings: Vec::new(),
            string_ids: HashMap::new(),
            numbers: Vec::new(),
            number_ids: HashMap::new(),
            spans: Vec::new(),
            emit_spans,
        }
    }

    fn name_id(&mut self, name: &str) -> u32 {
        if let Some(id) = self.name_ids.get(name) {
            return *id;
        }
        let id = self.names.len() as u32;
        self.names.push(name.to_string());
        self.name_ids.insert(name.to_string(), id);
        id
    }

    fn string_id(&mut self, bytes: &[u8]) -> u32 {
        if let Some(id) = self.string_ids.get(bytes) {
            return *id;
        }
        let id = self.strings.len() as u32;
        self.strings.push(bytes.to_vec());
        self.string_ids.insert(bytes.to_vec(), id);
        id
    }

    fn number_id(&mut self, value: f32) -> u32 {
        let bits = value.to_bits();
        if let Some(id) = self.number_ids.get(&bits) {
            return *id;
        }
        let id = self.numbers.len() as u32;
        self.numbers.push(value);
        self.number_ids.insert(bits, id);
        id
    }

    fn compile_proc(&mut self, tokens: &[PsToken], token_spans: Option<&[TokenSpan]>) -> u32 {
        let mut local = Vec::new();
        let mut local_spans = Vec::new();
        for (token_index, token) in tokens.iter().enumerate() {
            let node = token_spans.and_then(|spans| spans.get(token_index));
            let span = node.map_or(SourceSpan::UNKNOWN, |node| node.span);
            let before = local.len();
            match token {
                PsToken::Number(value) => {
                    let id = self.number_id(*value);
                    local.push(Inst::number(id));
                }
                PsToken::Op(name) => match OpCode::from_name(name) {
                    Some(op) => local.push(Inst::op(op)),
                    None => {
                        let id = self.name_id(name);
                        local.push(Inst::name(id));
                    }
                },
                PsToken::LiteralName(name) => {
                    let id = self.name_id(name);
                    local.push(Inst::literal_name(id));
                }
                PsToken::ImmediateName(name) => {
                    let id = self.name_id(name);
                    local.push(Inst::literal_name(id));
                    local.push(Inst::op(OpCode::Load));
                }
                PsToken::String(bytes) => {
                    let id = self.string_id(bytes);
                    local.push(Inst::string(id));
                }
                PsToken::Proc(inner) => {
                    let child_spans = node.map(|node| node.children.as_slice());
                    let child = self.compile_proc(inner, child_spans);
                    local.push(Inst::proc(child));
                }
            }
            let emitted = local.len() - before;
            for _ in 0..emitted {
                local_spans.push(span);
            }
        }
        let start = self.code.len();
        let len = local.len() as u32;
        for (inst, span) in local.into_iter().zip(local_spans) {
            self.code.push(inst);
            if self.emit_spans {
                self.spans.push(span);
            }
        }
        let id = self.procs.len() as u32;
        self.procs.push(ProcInfo { start, len });
        id
    }
}

/// Compiles the token tree into the shared flat IR.
pub fn compile_tokens(tokens: &[PsToken]) -> PsProgram {
    compile_tokens_with_spans(tokens, None)
}

/// Compiles with a parallel source-span tree; spans are stored per instruction
/// and serialized with the program.
pub fn compile_tokens_with_spans(tokens: &[PsToken], spans: Option<&[TokenSpan]>) -> PsProgram {
    let mut builder = Builder::new(spans.is_some());
    let entry = builder.compile_proc(tokens, spans);
    PsProgram {
        code: builder.code,
        procs: builder.procs,
        names: builder.names,
        strings: builder.strings,
        numbers: builder.numbers,
        spans: builder.spans,
        entry,
        digest: OnceLock::new(),
    }
}

pub fn compile_arc(tokens: &[PsToken]) -> Arc<PsProgram> {
    Arc::new(compile_tokens(tokens))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_roundtrip_preserves_program() {
        let tokens =
            crate::ps_vm::parse_ps_program("{dup mul} {add} ifelse /foo (bar) def 1.5 exch pop")
                .expect("parse");
        let program = compile_tokens(&tokens);
        let encoded = program.encode().expect("encode");
        assert_eq!(&encoded[..4], b"PSIR");
        let digest = program.digest();
        assert_eq!(program.digest(), digest);
        let decoded = PsProgram::decode(&encoded).expect("decode");
        assert_eq!(decoded, program);
        assert_eq!(decoded.digest(), digest);
        assert_eq!(decoded.encode().unwrap(), encoded);
    }

    #[test]
    fn code_pages_are_fixed_8k_and_cross_boundaries() {
        let tokens = (0..2500)
            .map(|index| PsToken::Number(index as f32))
            .collect::<Vec<_>>();
        let program = compile_tokens(&tokens);
        assert!(program.code.len() > 2048);
        assert_eq!(program.code_pages(), 2);
        for page in &program.code.pages {
            assert_eq!(page.0.len() * std::mem::size_of::<Inst>(), CODE_PAGE_BYTES);
        }
        let decoded = PsProgram::decode(&program.encode().unwrap()).unwrap();
        assert_eq!(decoded, program);
        assert_eq!(decoded.instructions(decoded.entry()).count(), 2500);
    }

    #[test]
    fn code_is_fixed_width_and_uses_indices() {
        let tokens = crate::ps_vm::parse_ps_program("{1 2 add}").expect("parse");
        let program = compile_tokens(&tokens);
        let code_len = program.code.len() as usize;
        let encoded = program.encode().unwrap();
        // 4 magic + 4 version + 4 entry + tables/counts + 4 bytes per inst.
        assert!(encoded.len() >= 16 + code_len * 4);
        assert!(program.instructions(program.entry()).all(|inst| {
            matches!(
                inst.decode(),
                InstKind::Op(_)
                    | InstKind::Number(_)
                    | InstKind::LiteralName(_)
                    | InstKind::Name(_)
                    | InstKind::String(_)
                    | InstKind::Proc(_)
            )
        }));
    }
    #[test]
    fn fidelity_operators_roundtrip_with_appended_ids() {
        let tokens = crate::ps_vm::parse_ps_program(
            "0.5 setfillalpha 0.25 setstrokealpha 1 setblendmode 2 settextrendermode \
             currentfillalpha currentstrokealpha currentblendmode currenttextrendermode \
             fillstroke eofillstroke begingroup endgroup setsoftmask clearsoftmask \
             setfillpattern setstrokepattern setfillshading setstrokeshading showshading",
        )
        .expect("parse");
        let program = compile_tokens(&tokens);
        let operators: Vec<&str> = program
            .instructions(program.entry())
            .filter_map(|inst| match inst.decode() {
                InstKind::Op(op) => Some(op.name()),
                _ => None,
            })
            .collect();
        assert_eq!(
            operators,
            vec![
                "setfillalpha",
                "setstrokealpha",
                "setblendmode",
                "settextrendermode",
                "currentfillalpha",
                "currentstrokealpha",
                "currentblendmode",
                "currenttextrendermode",
                "fillstroke",
                "eofillstroke",
                "begingroup",
                "endgroup",
                "setsoftmask",
                "clearsoftmask",
                "setfillpattern",
                "setstrokepattern",
                "setfillshading",
                "setstrokeshading",
                "showshading",
            ]
        );
        assert_eq!(OpCode::from_u8(127), Some(OpCode::Show));
        assert_eq!(OpCode::from_u8(128), Some(OpCode::SetFillAlpha));
        assert_eq!(OpCode::from_u8(135), Some(OpCode::CurrentTextRenderMode));
        assert_eq!(OpCode::from_u8(136), Some(OpCode::FillStroke));
        assert_eq!(OpCode::from_u8(146), Some(OpCode::ShowShading));
        assert_eq!(OpCode::from_u8(147), Some(OpCode::EndText));
        assert_eq!(OpCode::from_u8(152), Some(OpCode::BeginGroupMeta));
        assert_eq!(OpCode::from_u8(153), None);
        let encoded = program.encode().expect("encode");
        let decoded = PsProgram::decode(&encoded).expect("decode");
        assert_eq!(decoded, program);
        assert_eq!(decoded.encode().unwrap(), encoded);
    }
}
