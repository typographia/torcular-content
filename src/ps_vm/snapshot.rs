//! Compact page-level snapshots for the PostScript VM.
//!
//! A [`PageSnapshot`] is a serialized resume point at a `showpage` boundary.
//! Unlike the self-contained `PSVC` checkpoint (which embeds the complete
//! program IR), a page snapshot keeps:
//!
//! * a 32-byte content digest of the program (the host owns the `PsProgram`);
//! * the compact [`ContextRegisters`] bank (only set slots are stored);
//! * the operand/execution/dictionary/save state as a deduplicated object
//!   graph with varint lengths and an interned string table, preserving
//!   shared mutable array/string/dictionary references and cycles;
//! * the opaque host/gsave payload.
//!
//! The object-graph representation is intentionally small: a page with a few
//! variables serializes in a couple of hundred bytes and never grows with the
//! size of the program IR.  This is the state a reader restores for a page
//! jump instead of replaying previous pages.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use super::{
    get_file_table, get_font_metrics_extra, get_image_alpha, get_shading, program_digest,
    put_bytes, put_file_table, put_font_metrics_extra, put_image_alpha_mask, put_shading, put_u32,
    put_var_len, put_var_u32, put_var_u64, CheckpointError, CheckpointHostCodec, ContextRegisters,
    CpReader, ExecFrame, FileTable, FontMetrics, HostCommand, HostRegisters, ImageFilter,
    ImageSpec, NumericGState, PsDict, PsProgram, SaveFrame, Undo, Value, Vm, VmMode, VmPattern,
    VmShading, VmSoftMask, HOST_COMMAND_ARGS,
};

mod jit;
mod tables;
mod validate;
pub use jit::{JitPageState, PageTarget};
use tables::{
    get_snapshot_image, get_snapshot_patterns, get_snapshot_soft_masks, put_snapshot_image,
    put_snapshot_patterns, put_snapshot_soft_masks,
};
#[cfg(test)]
use validate::validate_proc_ref;
use validate::{validate_snap_exec, validate_snap_object, validate_snap_undo, validate_snap_value};

/// Content identity of the program a page snapshot belongs to.
pub type ProgramDigest = [u8; 32];

const SNAPSHOT_MAGIC: &[u8; 4] = b"PSPS";
/// PSPS v18 adds per-font substitute and CMap/CIDToGID encoding metadata.
const SNAPSHOT_VERSION: u8 = 18;
const HEADER_LEN: usize = 4 + 1 + 1 + 32;

/// An immutable, compact serialized VM page snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageSnapshot {
    bytes: Vec<u8>,
}

impl PageSnapshot {
    /// Wraps already-encoded snapshot bytes after validating the header.
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, CheckpointError> {
        if bytes.len() < HEADER_LEN || &bytes[..4] != SNAPSHOT_MAGIC {
            return Err(CheckpointError("bad page snapshot magic".to_string()));
        }
        if bytes[4] != SNAPSHOT_VERSION {
            return Err(CheckpointError(
                "unsupported page snapshot version".to_string(),
            ));
        }
        if bytes[5] > 1 {
            return Err(CheckpointError(format!(
                "unknown page snapshot mode {}",
                bytes[5]
            )));
        }
        Ok(Self { bytes })
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    #[must_use]
    pub fn estimated_bytes(&self) -> usize {
        self.bytes.len()
    }

    #[must_use]
    pub fn program_digest(&self) -> ProgramDigest {
        let mut digest = [0u8; 32];
        digest.copy_from_slice(&self.bytes[6..38]);
        digest
    }

    /// Page number stored in the header (the value of `pages_emitted` when
    /// the snapshot was taken).  Parses only the first varint after the
    /// header, so a host can index a page map without decoding the VM.
    pub fn page_count(&self) -> Result<u32, CheckpointError> {
        let mut reader = CpReader {
            bytes: &self.bytes,
            pos: HEADER_LEN,
        };
        reader.var_u32()
    }
}

#[derive(Clone, Debug)]
enum SnapObject {
    String(Vec<u8>),
    Array(Vec<SnapValue>),
    Dict(Vec<(String, SnapValue)>, usize),
}

#[derive(Clone, Debug)]
enum SnapValue {
    Number(f32),
    Bool(bool),
    Name(String),
    StringRef(u32),
    Exec(u32),
    ArrayRef(u32),
    DictRef(u32),
    Mark,
    Save(u32),
    Null,
}

#[derive(Clone, Debug)]
enum SnapExecFrame {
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
        items: Vec<SnapValue>,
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
enum SnapUndo {
    Dict {
        dict: u32,
        key: String,
        old: Option<SnapValue>,
    },
    Array {
        array: u32,
        index: usize,
        old: SnapValue,
    },
    String {
        string: u32,
        index: usize,
        old: u8,
    },
}

#[derive(Clone, Debug)]
struct SnapSaveFrame {
    id: u32,
    dicts: Vec<u32>,
    files: FileTable,
    undo: Vec<SnapUndo>,
}

#[derive(Default)]
struct Capture {
    ids: HashMap<(u8, usize), u32>,
    objects: Vec<SnapObject>,
}

impl Capture {
    fn reserve(&mut self, key: (u8, usize), object: SnapObject) -> Result<u32, CheckpointError> {
        let id = u32::try_from(self.objects.len())
            .map_err(|_| CheckpointError("snapshot object count overflow".to_string()))?;
        self.ids.insert(key, id);
        self.objects.push(object);
        Ok(id)
    }

    fn capture_string(&mut self, bytes: &Arc<RefCell<Vec<u8>>>) -> Result<u32, CheckpointError> {
        let key = (0u8, Arc::as_ptr(bytes) as usize);
        if let Some(id) = self.ids.get(&key) {
            return Ok(*id);
        }
        let value = bytes.borrow().clone();
        self.reserve(key, SnapObject::String(value))
    }

    fn capture_array(&mut self, array: &Arc<RefCell<Vec<Value>>>) -> Result<u32, CheckpointError> {
        let key = (1u8, Arc::as_ptr(array) as usize);
        if let Some(id) = self.ids.get(&key) {
            return Ok(*id);
        }
        let id = self.reserve(key, SnapObject::Array(Vec::new()))?;
        let mut values = Vec::new();
        {
            let borrowed = array.borrow();
            for value in borrowed.iter() {
                values.push(self.capture_value(value)?);
            }
        }
        self.objects[id as usize] = SnapObject::Array(values);
        Ok(id)
    }

    fn capture_dict(&mut self, dict: &PsDict) -> Result<u32, CheckpointError> {
        let key = (2u8, dict.identity());
        if let Some(id) = self.ids.get(&key) {
            return Ok(*id);
        }
        let id = self.reserve(key, SnapObject::Dict(Vec::new(), 0))?;
        let mut entries = Vec::new();
        {
            let borrowed = dict.0.borrow();
            for (name, value) in borrowed.iter() {
                entries.push((name.clone(), self.capture_value(value)?));
            }
        }
        self.objects[id as usize] = SnapObject::Dict(entries, dict.capacity());
        Ok(id)
    }

    fn capture_value(&mut self, value: &Value) -> Result<SnapValue, CheckpointError> {
        Ok(match value {
            Value::Number(number) => SnapValue::Number(*number),
            Value::Bool(value) => SnapValue::Bool(*value),
            Value::Name(name) => SnapValue::Name(name.to_string()),
            Value::String(bytes) => SnapValue::StringRef(self.capture_string(bytes)?),
            Value::Exec(proc) => SnapValue::Exec(*proc),
            Value::Array(array) => SnapValue::ArrayRef(self.capture_array(array)?),
            Value::Dict(dict) => SnapValue::DictRef(self.capture_dict(dict)?),
            Value::Mark => SnapValue::Mark,
            Value::Save(id) => SnapValue::Save(*id),
            Value::Null => SnapValue::Null,
        })
    }

