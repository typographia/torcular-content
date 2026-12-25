//! Host-command classification shared by the VM cell capture loops.

use crate::ps_vm::HostCommandOpcode;

pub(crate) enum CellCommandStyle {
    /// The command is not recorded in a cell command list.
    Skip,
    /// Recorded without a style snapshot.
    Unstyled,
    /// Recorded with the VM style snapshot in force at emission.
    Styled,
    /// A page-device command that a cell cannot contain.
    PageDevice,
}

pub(crate) fn cell_command_style(opcode: HostCommandOpcode) -> CellCommandStyle {
    use CellCommandStyle::{PageDevice, Skip, Styled, Unstyled};
    match opcode {
        HostCommandOpcode::MoveTo
        | HostCommandOpcode::LineTo
        | HostCommandOpcode::CurveTo
        | HostCommandOpcode::ClosePath
        | HostCommandOpcode::Rect
        | HostCommandOpcode::NewPath
        | HostCommandOpcode::SaveState
        | HostCommandOpcode::RestoreState
        | HostCommandOpcode::SetFillShading
        | HostCommandOpcode::SetStrokeShading
        | HostCommandOpcode::SetFillPattern
        | HostCommandOpcode::SetStrokePattern
        | HostCommandOpcode::SetSoftMask
        | HostCommandOpcode::ClearSoftMask
        | HostCommandOpcode::SetTextMatrix
        | HostCommandOpcode::SetFillColor
        | HostCommandOpcode::SetStrokeColor
        | HostCommandOpcode::EndGroup => Unstyled,
        HostCommandOpcode::Fill
        | HostCommandOpcode::Eofill
        | HostCommandOpcode::Stroke
        | HostCommandOpcode::FillStroke
        | HostCommandOpcode::EofillStroke
        | HostCommandOpcode::Clip
        | HostCommandOpcode::Eoclip
        | HostCommandOpcode::ShowText
        | HostCommandOpcode::ShowTextWide
        | HostCommandOpcode::EndText
        | HostCommandOpcode::ShowImage
        | HostCommandOpcode::ShowShading
        | HostCommandOpcode::BeginGroup => Styled,
        HostCommandOpcode::BeginText
        | HostCommandOpcode::SetFont
        | HostCommandOpcode::Concat
        | HostCommandOpcode::SetFillColorSpace
        | HostCommandOpcode::SetStrokeColorSpace
        | HostCommandOpcode::SetLineWidth
        | HostCommandOpcode::SetLineCap
        | HostCommandOpcode::SetLineJoin
        | HostCommandOpcode::SetMiterLimit
        | HostCommandOpcode::SetDash
        | HostCommandOpcode::SetFlat
        | HostCommandOpcode::SetStrokeAdjust
        | HostCommandOpcode::SetOverprint => Skip,
        HostCommandOpcode::SetPageDevice | HostCommandOpcode::ShowPage => PageDevice,
    }
}
