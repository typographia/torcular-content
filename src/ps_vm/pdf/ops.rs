use std::fmt::Write;

use torcular_syntax::lopdf::Object;

use crate::ps_vm::pdf_resources::PdfColorSpace;

pub(super) fn operand_number(operator: &str, operand: &Object) -> Result<f32, String> {
    match operand {
        Object::Integer(value) => Ok(*value as f32),
        Object::Real(value) => Ok(*value),
        other => Err(format!(
            "pdf operator {operator:?} expects numbers, got {other:?}"
        )),
    }
}

pub(super) fn numbers(operator: &str, operands: &[Object]) -> Result<Vec<f32>, String> {
    operands
        .iter()
        .map(|operand| operand_number(operator, operand))
        .collect()
}

pub(super) fn exact(operator: &str, operands: &[Object], count: usize) -> Result<Vec<f32>, String> {
    if operands.len() != count {
        return Err(format!(
            "pdf operator {operator:?} expects {count} operands, got {}",
            operands.len()
        ));
    }
    numbers(operator, operands)
}

pub(super) fn write_numbers(out: &mut String, values: &[f32]) {
    for value in values {
        let _ = write!(out, "{value} ");
    }
}

pub(super) fn operand_string(operator: &str, operand: &Object) -> Result<Vec<u8>, String> {
    match operand {
        Object::String(value, _) => Ok(value.as_slice().to_vec()),
        other => Err(format!(
            "pdf operator {operator:?} expects a string, got {other:?}"
        )),
    }
}

pub(super) fn operand_name(operator: &str, operand: &Object) -> Result<String, String> {
    match operand {
        Object::Name(name) => std::str::from_utf8(name)
            .map(str::to_string)
            .map_err(|_| format!("pdf operator {operator:?} has a non-UTF-8 name")),
        other => Err(format!(
            "pdf operator {operator:?} expects a name, got {other:?}"
        )),
    }
}

pub(super) fn ps_string(bytes: &[u8], out: &mut String) {
    out.push('(');
    for byte in bytes {
        match *byte {
            b'(' | b')' | b'\\' => {
                out.push('\\');
                out.push(char::from(*byte));
            }
            0x20..=0x7e => out.push(char::from(*byte)),
            other => {
                let _ = write!(out, "\\{other:03o}");
            }
        }
    }
    out.push(')');
}

#[cold]
pub(super) fn tile_vm_error(error: impl std::fmt::Display) -> String {
    format!("tiling pattern cell VM: {error}")
}

#[cold]
pub(super) fn pattern_resource_error(name: &str, reason: String) -> String {
    format!("pdf Pattern resource {name:?}: {reason}")
}

#[cold]
pub(super) fn ext_gstate_resource_error(name: &str, reason: String) -> String {
    format!("pdf ExtGState resource {name:?}: {reason}")
}

pub(super) fn tile_opcode_error(opcode: u16) -> String {
    format!("tiling pattern cell emitted unknown opcode {opcode}")
}

pub(super) fn write_color_operator(
    out: &mut String,
    space: &PdfColorSpace,
    values: &[f32],
    stroke: bool,
) {
    let (count, operator) = match space {
        PdfColorSpace::Gray => (
            1,
            if stroke {
                "setstrokegray\n"
            } else {
                "setfillgray\n"
            },
        ),
        PdfColorSpace::Rgb => (
            3,
            if stroke {
                "setstrokergbcolor\n"
            } else {
                "setfillrgbcolor\n"
            },
        ),
        PdfColorSpace::Cmyk => (
            4,
            if stroke {
                "setstrokecmykcolor\n"
            } else {
                "setfillcmykcolor\n"
            },
        ),
        _ => return,
    };
    write_numbers(out, &values[..count.min(values.len())]);
    out.push_str(operator);
}