    fn capture_exec(&mut self, frame: &ExecFrame) -> Result<SnapExecFrame, CheckpointError> {
        Ok(match frame {
            ExecFrame::Proc {
                proc,
                pc,
                remaining,
            } => SnapExecFrame::Proc {
                proc: *proc,
                pc: *pc,
                remaining: *remaining,
            },
            ExecFrame::Loop { proc, pc } => SnapExecFrame::Loop {
                proc: *proc,
                pc: *pc,
            },
            ExecFrame::Forall {
                items,
                stride,
                next,
                proc,
            } => {
                let mut captured = Vec::with_capacity(items.len());
                for item in items.iter() {
                    captured.push(self.capture_value(item)?);
                }
                SnapExecFrame::Forall {
                    items: captured,
                    stride: *stride,
                    next: *next,
                    proc: *proc,
                }
            }
            ExecFrame::For {
                current,
                step,
                limit,
                proc,
            } => SnapExecFrame::For {
                current: *current,
                step: *step,
                limit: *limit,
                proc: *proc,
            },
            ExecFrame::Stopped => SnapExecFrame::Stopped,
        })
    }

    fn capture_undo(&mut self, undo: &Undo) -> Result<SnapUndo, CheckpointError> {
        Ok(match undo {
            Undo::Dict { dict, key, old } => SnapUndo::Dict {
                dict: self.capture_dict(dict)?,
                key: key.clone(),
                old: match old {
                    Some(value) => Some(self.capture_value(value)?),
                    None => None,
                },
            },
            Undo::Array { array, index, old } => SnapUndo::Array {
                array: self.capture_array(array)?,
                index: *index,
                old: self.capture_value(old)?,
            },
            Undo::String { bytes, index, old } => SnapUndo::String {
                string: self.capture_string(bytes)?,
                index: *index,
                old: *old,
            },
        })
    }

    fn capture_save(&mut self, frame: &SaveFrame) -> Result<SnapSaveFrame, CheckpointError> {
        let mut dicts = Vec::with_capacity(frame.dicts.len());
        for dict in &frame.dicts {
            dicts.push(self.capture_dict(dict)?);
        }
        let mut undo = Vec::with_capacity(frame.undo.len());
        for item in &frame.undo {
            undo.push(self.capture_undo(item)?);
        }
        Ok(SnapSaveFrame {
            id: frame.id,
            dicts,
            files: frame.files.clone(),
            undo,
        })
    }
}

#[derive(Default)]
struct StringPool {
    ids: HashMap<Vec<u8>, u32>,
    values: Vec<Vec<u8>>,
}

impl StringPool {
    fn intern(&mut self, value: &str) -> Result<u32, CheckpointError> {
        let bytes = value.as_bytes().to_vec();
        if let Some(id) = self.ids.get(&bytes) {
            return Ok(*id);
        }
        let id = u32::try_from(self.values.len())
            .map_err(|_| CheckpointError("snapshot string table overflow".to_string()))?;
        self.ids.insert(bytes.clone(), id);
        self.values.push(bytes);
        Ok(id)
    }
}

fn put_value(
    out: &mut Vec<u8>,
    value: &SnapValue,
    strings: &mut StringPool,
) -> Result<(), CheckpointError> {
    match value {
        SnapValue::Number(number) => {
            out.push(0);
            put_u32(out, number.to_bits());
        }
        SnapValue::Bool(value) => {
            out.push(1);
            out.push(u8::from(*value));
        }
        SnapValue::Name(name) => {
            out.push(2);
            put_var_u32(out, strings.intern(name)?);
        }
        SnapValue::StringRef(id) => {
            out.push(3);
            put_var_u32(out, *id);
        }
        SnapValue::Exec(proc) => {
            out.push(4);
            put_var_u32(out, *proc);
        }
        SnapValue::ArrayRef(id) => {
            out.push(5);
            put_var_u32(out, *id);
        }
        SnapValue::DictRef(id) => {
            out.push(6);
            put_var_u32(out, *id);
        }
        SnapValue::Mark => out.push(7),
        SnapValue::Save(id) => {
            out.push(8);
            put_var_u32(out, *id);
        }
        SnapValue::Null => out.push(9),
    }
    Ok(())
}

fn put_exec(
    out: &mut Vec<u8>,
    frame: &SnapExecFrame,
    strings: &mut StringPool,
) -> Result<(), CheckpointError> {
    match frame {
        SnapExecFrame::Proc {
            proc,
            pc,
            remaining,
        } => {
            out.push(0);
            put_var_u32(out, *proc);
            put_var_u32(out, *pc);
            put_var_u32(out, *remaining);
        }
        SnapExecFrame::Loop { proc, pc } => {
            out.push(1);
            put_var_u32(out, *proc);
            put_var_u32(out, *pc);
        }
        SnapExecFrame::Forall {
            items,
            stride,
            next,
            proc,
        } => {
            out.push(2);
            put_var_len(out, items.len())?;
            for item in items {
                put_value(out, item, strings)?;
            }
            put_var_u32(out, *stride);
            put_var_u32(out, *next);
            put_var_u32(out, *proc);
        }
        SnapExecFrame::For {
            current,
            step,
            limit,
            proc,
        } => {
            out.push(3);
            put_u32(out, current.to_bits());
            put_u32(out, step.to_bits());
            put_u32(out, limit.to_bits());
            put_var_u32(out, *proc);
        }
        SnapExecFrame::Stopped => out.push(4),
    }
    Ok(())
}

fn put_undo(
    out: &mut Vec<u8>,
    undo: &SnapUndo,
    strings: &mut StringPool,
) -> Result<(), CheckpointError> {
    match undo {
        SnapUndo::Dict { dict, key, old } => {
            out.push(0);
            put_var_u32(out, *dict);
            put_var_u32(out, strings.intern(key)?);
            match old {
                Some(value) => {
                    out.push(1);
                    put_value(out, value, strings)?;
                }
                None => out.push(0),
            }
        }
        SnapUndo::Array { array, index, old } => {
            out.push(1);
            put_var_u32(out, *array);
            put_var_u32(
                out,
                u32::try_from(*index)
                    .map_err(|_| CheckpointError("snapshot index overflow".to_string()))?,
            );
            put_value(out, old, strings)?;
        }
        SnapUndo::String { string, index, old } => {
            out.push(2);
            put_var_u32(out, *string);
            put_var_u32(
                out,
                u32::try_from(*index)
                    .map_err(|_| CheckpointError("snapshot index overflow".to_string()))?,
            );
            out.push(*old);
        }
    }
    Ok(())
}

fn put_host(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), CheckpointError> {
    put_var_len(out, bytes.len())?;
    out.extend_from_slice(bytes);
    Ok(())
}

fn read_bytes(reader: &mut CpReader<'_>) -> Result<Vec<u8>, CheckpointError> {
    let len = reader.var_u32()? as usize;
    Ok(reader.take(len)?.to_vec())
}

fn read_string(reader: &mut CpReader<'_>, strings: &[String]) -> Result<String, CheckpointError> {
    let id = reader.var_u32()? as usize;
    strings
        .get(id)
        .cloned()
        .ok_or_else(|| CheckpointError("snapshot string id out of range".to_string()))
}

fn read_value(reader: &mut CpReader<'_>, strings: &[String]) -> Result<SnapValue, CheckpointError> {
    Ok(match reader.u8()? {
        0 => SnapValue::Number(f32::from_bits(reader.u32()?)),
        1 => SnapValue::Bool(reader.u8()? != 0),
        2 => SnapValue::Name(read_string(reader, strings)?),
        3 => SnapValue::StringRef(reader.var_u32()?),
        4 => SnapValue::Exec(reader.var_u32()?),
        5 => SnapValue::ArrayRef(reader.var_u32()?),
        6 => SnapValue::DictRef(reader.var_u32()?),
        7 => SnapValue::Mark,
        8 => SnapValue::Save(reader.var_u32()?),
        9 => SnapValue::Null,
        tag => {
            return Err(CheckpointError(format!(
                "unknown page snapshot value tag {tag}"
            )))
        }
    })
}

fn read_exec(
    reader: &mut CpReader<'_>,
    strings: &[String],
) -> Result<SnapExecFrame, CheckpointError> {
    Ok(match reader.u8()? {
        0 => SnapExecFrame::Proc {
            proc: reader.var_u32()?,
            pc: reader.var_u32()?,
            remaining: reader.var_u32()?,
        },
        1 => SnapExecFrame::Loop {
            proc: reader.var_u32()?,
            pc: reader.var_u32()?,
        },
        2 => {
            let len = reader.var_u32()? as usize;
            let mut items = Vec::with_capacity(len.min(1024));
            for _ in 0..len {
                items.push(read_value(reader, strings)?);
            }
            SnapExecFrame::Forall {
                items,
                stride: reader.var_u32()?,
                next: reader.var_u32()?,
                proc: reader.var_u32()?,
            }
        }
        3 => SnapExecFrame::For {
            current: f32::from_bits(reader.u32()?),
            step: f32::from_bits(reader.u32()?),
            limit: f32::from_bits(reader.u32()?),
            proc: reader.var_u32()?,
        },
        4 => SnapExecFrame::Stopped,
        tag => {
            return Err(CheckpointError(format!(
                "unknown page snapshot frame tag {tag}"
            )))
        }
    })
}

fn read_undo(reader: &mut CpReader<'_>, strings: &[String]) -> Result<SnapUndo, CheckpointError> {
    Ok(match reader.u8()? {
        0 => {
            let dict = reader.var_u32()?;
            let key = read_string(reader, strings)?;
            let old = if reader.u8()? != 0 {
                Some(read_value(reader, strings)?)
            } else {
                None
            };
            SnapUndo::Dict { dict, key, old }
        }
        1 => SnapUndo::Array {
            array: reader.var_u32()?,
            index: reader.var_u32()? as usize,
            old: read_value(reader, strings)?,
        },
        2 => SnapUndo::String {
            string: reader.var_u32()?,
            index: reader.var_u32()? as usize,
            old: reader.u8()?,
        },
        tag => {
            return Err(CheckpointError(format!(
                "unknown page snapshot undo tag {tag}"
            )))
        }
    })
}

enum Shell {
    String(Arc<RefCell<Vec<u8>>>),
    Array(Arc<RefCell<Vec<Value>>>),
    Dict(PsDict),
}

fn shell_array(shells: &[Shell], id: u32) -> Result<Arc<RefCell<Vec<Value>>>, CheckpointError> {
    match shells.get(id as usize) {
        Some(Shell::Array(array)) => Ok(Arc::clone(array)),
        _ => Err(CheckpointError(
            "snapshot array reference out of range".to_string(),
        )),
    }
}

fn shell_dict(shells: &[Shell], id: u32) -> Result<PsDict, CheckpointError> {
    match shells.get(id as usize) {
        Some(Shell::Dict(dict)) => Ok(dict.clone()),
        _ => Err(CheckpointError(
            "snapshot dictionary reference out of range".to_string(),
        )),
    }
}

fn shell_string(shells: &[Shell], id: u32) -> Result<Arc<RefCell<Vec<u8>>>, CheckpointError> {
    match shells.get(id as usize) {
        Some(Shell::String(bytes)) => Ok(Arc::clone(bytes)),
        _ => Err(CheckpointError(
            "snapshot string reference out of range".to_string(),
        )),
    }
}

fn materialize_value(
    value: &SnapValue,
    _strings: &[String],
    shells: &[Shell],
) -> Result<Value, CheckpointError> {
    Ok(match value {
        SnapValue::Number(number) => Value::Number(*number),
        SnapValue::Bool(value) => Value::Bool(*value),
        SnapValue::Name(name) => Value::Name(Arc::from(name.as_str())),
        SnapValue::StringRef(id) => Value::String(shell_string(shells, *id)?),
        SnapValue::Exec(proc) => Value::Exec(*proc),
        SnapValue::ArrayRef(id) => Value::Array(shell_array(shells, *id)?),
        SnapValue::DictRef(id) => Value::Dict(shell_dict(shells, *id)?),
        SnapValue::Mark => Value::Mark,
        SnapValue::Save(id) => Value::Save(*id),
        SnapValue::Null => Value::Null,
    })
}

fn materialize_exec(
    frame: &SnapExecFrame,
    strings: &[String],
    shells: &[Shell],
) -> Result<ExecFrame, CheckpointError> {
    Ok(match frame {
        SnapExecFrame::Proc {
            proc,
            pc,
            remaining,
        } => ExecFrame::Proc {
            proc: *proc,
            pc: *pc,
            remaining: *remaining,
        },
        SnapExecFrame::Loop { proc, pc } => ExecFrame::Loop {
            proc: *proc,
            pc: *pc,
        },
        SnapExecFrame::Forall {
            items,
            stride,
            next,
            proc,
        } => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(materialize_value(item, strings, shells)?);
            }
            ExecFrame::Forall {
                items: Arc::new(values),
                stride: *stride,
                next: *next,
                proc: *proc,
            }
        }
        SnapExecFrame::For {
            current,
            step,
            limit,
            proc,
        } => ExecFrame::For {
            current: *current,
            step: *step,
            limit: *limit,
            proc: *proc,
        },
        SnapExecFrame::Stopped => ExecFrame::Stopped,
    })
}

