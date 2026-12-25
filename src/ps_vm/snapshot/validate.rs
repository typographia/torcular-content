//! Structural validation of page-snapshot procedure references and undo logs.

use super::super::CheckpointError;
use super::{SnapExecFrame, SnapObject, SnapUndo, SnapValue};
use crate::ps_ir::PsProgram;

pub(super) fn validate_proc_ref(
    program: &PsProgram,
    proc: u32,
    pc: Option<u32>,
) -> Result<(), CheckpointError> {
    let Some(info) = program.proc_info(proc) else {
        return Err(CheckpointError(format!(
            "page snapshot references unknown procedure {proc}"
        )));
    };
    if let Some(pc) = pc {
        if pc > info.len {
            return Err(CheckpointError(format!(
                "page snapshot pc {pc} out of range for procedure {proc}"
            )));
        }
    }
    Ok(())
}

pub(super) fn validate_snap_value(
    value: &SnapValue,
    program: &PsProgram,
) -> Result<(), CheckpointError> {
    if let SnapValue::Exec(proc) = value {
        validate_proc_ref(program, *proc, None)?;
    }
    Ok(())
}

pub(super) fn validate_snap_exec(
    frame: &SnapExecFrame,
    program: &PsProgram,
) -> Result<(), CheckpointError> {
    match frame {
        SnapExecFrame::Proc { proc, pc, .. } | SnapExecFrame::Loop { proc, pc } => {
            validate_proc_ref(program, *proc, Some(*pc))?;
        }
        SnapExecFrame::Forall { items, proc, .. } => {
            validate_proc_ref(program, *proc, None)?;
            for item in items {
                validate_snap_value(item, program)?;
            }
        }
        SnapExecFrame::For { proc, .. } => validate_proc_ref(program, *proc, None)?,
        SnapExecFrame::Stopped => {}
    }
    Ok(())
}

pub(super) fn validate_snap_undo(
    undo: &SnapUndo,
    program: &PsProgram,
) -> Result<(), CheckpointError> {
    match undo {
        SnapUndo::Dict { old, .. } => {
            if let Some(value) = old {
                validate_snap_value(value, program)?;
            }
        }
        SnapUndo::Array { old, .. } => validate_snap_value(old, program)?,
        SnapUndo::String { .. } => {}
    }
    Ok(())
}

pub(super) fn validate_snap_object(
    object: &SnapObject,
    program: &PsProgram,
) -> Result<(), CheckpointError> {
    match object {
        SnapObject::String(_) => {}
        SnapObject::Array(values) => {
            for value in values {
                validate_snap_value(value, program)?;
            }
        }
        SnapObject::Dict(entries, _) => {
            for (_, value) in entries {
                validate_snap_value(value, program)?;
            }
        }
    }
    Ok(())
}