fn materialize_undo(
    undo: &SnapUndo,
    strings: &[String],
    shells: &[Shell],
) -> Result<Undo, CheckpointError> {
    Ok(match undo {
        SnapUndo::Dict { dict, key, old } => Undo::Dict {
            dict: shell_dict(shells, *dict)?,
            key: key.clone(),
            old: match old {
                Some(value) => Some(materialize_value(value, strings, shells)?),
                None => None,
            },
        },
        SnapUndo::Array { array, index, old } => Undo::Array {
            array: shell_array(shells, *array)?,
            index: *index,
            old: materialize_value(old, strings, shells)?,
        },
        SnapUndo::String { string, index, old } => Undo::String {
            bytes: shell_string(shells, *string)?,
            index: *index,
            old: *old,
        },
    })
}

impl<G: Clone + CheckpointHostCodec> Vm<G> {
    /// Captures a compact page snapshot of the current execution state.
    ///
    /// Call this when [`run`](Self::run) returned
    /// [`RunOutcome::PageBoundary`](super::RunOutcome::PageBoundary) (after a
    /// `showpage`).  The snapshot stores the program digest instead of the
    /// program IR, the fixed context register bank, and a deduplicated object
    /// graph of stacks/dictionaries/save state; rendered output is derived
    /// state and is never part of it.
    pub fn page_snapshot(&self) -> Result<PageSnapshot, CheckpointError> {
        let digest = self
            .program_digest
            .unwrap_or_else(|| program_digest(&self.program));
        let mut capture = Capture::default();
        let mut operands = Vec::with_capacity(self.operands.len());
        for value in &self.operands {
            operands.push(capture.capture_value(value)?);
        }
        let mut exec = Vec::with_capacity(self.exec.len());
        for frame in &self.exec {
            exec.push(capture.capture_exec(frame)?);
        }
        let mut dicts = Vec::with_capacity(self.dicts.len());
        for dict in &self.dicts {
            dicts.push(capture.capture_dict(dict)?);
        }
        let mut saves = Vec::with_capacity(self.saves.len());
        for frame in &self.saves {
            saves.push(capture.capture_save(frame)?);
        }
        let mut host_bytes = Vec::new();
        self.host.encode_checkpoint(&mut host_bytes)?;
        let mut gstate_bytes = Vec::with_capacity(self.gstates.len());
        for state in &self.gstates {
            let mut bytes = Vec::new();
            state.encode_checkpoint(&mut bytes)?;
            gstate_bytes.push(bytes);
        }

        // Encode the body first so every name/key interned while encoding
        // lands in the string table written before it.
        let mut strings = StringPool::default();
        let mut body = Vec::new();
        put_var_len(&mut body, capture.objects.len())?;
        for object in &capture.objects {
            match object {
                SnapObject::String(bytes) => {
                    body.push(0);
                    put_var_len(&mut body, bytes.len())?;
                    body.extend_from_slice(bytes);
                }
                SnapObject::Array(values) => {
                    body.push(1);
                    put_var_len(&mut body, values.len())?;
                    for value in values {
                        put_value(&mut body, value, &mut strings)?;
                    }
                }
                SnapObject::Dict(entries, capacity) => {
                    body.push(2);
                    put_var_len(&mut body, entries.len())?;
                    put_var_len(&mut body, *capacity)?;
                    for (key, value) in entries {
                        put_var_u32(&mut body, strings.intern(key)?);
                        put_value(&mut body, value, &mut strings)?;
                    }
                }
            }
        }
        put_var_len(&mut body, operands.len())?;
        for value in &operands {
            put_value(&mut body, value, &mut strings)?;
        }
        put_var_len(&mut body, exec.len())?;
        for frame in &exec {
            put_exec(&mut body, frame, &mut strings)?;
        }
        put_var_len(&mut body, dicts.len())?;
        for id in &dicts {
            put_var_u32(&mut body, *id);
        }
        put_var_len(&mut body, saves.len())?;
        for frame in &saves {
            put_var_u32(&mut body, frame.id);
            put_var_len(&mut body, frame.dicts.len())?;
            for id in &frame.dicts {
                put_var_u32(&mut body, *id);
            }
            put_file_table(&frame.files, &mut body)?;
            put_var_len(&mut body, frame.undo.len())?;
            for undo in &frame.undo {
                put_undo(&mut body, undo, &mut strings)?;
            }
        }
        put_host(&mut body, &host_bytes)?;
        put_var_len(&mut body, gstate_bytes.len())?;
        for bytes in &gstate_bytes {
            put_host(&mut body, bytes)?;
        }
        put_var_len(&mut body, self.numeric_gstates.len())?;
        for state in &self.numeric_gstates {
            state.context.encode(&mut body);
            state.host_registers.encode(&mut body);
            put_var_u64(&mut body, state.device_flags);
        }
        put_var_len(&mut body, self.fonts.len())?;
        for (id, metrics) in &self.fonts {
            put_var_u32(&mut body, *id);
            put_u32(&mut body, metrics.default_width.to_bits());
            body.push(metrics.encoded_code_bytes());
            put_var_len(&mut body, metrics.widths.len())?;
            for width in &metrics.widths {
                put_u32(&mut body, width.to_bits());
            }
            put_font_metrics_extra(metrics, &mut body)?;
        }
        put_var_len(&mut body, self.images.len())?;
        for (id, image) in &self.images {
            put_var_u32(&mut body, *id);
            put_snapshot_image(image, &mut body)?;
        }
        put_var_len(&mut body, self.shadings.len())?;
        for (id, shading) in &self.shadings {
            put_var_u32(&mut body, *id);
            put_shading(shading, &mut body)?;
        }
        put_snapshot_patterns(&self.patterns, &mut body)?;
        put_snapshot_soft_masks(&self.soft_masks, &mut body)?;
        put_file_table(self.file_table(), &mut body)?;

        let mut out = Vec::new();
        out.extend_from_slice(SNAPSHOT_MAGIC);
        out.push(SNAPSHOT_VERSION);
        out.push(self.mode as u8);
        out.extend_from_slice(&digest);
        put_var_u32(&mut out, self.pages_emitted);
        put_var_u32(&mut out, self.next_save);
        put_var_u64(&mut out, self.step_limit);
        self.context.encode(&mut out);
        self.host_registers.encode(&mut out);
        put_var_u64(&mut out, self.device_flags);
        put_var_u32(
            &mut out,
            u32::try_from(self.host_commands.len())
                .map_err(|_| CheckpointError("too many host commands".to_string()))?,
        );
        for command in &self.host_commands {
            put_var_u32(&mut out, u32::from(command.opcode));
            for arg in command.args {
                put_u32(&mut out, arg.to_bits());
            }
        }
        put_var_len(&mut out, strings.values.len())?;
        for value in &strings.values {
            put_var_len(&mut out, value.len())?;
            out.extend_from_slice(value);
        }
        out.extend_from_slice(&body);
        PageSnapshot::from_bytes(out)
    }

    /// Restores a page snapshot.  `program` must be the exact compiled IR the
    /// snapshot was taken from (its digest is checked).  Debug counters,
    /// breakpoints and tracing are reset; the rendering context, stacks,
    /// dictionaries, save chain and page number are restored.
    pub fn restore_page_snapshot(
        &mut self,
        snapshot: &PageSnapshot,
        program: Arc<PsProgram>,
    ) -> Result<(), CheckpointError> {
        let digest = program_digest(&program);
        if snapshot.program_digest() != digest {
            return Err(CheckpointError(
                "page snapshot belongs to a different program".to_string(),
            ));
        }
        let decoded = decode_snapshot::<G>(snapshot.as_bytes(), &program)?;
        self.mode = decoded.mode;
        self.program = program;
        self.program_digest = Some(digest);
        self.operands = decoded.operands;
        self.exec = decoded.exec;
        self.dicts = decoded.dicts;
        self.dict_bindings = self.dicts.iter().map(PsDict::len).sum();
        self.saves = decoded.saves;
        self.next_save = decoded.next_save;
        self.host = decoded.host;
        self.gstates = decoded.gstates;
        self.context = decoded.context;
        self.host_registers = decoded.host_registers;
        self.device_flags = decoded.device_flags;
        self.numeric_gstates = decoded.numeric_gstates;
        self.host_commands = decoded.host_commands;
        self.fonts = decoded.fonts;
        self.images = decoded.images;
        self.shadings = decoded.shadings;
        self.patterns = decoded.patterns;
        self.soft_masks = decoded.soft_masks;
        self.set_file_table(decoded.files);
        self.pages_emitted = decoded.pages_emitted;
        self.step_limit = decoded.step_limit;
        self.debug_enabled = false;
        self.sample_period = 0;
        self.breakpoints.clear();
        self.skip_breakpoint = None;
        self.debug = Default::default();
        Ok(())
    }
}

struct Decoded<G> {
    mode: VmMode,
    operands: Vec<Value>,
    exec: Vec<ExecFrame>,
    dicts: Vec<PsDict>,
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
    files: FileTable,
    pages_emitted: u32,
    step_limit: u64,
}

fn decode_snapshot<G: CheckpointHostCodec>(
    bytes: &[u8],
    program: &PsProgram,
) -> Result<Decoded<G>, CheckpointError> {
    let _ = program;
    let mut reader = CpReader { bytes, pos: 0 };
    if reader.take(4)? != SNAPSHOT_MAGIC {
        return Err(CheckpointError("bad page snapshot magic".to_string()));
    }
    let version = reader.u8()?;
    if version != SNAPSHOT_VERSION {
        return Err(CheckpointError(
            "unsupported page snapshot version".to_string(),
        ));
    }
    let mode = match reader.u8()? {
        0 => VmMode::PostScript,
        1 => VmMode::Type4,
        other => {
            return Err(CheckpointError(format!(
                "unknown page snapshot mode {other}"
            )))
        }
    };
    let digest = reader.take(32)?;
    if digest != program_digest(program) {
        return Err(CheckpointError(
            "page snapshot belongs to a different program".to_string(),
        ));
    }
    let pages_emitted = reader.var_u32()?;
    let next_save = reader.var_u32()?;
    let step_limit = reader.var_u64()?;
    let context = ContextRegisters::decode(&mut reader)?;
    let host_registers = HostRegisters::decode(&mut reader)?;
    let device_flags = reader.var_u64()?;
    let host_command_count = reader.var_u32()? as usize;
    let mut host_commands = Vec::with_capacity(host_command_count.min(1024));
    for _ in 0..host_command_count {
        let opcode = u16::try_from(reader.var_u32()?)
            .map_err(|_| CheckpointError("host command opcode overflow".to_string()))?;
        let mut args = [0.0; HOST_COMMAND_ARGS];
        for slot in &mut args {
            *slot = f32::from_bits(reader.u32()?);
        }
        host_commands.push(HostCommand::from_raw(opcode, args));
    }

    let string_count = reader.var_u32()? as usize;
    if string_count > bytes.len() {
        return Err(CheckpointError(
            "page snapshot string table is invalid".to_string(),
        ));
    }
    let mut strings = Vec::with_capacity(string_count);
    for _ in 0..string_count {
        let raw = read_bytes(&mut reader)?;
        let value = String::from_utf8(raw)
            .map_err(|_| CheckpointError("page snapshot string is not UTF-8".to_string()))?;
        strings.push(value);
    }

    let object_count = reader.var_u32()? as usize;
    if object_count > bytes.len() {
        return Err(CheckpointError(
            "page snapshot object table is invalid".to_string(),
        ));
    }
    let mut raw_objects = Vec::with_capacity(object_count);
    for _ in 0..object_count {
        raw_objects.push(match reader.u8()? {
            0 => SnapObject::String(read_bytes(&mut reader)?),
            1 => {
                let len = reader.var_u32()? as usize;
                if len > bytes.len() {
                    return Err(CheckpointError(
                        "page snapshot array is invalid".to_string(),
                    ));
                }
                let mut values = Vec::with_capacity(len);
                for _ in 0..len {
                    values.push(read_value(&mut reader, &strings)?);
                }
                SnapObject::Array(values)
            }
            2 => {
                let len = reader.var_u32()? as usize;
                if len > bytes.len() {
                    return Err(CheckpointError("page snapshot dict is invalid".to_string()));
                }
                let capacity = reader.var_len()?;
                let mut entries = Vec::with_capacity(len);
                for _ in 0..len {
                    let key = read_string(&mut reader, &strings)?;
                    let value = read_value(&mut reader, &strings)?;
                    entries.push((key, value));
                }
                SnapObject::Dict(entries, capacity)
            }
            tag => {
                return Err(CheckpointError(format!(
                    "unknown page snapshot object tag {tag}"
                )))
            }
        });
    }

    for object in &raw_objects {
        validate_snap_object(object, program)?;
    }

    let mut shells = Vec::with_capacity(raw_objects.len());
    for object in &raw_objects {
        shells.push(match object {
            SnapObject::String(bytes) => Shell::String(Arc::new(RefCell::new(bytes.clone()))),
            SnapObject::Array(_) => Shell::Array(Arc::new(RefCell::new(Vec::new()))),
            SnapObject::Dict(_, capacity) => Shell::Dict(PsDict::with_capacity(*capacity)),
        });
    }
    for (index, object) in raw_objects.iter().enumerate() {
        match object {
            SnapObject::Array(values) => {
                let Shell::Array(shell) = &shells[index] else {
                    unreachable!()
                };
                let mut materialized = Vec::with_capacity(values.len());
                for value in values {
                    materialized.push(materialize_value(value, &strings, &shells)?);
                }
                *shell.borrow_mut() = materialized;
            }
            SnapObject::Dict(entries, _) => {
                let Shell::Dict(shell) = &shells[index] else {
                    unreachable!()
                };
                let mut map = shell.0.borrow_mut();
                for (key, value) in entries {
                    map.insert(key.clone(), materialize_value(value, &strings, &shells)?);
                }
            }
            SnapObject::String(_) => {}
        }
    }

    let operand_count = reader.var_u32()? as usize;
    if operand_count > bytes.len() {
        return Err(CheckpointError(
            "page snapshot stack is invalid".to_string(),
        ));
    }
    let mut operands = Vec::with_capacity(operand_count);
    for _ in 0..operand_count {
        let value = read_value(&mut reader, &strings)?;
        validate_snap_value(&value, program)?;
        operands.push(materialize_value(&value, &strings, &shells)?);
    }
    let exec_count = reader.var_u32()? as usize;
    if exec_count > bytes.len() {
        return Err(CheckpointError(
            "page snapshot frames are invalid".to_string(),
        ));
    }
    let mut exec = Vec::with_capacity(exec_count);
    for _ in 0..exec_count {
        let frame = read_exec(&mut reader, &strings)?;
        validate_snap_exec(&frame, program)?;
        exec.push(materialize_exec(&frame, &strings, &shells)?);
    }
    let dict_count = reader.var_u32()? as usize;
    if dict_count > bytes.len() {
        return Err(CheckpointError(
            "page snapshot dictionaries are invalid".to_string(),
        ));
    }
    let mut dicts = Vec::with_capacity(dict_count);
    for _ in 0..dict_count {
        dicts.push(shell_dict(&shells, reader.var_u32()?)?);
    }
    let save_count = reader.var_u32()? as usize;
    if save_count > bytes.len() {
        return Err(CheckpointError(
            "page snapshot saves are invalid".to_string(),
        ));
    }
    let mut saves = Vec::with_capacity(save_count);
    for _ in 0..save_count {
        let id = reader.var_u32()?;
        let dict_count = reader.var_u32()? as usize;
        if dict_count > bytes.len() {
            return Err(CheckpointError(
                "page snapshot save dicts are invalid".to_string(),
            ));
        }
        let mut save_dicts = Vec::with_capacity(dict_count);
        for _ in 0..dict_count {
            save_dicts.push(shell_dict(&shells, reader.var_u32()?)?);
        }
        let save_files = get_file_table(&mut reader)?;
        let undo_count = reader.var_u32()? as usize;
        if undo_count > bytes.len() {
            return Err(CheckpointError(
                "page snapshot undo list is invalid".to_string(),
            ));
        }
        let mut undo = Vec::with_capacity(undo_count);
        for _ in 0..undo_count {
            let raw = read_undo(&mut reader, &strings)?;
            validate_snap_undo(&raw, program)?;
            undo.push(materialize_undo(&raw, &strings, &shells)?);
        }
        saves.push(SaveFrame {
            id,
            dicts: save_dicts,
            files: save_files,
            undo,
        });
    }

    let host = G::decode_checkpoint(&read_bytes(&mut reader)?)?;
    let gstate_count = reader.var_u32()? as usize;
    if gstate_count > bytes.len() {
        return Err(CheckpointError(
            "page snapshot gstates are invalid".to_string(),
        ));
    }
    let mut gstates = Vec::with_capacity(gstate_count);
    for _ in 0..gstate_count {
        let state_bytes = read_bytes(&mut reader)?;
        gstates.push(G::decode_checkpoint(&state_bytes)?);
    }
    let numeric_gstate_count = reader.var_u32()? as usize;
    if numeric_gstate_count > bytes.len() {
        return Err(CheckpointError(
            "page snapshot numeric gstates are invalid".to_string(),
        ));
    }
    let mut numeric_gstates = Vec::with_capacity(numeric_gstate_count);
    for _ in 0..numeric_gstate_count {
        let context = ContextRegisters::decode(&mut reader)?;
        let host_registers = HostRegisters::decode(&mut reader)?;
        let device_flags = reader.var_u64()?;
        numeric_gstates.push(NumericGState {
            context,
            host_registers,
            device_flags,
        });
    }
    let font_count = reader.var_u32()? as usize;
    if font_count > bytes.len() {
        return Err(CheckpointError(
            "page snapshot font table is invalid".to_string(),
        ));
    }
    let mut fonts = Vec::with_capacity(font_count);
    for _ in 0..font_count {
        let id = reader.var_u32()?;
        let default_width = f32::from_bits(reader.u32()?);
        let code_bytes = reader.u8()?;
        let width_count = reader.var_u32()? as usize;
        if width_count > bytes.len() {
            return Err(CheckpointError(
                "page snapshot font widths are invalid".to_string(),
            ));
        }
        let mut widths = Vec::with_capacity(width_count);
        for _ in 0..width_count {
            widths.push(f32::from_bits(reader.u32()?));
        }
        let mut metrics = FontMetrics::from_encoded_code_bytes(widths, default_width, code_bytes);
        get_font_metrics_extra(&mut metrics, &mut reader)?;
        fonts.push((id, metrics));
    }
    let image_count = reader.var_u32()? as usize;
    if image_count > bytes.len() {
        return Err(CheckpointError(
            "page snapshot image table is invalid".to_string(),
        ));
    }
    let mut images = Vec::with_capacity(image_count.min(1024));
    for _ in 0..image_count {
        let id = reader.var_u32()?;
        images.push((id, get_snapshot_image(&mut reader)?));
    }
    let shading_count = reader.var_u32()? as usize;
    if shading_count > bytes.len() {
        return Err(CheckpointError(
            "page snapshot shading table is invalid".to_string(),
        ));
    }
    let mut shadings = Vec::with_capacity(shading_count.min(1024));
    for _ in 0..shading_count {
        let id = reader.var_u32()?;
        shadings.push((id, get_shading(&mut reader)?));
    }
    let patterns = get_snapshot_patterns(&mut reader, bytes.len(), "page snapshot")?;
    let soft_masks = get_snapshot_soft_masks(&mut reader, bytes.len(), "page snapshot")?;
    let files = get_file_table(&mut reader)?;
    if reader.pos != bytes.len() {
        return Err(CheckpointError(
            "trailing bytes in page snapshot".to_string(),
        ));
    }
    Ok(Decoded {
        mode,
        operands,
        exec,
        dicts,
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
        files,
        pages_emitted,
        step_limit,
    })
}

const CONTENT_MAGIC: &[u8; 4] = b"PSPC";
const CONTENT_VERSION: u8 = 20;

/// Serializable page content for either execution target.
///
/// Unlike [`PageSnapshot`] (which is a compact VM resume point that omits the
/// program IR), a `PageContent` embeds the shared [`PsProgram`] IR, the page
/// context register bank, and the target-specific payload:
///
/// * `Vm`: a compact `PSPS` [`PageSnapshot`] (stacks/dicts/saves/host state);
/// * `Jit`: [`JitPageState`] (arity, memory mode and optional compiled wasm).
///
/// This is the reader-facing content/snapshot unit: one serialized blob can be
/// cached per page/side and restored by the VM or JIT target without keeping
/// the program IR separately.
#[derive(Clone, Debug, PartialEq)]
pub struct PageContent {
    target: PageTarget,
    mode: VmMode,
    program: Arc<PsProgram>,
    context: ContextRegisters,
    host_registers: HostRegisters,
    device_flags: u64,
    fonts: Vec<(u32, FontMetrics)>,
    images: Vec<(u32, ImageSpec)>,
    shadings: Vec<(u32, VmShading)>,
    patterns: Vec<(u32, VmPattern)>,
    soft_masks: Vec<(u32, VmSoftMask)>,
    files: FileTable,
    vm_snapshot: Option<PageSnapshot>,
    jit: Option<JitPageState>,
}

impl PageContent {
    /// Captures the current VM state plus its program IR and context bank.
    pub fn from_vm<G: Clone + CheckpointHostCodec>(vm: &Vm<G>) -> Result<Self, CheckpointError> {
        let snapshot = vm.page_snapshot()?;
        Ok(Self {
            target: PageTarget::Vm,
            mode: vm.mode,
            program: Arc::clone(&vm.program),
            context: vm.context.clone(),
            host_registers: vm.host_registers.clone(),
            device_flags: vm.device_flags,
            fonts: vm.fonts.clone(),
            images: vm.images.clone(),
            shadings: vm.shadings().to_vec(),
            patterns: vm.patterns().to_vec(),
            soft_masks: vm.soft_masks().to_vec(),
            files: vm.file_table().clone(),
            vm_snapshot: Some(snapshot),
            jit: None,
        })
    }

    /// Minimal VM page content: only the page program IR and the context
    /// register bank, with no operand/execution/dictionary/save snapshot.
    /// Use this when the page PS is self-contained and starts from a fresh
    /// VM; restoring it resets the VM and pushes the program entry.
    pub fn from_vm_minimal<G: Clone>(vm: &Vm<G>) -> Self {
        Self {
            target: PageTarget::Vm,
            mode: vm.mode,
            program: Arc::clone(&vm.program),
            context: vm.context.clone(),
            host_registers: vm.host_registers.clone(),
            device_flags: vm.device_flags,
            fonts: vm.fonts.clone(),
            images: vm.images.clone(),
            shadings: vm.shadings().to_vec(),
            patterns: vm.patterns().to_vec(),
            soft_masks: vm.soft_masks().to_vec(),
            files: vm.file_table().clone(),
            vm_snapshot: None,
            jit: None,
        }
    }

    /// Builds a minimal VM page content from an already compiled page program.
    pub fn from_page_program(
        program: Arc<PsProgram>,
        context: ContextRegisters,
        mode: VmMode,
    ) -> Self {
        Self {
            target: PageTarget::Vm,
            mode,
            program,
            context,
            host_registers: HostRegisters::default(),
            device_flags: 0,
            fonts: Vec::new(),
            images: Vec::new(),
            shadings: Vec::new(),
            patterns: Vec::new(),
            soft_masks: Vec::new(),
            files: FileTable::new(),
            vm_snapshot: None,
            jit: None,
        }
    }

    /// Compiles one page's PostScript and builds minimal VM page content.
    ///
    /// The page program is parsed/compiled on its own (optionally optimized),
    /// so the serialized content does not embed a document-wide IR.  This is
    /// the default "context + page PS" page-jump form.
    pub fn from_page_source(
        source: &str,
        context: ContextRegisters,
        mode: VmMode,
    ) -> Result<Self, CheckpointError> {
        let tokens = super::parse_ps_program(source)
            .map_err(|error| CheckpointError(format!("page PostScript parse: {error}")))?;
        let program = Arc::new(crate::ps_ir::compile_tokens(&tokens).optimize());
        Ok(Self::from_page_program(program, context, mode))
    }

    /// Compiles one page's PostScript with source spans (debug/JS bridge).
    pub fn from_page_source_spanned(
        source: &str,
        context: ContextRegisters,
        mode: VmMode,
    ) -> Result<Self, CheckpointError> {
        let (tokens, spans) = super::parse_ps_program_spanned(source)
            .map_err(|error| CheckpointError(format!("page PostScript parse: {error}")))?;
        let program =
            Arc::new(crate::ps_ir::compile_tokens_with_spans(&tokens, Some(&spans)).optimize());
        Ok(Self::from_page_program(program, context, mode))
    }

    /// Lowers a PDF content stream's path/state subset and builds minimal VM
    /// page content.  Unsupported operators return an error so the caller can
    /// keep the legacy interpreter for that page.
    pub fn from_pdf_content(
        data: &[u8],
        context: ContextRegisters,
        mode: VmMode,
    ) -> Result<Self, CheckpointError> {
        let program = super::compile_pdf_content(data, mode)
            .map_err(|error| CheckpointError(format!("pdf content lowering: {error}")))?;
        Ok(Self::from_page_program(program, context, mode))
    }

    /// Lowers a PDF content stream with host-resolved fonts and builds minimal
    /// VM page content carrying the font table.
    pub fn from_pdf_content_with_fonts<F>(
        data: &[u8],
        context: ContextRegisters,
        mode: VmMode,
        font_for: F,
    ) -> Result<Self, CheckpointError>
    where
        F: Fn(&str) -> Option<(u32, FontMetrics)>,
    {
        let (program, fonts) = super::compile_pdf_content_with_fonts(data, mode, font_for)
            .map_err(|error| CheckpointError(format!("pdf content lowering: {error}")))?;
        Ok(Self::from_page_program(program, context, mode).with_fonts(fonts))
    }

    /// Builds a JIT-target page content from a shared program and JIT state.
    pub fn from_jit(
        program: Arc<PsProgram>,
        context: ContextRegisters,
        state: JitPageState,
    ) -> Self {
        Self::from_jit_with_mode(program, context, state, VmMode::Type4)
    }

    /// Builds JIT-target page content with an explicit emit/host-command mode.
    /// The mode is part of the `PSPC` header, so serialized content and lazy
    /// recompilation from the embedded IR preserve the page protocol.
    pub fn from_jit_with_mode(
        program: Arc<PsProgram>,
        context: ContextRegisters,
        state: JitPageState,
        mode: VmMode,
    ) -> Self {
        Self {
            target: PageTarget::Jit,
            mode,
            program,
            context,
            host_registers: HostRegisters::default(),
            device_flags: 0,
            fonts: Vec::new(),
            images: Vec::new(),
            shadings: Vec::new(),
            patterns: Vec::new(),
            soft_masks: Vec::new(),
            files: FileTable::new(),
            vm_snapshot: None,
            jit: Some(state),
        }
    }

    #[must_use]
    pub fn target(&self) -> PageTarget {
        self.target
    }

    #[must_use]
    pub fn mode(&self) -> VmMode {
        self.mode
    }

    /// True when this content carries only the page program + context (no VM
    /// resume snapshot); JIT content is always minimal in this sense.
    #[must_use]
    pub fn is_minimal(&self) -> bool {
        self.vm_snapshot.is_none()
    }

    /// Approximate serialized size in bytes (control-plane cache budgeting).
    #[must_use]
    pub fn estimated_bytes(&self) -> usize {
        let program = self.program.encode().map(|bytes| bytes.len()).unwrap_or(0);
        let context = 1 + self.context.iter_set().count() * 4;
        let host = 1 + self.host_registers.iter_set().count() * 4 + 8;
        let payload = match self.target {
            PageTarget::Vm => self
                .vm_snapshot
                .as_ref()
                .map_or(1, |snapshot| 1 + 4 + snapshot.len()),
            PageTarget::Jit => self.jit.as_ref().map_or(0, |state| {
                1 + 1 + 1 + 1 + state.compiled_wasm().map_or(0, |bytes| 4 + bytes.len())
            }),
        };
        let fonts = 4 + self
            .fonts
            .iter()
            .map(|(_, metrics)| {
                4 + 4
                    + 4
                    + metrics.widths.len() * 4
                    + metrics.codespaces.len() * 9
                    + metrics.width_overrides.len() * 8
                    + metrics.vertical_origins.len() * 12
                    + 8
                    + metrics.horizontal_width_overrides.len() * 8
            })
            .sum::<usize>();
        let images = 4 + self
            .images
            .iter()
            .map(|(_, image)| 4 + 4 + 4 + 1 + 4 + image.data.len())
            .sum::<usize>();
        let shadings = 4 + self
            .shadings
            .iter()
            .map(|(_, shading)| {
                let raster = match &shading.kind {
                    super::VmShadingKind::Raster { pixels, .. } => 4 + 4 + 1 + 16 + pixels.len(),
                    _ => 0,
                };
                4 + 1 + 24 + raster + 4 + shading.stops.len() * 20 + 2 + 4 + 4
            })
            .sum::<usize>();
        let patterns = 4 + self
            .patterns
            .iter()
            .map(|(_, pattern)| 4 + pattern.estimated_bytes())
            .sum::<usize>();
        let soft_masks = 4 + self
            .soft_masks
            .iter()
            .map(|(_, mask)| 4 + mask.estimated_bytes())
            .sum::<usize>();
        let files = self.files.estimated_bytes();
        6 + 1
            + 2
            + program
            + context
            + host
            + fonts
            + images
            + shadings
            + patterns
            + soft_masks
            + files
            + payload
    }

    #[must_use]
    pub fn program(&self) -> &Arc<PsProgram> {
        &self.program
    }

    #[must_use]
    pub fn context(&self) -> &ContextRegisters {
        &self.context
    }

    #[must_use]
    pub fn host_registers(&self) -> &HostRegisters {
        &self.host_registers
    }

    #[must_use]
    pub fn device_flags(&self) -> u64 {
        self.device_flags
    }

    /// Replaces the numeric host-register bank/device flags (minimal content
    /// builders can set page rendering state without a full VM snapshot).
    pub fn with_host_context(mut self, host_registers: HostRegisters, device_flags: u64) -> Self {
        self.host_registers = host_registers;
        self.device_flags = device_flags;
        self
    }

    /// Replaces the host font-metrics table carried by minimal content.
    pub fn with_fonts(mut self, fonts: Vec<(u32, FontMetrics)>) -> Self {
        self.fonts = fonts;
        self
    }

    #[must_use]
    pub fn fonts(&self) -> &[(u32, FontMetrics)] {
        &self.fonts
    }

    /// Replaces the host image table carried by page content.
    pub fn with_images(mut self, images: Vec<(u32, ImageSpec)>) -> Self {
        self.images = images;
        self
    }

    #[must_use]
    pub fn images(&self) -> &[(u32, ImageSpec)] {
        &self.images
    }

    pub fn with_shadings(mut self, shadings: Vec<(u32, VmShading)>) -> Self {
        self.shadings = shadings;
        self
    }

    #[must_use]
    pub fn shadings(&self) -> &[(u32, VmShading)] {
        &self.shadings
    }

    pub fn with_patterns(mut self, patterns: Vec<(u32, VmPattern)>) -> Self {
        self.patterns = patterns;
        self
    }

    #[must_use]
    pub fn patterns(&self) -> &[(u32, VmPattern)] {
        &self.patterns
    }

    pub fn with_soft_masks(mut self, soft_masks: Vec<(u32, VmSoftMask)>) -> Self {
        self.soft_masks = soft_masks;
        self
    }

    #[must_use]
    pub fn soft_masks(&self) -> &[(u32, VmSoftMask)] {
        &self.soft_masks
    }

    /// Replaces the sandboxed virtual file table carried by page content.
    pub fn with_file_table(mut self, files: FileTable) -> Self {
        self.files = files;
        self
    }

    /// Returns the sandboxed virtual file table carried by page content.
    #[must_use]
    pub fn file_table(&self) -> &FileTable {
        &self.files
    }

    #[must_use]
    pub fn vm_snapshot(&self) -> Option<&PageSnapshot> {
        self.vm_snapshot.as_ref()
    }

    #[must_use]
    pub fn jit_state(&self) -> Option<&JitPageState> {
        self.jit.as_ref()
    }

    #[must_use]
    pub fn program_digest(&self) -> ProgramDigest {
        self.program.digest()
    }

    /// Serializes the page content (program IR + context + target payload) as
    /// a self-contained `PSPC` v20 byte stream.  Minimal VM content omits the
    /// snapshot payload (one presence byte).
    pub fn encode(&self) -> Result<Vec<u8>, CheckpointError> {
        let mut out = Vec::new();
        out.extend_from_slice(CONTENT_MAGIC);
        out.push(CONTENT_VERSION);
        out.push(self.target as u8);
        out.push(self.mode as u8);
        put_bytes(&mut out, &self.program.encode()?)?;
        self.context.encode(&mut out);
        self.host_registers.encode(&mut out);
        put_var_u64(&mut out, self.device_flags);
        put_var_len(&mut out, self.fonts.len())?;
        for (id, metrics) in &self.fonts {
            put_var_u32(&mut out, *id);
            put_u32(&mut out, metrics.default_width.to_bits());
            out.push(metrics.encoded_code_bytes());
            put_var_len(&mut out, metrics.widths.len())?;
            for width in &metrics.widths {
                put_u32(&mut out, width.to_bits());
            }
            put_font_metrics_extra(metrics, &mut out)?;
        }
        put_var_len(&mut out, self.images.len())?;
        for (id, image) in &self.images {
            put_var_u32(&mut out, *id);
            put_var_u32(&mut out, image.width);
            put_var_u32(&mut out, image.height);
            out.push(image.components);
            out.push(image.filter as u8);
            put_bytes(&mut out, &image.data)?;
            put_image_alpha_mask(image.alpha.as_ref(), &mut out)?;
        }
        put_var_len(&mut out, self.shadings.len())?;
        for (id, shading) in &self.shadings {
            put_var_u32(&mut out, *id);
            put_shading(shading, &mut out)?;
        }
        put_snapshot_patterns(&self.patterns, &mut out)?;
        put_snapshot_soft_masks(&self.soft_masks, &mut out)?;
        put_file_table(&self.files, &mut out)?;
        match self.target {
            PageTarget::Vm => match &self.vm_snapshot {
                Some(snapshot) => {
                    out.push(1);
                    put_bytes(&mut out, snapshot.as_bytes())?;
                }
                None => out.push(0),
            },
            PageTarget::Jit => {
                let state = self.jit.as_ref().ok_or_else(|| {
                    CheckpointError("JIT page content is missing its state".to_string())
                })?;
                put_var_u32(&mut out, state.inputs() as u32);
                put_var_u32(&mut out, state.outputs() as u32);
                out.push(u8::from(state.imported_memory()));
                match state.compiled_wasm() {
                    Some(bytes) => {
                        out.push(1);
                        put_bytes(&mut out, bytes)?;
                    }
                    None => out.push(0),
                }
            }
        }
        Ok(out)
    }

    /// Decodes a `PSPC` v20 page content blob.
    pub fn decode(bytes: &[u8]) -> Result<Self, CheckpointError> {
        let mut reader = CpReader { bytes, pos: 0 };
        if reader.take(4)? != CONTENT_MAGIC {
            return Err(CheckpointError("bad page content magic".to_string()));
        }
        if reader.u8()? != CONTENT_VERSION {
            return Err(CheckpointError(
                "unsupported page content version".to_string(),
            ));
        }
        let target = match reader.u8()? {
            0 => PageTarget::Vm,
            1 => PageTarget::Jit,
            other => {
                return Err(CheckpointError(format!(
                    "unknown page content target {other}"
                )))
            }
        };
        let mode = match reader.u8()? {
            0 => VmMode::PostScript,
            1 => VmMode::Type4,
            other => {
                return Err(CheckpointError(format!(
                    "unknown page content mode {other}"
                )))
            }
        };
        let program = Arc::new(PsProgram::decode(&reader.bytes()?)?);
        let context = ContextRegisters::decode(&mut reader)?;
        let host_registers = HostRegisters::decode(&mut reader)?;
        let device_flags = reader.var_u64()?;
        let font_count = reader.var_u32()? as usize;
        if font_count > bytes.len() {
            return Err(CheckpointError(
                "page content font table is invalid".to_string(),
            ));
        }
        let mut fonts = Vec::with_capacity(font_count);
        for _ in 0..font_count {
            let id = reader.var_u32()?;
            let default_width = f32::from_bits(reader.u32()?);
            let code_bytes = reader.u8()?;
            let width_count = reader.var_u32()? as usize;
            if width_count > bytes.len() {
                return Err(CheckpointError(
                    "page content font widths are invalid".to_string(),
                ));
            }
            let mut widths = Vec::with_capacity(width_count);
            for _ in 0..width_count {
                widths.push(f32::from_bits(reader.u32()?));
            }
            let mut metrics =
                FontMetrics::from_encoded_code_bytes(widths, default_width, code_bytes);
            get_font_metrics_extra(&mut metrics, &mut reader)?;
            fonts.push((id, metrics));
        }
        let image_count = reader.var_u32()? as usize;
        if image_count > bytes.len() {
            return Err(CheckpointError(
                "page content image table is invalid".to_string(),
            ));
        }
        let mut images = Vec::with_capacity(image_count);
        for _ in 0..image_count {
            let id = reader.var_u32()?;
            let width = reader.var_u32()?;
            let height = reader.var_u32()?;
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
        let shading_count = reader.var_u32()? as usize;
        if shading_count > bytes.len() {
            return Err(CheckpointError(
                "page content shading table is invalid".to_string(),
            ));
        }
        let mut shadings = Vec::with_capacity(shading_count.min(1024));
        for _ in 0..shading_count {
            let id = reader.var_u32()?;
            shadings.push((id, get_shading(&mut reader)?));
        }
        let patterns = get_snapshot_patterns(&mut reader, bytes.len(), "page content")?;
        let soft_masks = get_snapshot_soft_masks(&mut reader, bytes.len(), "page content")?;
        let files = get_file_table(&mut reader)?;
        let (vm_snapshot, jit) = match target {
            PageTarget::Vm => {
                let snapshot = if reader.u8()? != 0 {
                    let snapshot = PageSnapshot::from_bytes(reader.bytes()?)?;
                    if snapshot.program_digest() != program.digest() {
                        return Err(CheckpointError(
                            "page content snapshot belongs to a different program".to_string(),
                        ));
                    }
                    Some(snapshot)
                } else {
                    None
                };
                (snapshot, None)
            }
            PageTarget::Jit => {
                let inputs = reader.var_u32()? as usize;
                let outputs = reader.var_u32()? as usize;
                let imported_memory = reader.u8()? != 0;
                let compiled_wasm = if reader.u8()? != 0 {
                    Some(reader.bytes()?)
                } else {
                    None
                };
                let state = JitPageState::new(inputs, outputs, imported_memory, compiled_wasm)?;
                (None, Some(state))
            }
        };
        if reader.pos != bytes.len() {
            return Err(CheckpointError(
                "trailing bytes in page content".to_string(),
            ));
        }
        Ok(Self {
            target,
            mode,
            program,
            context,
            host_registers,
            device_flags,
            fonts,
            images,
            shadings,
            patterns,
            soft_masks,
            files,
            vm_snapshot,
            jit,
        })
    }

    /// Restores this content into a VM (VM target only).  With a snapshot the
    /// compact resume state is digest-checked and restored; minimal content
    /// resets the VM and pushes the embedded page program entry with the
    /// serialized context registers.
    pub fn restore_vm<G: Clone + CheckpointHostCodec>(
        &self,
        vm: &mut Vm<G>,
    ) -> Result<(), CheckpointError> {
        if self.target != PageTarget::Vm {
            return Err(CheckpointError(
                "page content target is not the VM".to_string(),
            ));
        }
        if let Some(snapshot) = &self.vm_snapshot {
            vm.restore_page_snapshot(snapshot, Arc::clone(&self.program))?;
            vm.mode = self.mode;
            vm.context = self.context.clone();
            vm.host_registers = self.host_registers.clone();
            vm.device_flags = self.device_flags;
            if !self.fonts.is_empty() {
                vm.fonts = self.fonts.clone();
            }
            if !self.shadings.is_empty() {
                vm.restore_shadings(self.shadings.clone());
            }
            if !self.patterns.is_empty() {
                vm.restore_patterns(self.patterns.clone());
            }
            if !self.soft_masks.is_empty() {
                vm.restore_soft_masks(self.soft_masks.clone());
            }
            vm.images = self.images.clone();
            vm.set_file_table(self.files.clone());
            return Ok(());
        }
        vm.mode = self.mode;
        vm.reset_for_page();
        vm.context = self.context.clone();
        vm.host_registers = self.host_registers.clone();
        vm.device_flags = self.device_flags;
        vm.fonts = self.fonts.clone();
        vm.images = self.images.clone();
        vm.restore_shadings(self.shadings.clone());
        vm.restore_patterns(self.patterns.clone());
        vm.restore_soft_masks(self.soft_masks.clone());
        vm.set_file_table(self.files.clone());
        vm.reset_transient_page_state();
        vm.push_compiled(Arc::clone(&self.program));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ps_vm::{compile_program, parse_ps_program};

    #[test]
    fn snapshot_validation_rejects_unknown_proc_refs() {
        let tokens = parse_ps_program("1 2 add").expect("parse");
        let program = compile_program(&tokens);
        let entry = program.entry();
        let len = program.proc_info(entry).unwrap().len;
        assert!(validate_proc_ref(&program, entry, Some(len)).is_ok());
        assert!(validate_proc_ref(&program, entry, Some(len + 1)).is_err());
        assert!(validate_proc_ref(&program, entry + 1, None).is_err());
    }
}
