//! Bounded host side of the optional JIT host imports.
//!
//! `env.__torcular_ps_image_decode(scratch, dict_word, out_ptr) -> i32`
//! reads a tagged JIT dictionary from the scratch heap, calls the registered
//! VM-compatible image decoder and writes `[image_id: u32, matrix: [f32; 6]]`
//! to `out_ptr` (28 bytes inside the scratch region).  It returns 1 on
//! success, 0 when no decoder supplied a spec, and a negative value for a
//! malformed request.
//!
//! `env.__torcular_ps_file_op(scratch, op, a, b, out_ptr, out_cap) -> i32`
//! executes one sandboxed [`FileTable`] operation.  `a` and `b` are raw
//! 32-bit JIT stack words (numbers use their f32 bits, tagged values keep
//! their tags).  `out_ptr`/`out_cap` are reserved and must be zero.  Strings
//! are read directly from the validated scratch heap; read operators write
//! into the caller's target string heap slots.  Non-negative results encode
//! success as described by [`JitFileOp`]; negative results are the
//! `HOST_FILE_ERROR_*` codes below.

use std::sync::Arc;

use crate::ps_vm::{
    ContextRegister, FileTable, ImageSpec, PsDict, Value, VmError, MAX_FILE_HANDLE_ID,
};

use super::{
    FILE_HANDLE_KEY_ID, HEAP_BYTES, HEAP_OBJECT_BASE, HEAP_OFFSET, MARK_BITS, PAYLOAD_MASK,
    STATE_BASE_OFFSET, STATE_CONTEXT_OFFSET, TAG_ARRAY, TAG_BASE, TAG_BOOL, TAG_DICT, TAG_MASK,
    TAG_NAME, TAG_NULL, TAG_PROC, TAG_SAVE, TAG_STRING, TAG_TYPE_MASK, TAG_TYPE_SHIFT,
};

pub const HOST_IMAGE_DECODE_IMPORT: &str = "__torcular_ps_image_decode";
pub const HOST_FILE_OP_IMPORT: &str = "__torcular_ps_file_op";
pub const HOST_IMAGE_RESULT_BYTES: u32 = 28;
pub const HOST_IMAGE_RESULT_OK: i32 = 1;
pub const HOST_IMAGE_RESULT_DECLINED: i32 = 0;
pub const HOST_IMAGE_RESULT_PROTOCOL: i32 = -1;

pub const HOST_FILE_ERROR_TYPE: i32 = -1;
pub const HOST_FILE_ERROR_UNDEFINED: i32 = -2;
pub const HOST_FILE_ERROR_ACCESS: i32 = -3;
pub const HOST_FILE_ERROR_RANGE: i32 = -4;
pub const HOST_FILE_ERROR_LIMIT: i32 = -5;
pub const HOST_FILE_ERROR_PROTOCOL: i32 = -6;
pub const HOST_FILE_READ_EOF: i32 = -7;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum JitFileOp {
    File = 0,
    CloseFile = 1,
    Read = 2,
    ReadString = 3,
    ReadLine = 4,
    ReadHexString = 5,
    Write = 6,
    WriteString = 7,
    WriteHexString = 8,
    FlushFile = 9,
    FilePosition = 10,
    SetFilePosition = 11,
    Status = 12,
    CurrentFile = 13,
    DeleteFile = 14,
    RenameFile = 15,
    SaveFileState = 16,
    RestoreFileState = 17,
}

impl JitFileOp {
    pub const fn from_u32(value: u32) -> Option<Self> {
        Some(match value {
            0 => Self::File,
            1 => Self::CloseFile,
            2 => Self::Read,
            3 => Self::ReadString,
            4 => Self::ReadLine,
            5 => Self::ReadHexString,
            6 => Self::Write,
            7 => Self::WriteString,
            8 => Self::WriteHexString,
            9 => Self::FlushFile,
            10 => Self::FilePosition,
            11 => Self::SetFilePosition,
            12 => Self::Status,
            13 => Self::CurrentFile,
            14 => Self::DeleteFile,
            15 => Self::RenameFile,
            16 => Self::SaveFileState,
            17 => Self::RestoreFileState,
            _ => return None,
        })
    }

    pub const fn as_u32(self) -> u32 {
        self as u32
    }

    pub const fn operator_name(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::CloseFile => "closefile",
            Self::Read => "read",
            Self::ReadString => "readstring",
            Self::ReadLine => "readline",
            Self::ReadHexString => "readhexstring",
            Self::Write => "write",
            Self::WriteString => "writestring",
            Self::WriteHexString => "writehexstring",
            Self::FlushFile => "flushfile",
            Self::FilePosition => "fileposition",
            Self::SetFilePosition => "setfileposition",
            Self::Status => "status",
            Self::CurrentFile => "currentfile",
            Self::DeleteFile => "deletefile",
            Self::RenameFile => "renamefile",
            Self::SaveFileState => "savefilestate",
            Self::RestoreFileState => "restorefilestate",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HostError {
    Type,
    Undefined,
    Access,
    Range,
    Limit,
    Protocol,
}

impl HostError {
    fn code(self) -> i32 {
        match self {
            Self::Type => HOST_FILE_ERROR_TYPE,
            Self::Undefined => HOST_FILE_ERROR_UNDEFINED,
            Self::Access => HOST_FILE_ERROR_ACCESS,
            Self::Range => HOST_FILE_ERROR_RANGE,
            Self::Limit => HOST_FILE_ERROR_LIMIT,
            Self::Protocol => HOST_FILE_ERROR_PROTOCOL,
        }
    }

    fn from_vm(error: VmError) -> Self {
        match error {
            VmError::StackUnderflow(_) | VmError::TypeMismatch(_) => Self::Type,
            VmError::UndefinedFilename(_) => Self::Undefined,
            VmError::InvalidAccess(_) => Self::Access,
            VmError::RangeError(_) => Self::Range,
            VmError::LimitExceeded => Self::Limit,
            _ => Self::Protocol,
        }
    }
}

fn read_u32(memory: &[u8], address: usize) -> Option<u32> {
    let bytes = memory.get(address..address.checked_add(4)?)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn write_u32(memory: &mut [u8], address: usize, value: u32) -> Option<()> {
    let bytes = memory.get_mut(address..address.checked_add(4)?)?;
    bytes.copy_from_slice(&value.to_le_bytes());
    Some(())
}

fn write_f32(memory: &mut [u8], address: usize, value: f32) -> Option<()> {
    write_u32(memory, address, value.to_bits())
}

struct HeapView<'a> {
    memory: &'a [u8],
    scratch: u32,
    names: &'a [String],
}

impl<'a> HeapView<'a> {
    fn new(memory: &'a [u8], scratch: u32, names: &'a [String]) -> Result<Self, HostError> {
        let start = (scratch as usize)
            .checked_add(HEAP_OFFSET as usize)
            .ok_or(HostError::Protocol)?;
        let end = start
            .checked_add(HEAP_BYTES as usize)
            .ok_or(HostError::Protocol)?;
        if end > memory.len() {
            return Err(HostError::Protocol);
        }
        Ok(Self {
            memory,
            scratch,
            names,
        })
    }

    fn object_address(&self, rel: u32) -> Result<usize, HostError> {
        if rel < HEAP_OBJECT_BASE || rel >= HEAP_BYTES {
            return Err(HostError::Protocol);
        }
        let address = (self.scratch as usize)
            .checked_add(HEAP_OFFSET as usize)
            .and_then(|base| base.checked_add(rel as usize))
            .ok_or(HostError::Protocol)?;
        if address
            .checked_add(8)
            .is_none_or(|end| end > self.memory.len())
        {
            return Err(HostError::Protocol);
        }
        Ok(address)
    }

    fn u32_at(&self, address: usize) -> Result<u32, HostError> {
        read_u32(self.memory, address).ok_or(HostError::Protocol)
    }

    fn string_bytes(&self, rel: u32, len: u32) -> Result<Vec<u8>, HostError> {
        let address = self.object_address(rel)?;
        if self.u32_at(address)? != super::KIND_STRING {
            return Err(HostError::Protocol);
        }
        let stored_len = self.u32_at(address + 4)?;
        if len > stored_len {
            return Err(HostError::Range);
        }
        let bytes = (len as usize).checked_mul(4).ok_or(HostError::Protocol)?;
        if address
            .checked_add(8)
            .and_then(|start| start.checked_add(bytes))
            .is_none_or(|end| end > self.memory.len())
        {
            return Err(HostError::Protocol);
        }
        let mut out = Vec::with_capacity(len as usize);
        for index in 0..len as usize {
            let slot = self.u32_at(address + 8 + index * 4)?;
            out.push(slot as u8);
        }
        Ok(out)
    }

    fn string_len(&self, word: u32) -> Result<u32, HostError> {
        let (kind, payload) = split_word(word);
        if kind != Some(TAG_STRING) {
            return Err(HostError::Type);
        }
        let address = self.object_address(payload)?;
        if self.u32_at(address)? != super::KIND_STRING {
            return Err(HostError::Protocol);
        }
        self.u32_at(address + 4)
    }

    fn string_word(&self, word: u32) -> Result<Vec<u8>, HostError> {
        let (kind, payload) = split_word(word);
        if kind != Some(TAG_STRING) {
            return Err(HostError::Type);
        }
        let address = self.object_address(payload)?;
        if self.u32_at(address)? != super::KIND_STRING {
            return Err(HostError::Protocol);
        }
        let len = self.u32_at(address + 4)?;
        self.string_bytes(payload, len)
    }

    fn string_write_bounds(&self, word: u32, len: usize) -> Result<usize, HostError> {
        let (kind, payload) = split_word(word);
        if kind != Some(TAG_STRING) {
            return Err(HostError::Type);
        }
        let address = self.object_address(payload)?;
        if self.u32_at(address)? != super::KIND_STRING {
            return Err(HostError::Protocol);
        }
        let stored_len = self.u32_at(address + 4)?;
        if len > stored_len as usize {
            return Err(HostError::Range);
        }
        let end = address
            .checked_add(8)
            .and_then(|start| start.checked_add(len.checked_mul(4)?))
            .ok_or(HostError::Protocol)?;
        if end > self.memory.len() {
            return Err(HostError::Protocol);
        }
        Ok(address)
    }

    fn handle_id(&self, word: u32) -> Result<u32, HostError> {
        let (kind, payload) = split_word(word);
        if kind != Some(TAG_DICT) {
            return Err(HostError::Type);
        }
        let address = self.object_address(payload)?;
        if self.u32_at(address)? != super::KIND_DICT {
            return Err(HostError::Protocol);
        }
        let count = self.u32_at(address + 4)?;
        if count > super::HEAP_BYTES / 12 {
            return Err(HostError::Protocol);
        }
        let mut entry = self.u32_at(address + 8)?;
        let mut seen = 0u32;
        while entry != 0 {
            if seen > count {
                return Err(HostError::Protocol);
            }
            seen += 1;
            let entry_address = self.object_address(entry)?;
            let next = self.u32_at(entry_address)?;
            let key = self.u32_at(entry_address + 4)?;
            let value = self.u32_at(entry_address + 8)?;
            if key == FILE_HANDLE_KEY_ID {
                let number = decode_number_word(value)?;
                if !number.is_finite() || number.fract() != 0.0 {
                    return Err(HostError::Type);
                }
                let number = number as i64;
                if !(1..=i64::from(MAX_FILE_HANDLE_ID)).contains(&number) {
                    return Err(HostError::Type);
                }
                return Ok(number as u32);
            }
            entry = next;
        }
        Err(HostError::Type)
    }

    fn operand_word_kind(&self, word: u32) -> Option<u32> {
        split_word(word).0
    }

    fn decode_word(&self, word: u32, depth: u32) -> Result<Value, HostError> {
        if depth > 32 {
            return Err(HostError::Protocol);
        }
        if word == MARK_BITS {
            return Ok(Value::Mark);
        }
        match split_word(word) {
            (Some(TAG_BOOL), payload) => Ok(Value::Bool(payload == super::BOOL_TRUE_PAYLOAD)),
            (Some(TAG_NAME), payload) => {
                let name = self
                    .names
                    .get(payload as usize)
                    .ok_or(HostError::Protocol)?;
                Ok(Value::Name(Arc::from(name.as_str())))
            }
            (Some(TAG_STRING), payload) => {
                let bytes = self.string_bytes(payload, self.string_len(word)?)?;
                Ok(Value::string(bytes))
            }
            (Some(TAG_ARRAY), payload) => {
                let address = self.object_address(payload)?;
                if self.u32_at(address)? != super::KIND_ARRAY {
                    return Err(HostError::Protocol);
                }
                let len = self.u32_at(address + 4)?;
                let byte_len = (len as usize).checked_mul(4).ok_or(HostError::Protocol)?;
                if address
                    .checked_add(8)
                    .and_then(|start| start.checked_add(byte_len))
                    .is_none_or(|end| end > self.memory.len())
                {
                    return Err(HostError::Protocol);
                }
                let mut values = Vec::with_capacity(len as usize);
                for index in 0..len {
                    let item = self.u32_at(address + 8 + index as usize * 4)?;
                    values.push(self.decode_word(item, depth + 1)?);
                }
                Ok(Value::array(values))
            }
            (Some(TAG_DICT), payload) => {
                let address = self.object_address(payload)?;
                if self.u32_at(address)? != super::KIND_DICT {
                    return Err(HostError::Protocol);
                }
                let count = self.u32_at(address + 4)?;
                if count > super::HEAP_BYTES / 12 {
                    return Err(HostError::Protocol);
                }
                let mut entry = self.u32_at(address + 8)?;
                let mut dict = PsDict::new();
                let mut seen = 0u32;
                while entry != 0 {
                    if seen > count {
                        return Err(HostError::Protocol);
                    }
                    seen += 1;
                    let entry_address = self.object_address(entry)?;
                    let next = self.u32_at(entry_address)?;
                    let key = self.u32_at(entry_address + 4)?;
                    let value = self.u32_at(entry_address + 8)?;
                    let name = self.names.get(key as usize).ok_or(HostError::Protocol)?;
                    dict.insert(name.clone(), self.decode_word(value, depth + 1)?);
                    entry = next;
                }
                Ok(Value::Dict(dict))
            }
            (Some(TAG_NULL), _) => Ok(Value::Null),
            (Some(TAG_SAVE), payload) => Ok(Value::Save(payload)),
            (Some(TAG_PROC), payload) => Ok(Value::Exec(payload)),
            (None, _) => Ok(Value::Number(f32::from_bits(word))),
            (Some(_), _) => Err(HostError::Protocol),
        }
    }
}

fn split_word(word: u32) -> (Option<u32>, u32) {
    if word & TAG_MASK != TAG_BASE {
        return (None, word);
    }
    let kind = (word >> TAG_TYPE_SHIFT) & TAG_TYPE_MASK;
    (Some(kind), word & PAYLOAD_MASK)
}

fn decode_number_word(word: u32) -> Result<f32, HostError> {
    if word & TAG_MASK == TAG_BASE {
        return Err(HostError::Type);
    }
    Ok(f32::from_bits(word))
}

fn scalar_number(word: u32) -> Result<f32, HostError> {
    decode_number_word(word)
}

fn utf8_name(bytes: Vec<u8>) -> Result<String, HostError> {
    String::from_utf8(bytes).map_err(|error| {
        let _ = error.as_bytes();
        HostError::Undefined
    })
}

/// Host-side state backing one compiled module's optional imports.
pub struct PsJitHost {
    files: FileTable,
    file_saves: Vec<Option<FileTable>>,
    images: Vec<(u32, ImageSpec)>,
    names: Vec<String>,
    image_decoder: Option<Arc<dyn Fn(&PsDict) -> Option<ImageSpec>>>,
    next_image_id: u32,
}

impl PsJitHost {
    pub fn new(images: Vec<(u32, ImageSpec)>, names: Vec<String>) -> Self {
        let next_image_id = images
            .iter()
            .map(|(id, _)| id.saturating_add(1))
            .max()
            .unwrap_or(1)
            .max(1);
        Self {
            files: FileTable::new(),
            file_saves: Vec::new(),
            images,
            names,
            image_decoder: None,
            next_image_id,
        }
    }

    pub fn with_file_table(mut self, files: FileTable) -> Self {
        self.files = files;
        self
    }

    pub fn file_table(&self) -> &FileTable {
        &self.files
    }

    pub fn file_table_mut(&mut self) -> &mut FileTable {
        &mut self.files
    }

    pub fn images(&self) -> &[(u32, ImageSpec)] {
        &self.images
    }

    pub fn names(&self) -> &[String] {
        &self.names
    }

    pub fn set_image_decoder(&mut self, decoder: Arc<dyn Fn(&PsDict) -> Option<ImageSpec>>) {
        self.image_decoder = Some(decoder);
    }

    pub fn clear_image_decoder(&mut self) {
        self.image_decoder = None;
    }

    pub fn call_image_decode(
        &mut self,
        memory: &mut [u8],
        scratch: u32,
        dict_word: u32,
        out_ptr: u32,
    ) -> i32 {
        match self.try_image_decode(memory, scratch, dict_word, out_ptr) {
            Ok(HOST_IMAGE_RESULT_OK) => HOST_IMAGE_RESULT_OK,
            Ok(value) => value,
            Err(_) => HOST_IMAGE_RESULT_PROTOCOL,
        }
    }

    fn try_image_decode(
        &mut self,
        memory: &mut [u8],
        scratch: u32,
        dict_word: u32,
        out_ptr: u32,
    ) -> Result<i32, HostError> {
        let region =
            checked_scratch_region(memory.len(), scratch, out_ptr, HOST_IMAGE_RESULT_BYTES)?;
        let (kind, _) = split_word(dict_word);
        if kind != Some(TAG_DICT) {
            return Ok(HOST_IMAGE_RESULT_DECLINED);
        }
        let dict = {
            let view = HeapView::new(memory, scratch, &self.names)?;
            match view.decode_word(dict_word, 0)? {
                Value::Dict(dict) => dict,
                _ => return Ok(HOST_IMAGE_RESULT_DECLINED),
            }
        };
        let Some(decoder) = self.image_decoder.as_ref().cloned() else {
            return Ok(HOST_IMAGE_RESULT_DECLINED);
        };
        let Some(spec) = decoder(&dict) else {
            return Ok(HOST_IMAGE_RESULT_DECLINED);
        };
        let matrix = image_matrix(&dict, memory, scratch)?;
        let image_id = self.next_image_id;
        self.next_image_id = self.next_image_id.checked_add(1).ok_or(HostError::Limit)?;
        self.images.push((image_id, spec));
        write_u32(memory, region, image_id).ok_or(HostError::Protocol)?;
        for (index, value) in matrix.into_iter().enumerate() {
            write_f32(memory, region + 4 + index * 4, value).ok_or(HostError::Protocol)?;
        }
        Ok(HOST_IMAGE_RESULT_OK)
    }

    pub fn call_file_op(
        &mut self,
        memory: &mut [u8],
        scratch: u32,
        op: u32,
        a: u32,
        b: u32,
        out_ptr: u32,
        out_cap: u32,
    ) -> i32 {
        if out_ptr != 0 || out_cap != 0 {
            return HOST_FILE_ERROR_PROTOCOL;
        }
        let Some(op) = JitFileOp::from_u32(op) else {
            return HOST_FILE_ERROR_PROTOCOL;
        };
        match self.try_file_op(memory, scratch, op, a, b) {
            Ok(result) => result,
            Err(error) => error.code(),
        }
    }

    fn try_file_op(
        &mut self,
        memory: &mut [u8],
        scratch: u32,
        op: JitFileOp,
        a: u32,
        b: u32,
    ) -> Result<i32, HostError> {
        match op {
            JitFileOp::File => {
                let (name_bytes, access_bytes) = {
                    let view = HeapView::new(memory, scratch, &[])?;
                    let access = view.string_word(b)?;
                    let name = view.string_word(a)?;
                    (name, access)
                };
                let name = utf8_name(name_bytes)?;
                let access = std::str::from_utf8(&access_bytes).map_err(|_| HostError::Access)?;
                let id = self
                    .files
                    .open_file(&name, access)
                    .map_err(HostError::from_vm)?;
                i32::try_from(id).map_err(|_| HostError::Limit)
            }
            JitFileOp::CloseFile => {
                let id = handle_from(memory, scratch, a)?;
                self.files.close_file(id).map_err(HostError::from_vm)?;
                Ok(0)
            }
            JitFileOp::Read => {
                let id = handle_from(memory, scratch, a)?;
                match self.files.read_byte(id).map_err(HostError::from_vm)? {
                    Some(byte) => Ok(i32::from(byte)),
                    None => Ok(HOST_FILE_READ_EOF),
                }
            }
            JitFileOp::ReadString => {
                let (max_len, target) = read_target(memory, scratch, a, b)?;
                if max_len == 0 {
                    return Err(HostError::Range);
                }
                let id = handle_from(memory, scratch, a)?;
                let bytes = self
                    .files
                    .read_upto(id, max_len as usize)
                    .map_err(HostError::from_vm)?;
                let filled = bytes.len() == max_len as usize;
                write_target(memory, scratch, target, &bytes)?;
                Ok(((bytes.len() as i32) << 1) | i32::from(filled))
            }
            JitFileOp::ReadLine => {
                let (max_len, target) = read_target(memory, scratch, a, b)?;
                if max_len == 0 {
                    return Err(HostError::Range);
                }
                let id = handle_from(memory, scratch, a)?;
                let (line, newline) = self
                    .files
                    .read_line(id, max_len as usize)
                    .map_err(HostError::from_vm)?;
                write_target(memory, scratch, target, &line)?;
                Ok(((line.len() as i32) << 1) | i32::from(newline))
            }
            JitFileOp::ReadHexString => {
                let (max_len, target) = read_target(memory, scratch, a, b)?;
                if max_len == 0 {
                    return Err(HostError::Range);
                }
                let id = handle_from(memory, scratch, a)?;
                let (bytes, filled) = self
                    .files
                    .read_hex(id, max_len as usize)
                    .map_err(HostError::from_vm)?;
                write_target(memory, scratch, target, &bytes)?;
                Ok(((bytes.len() as i32) << 1) | i32::from(filled))
            }
            JitFileOp::Write => {
                let value = scalar_number(b)?;
                let id = handle_from(memory, scratch, a)?;
                let byte = if value.is_finite() {
                    value.trunc() as i64 as u8
                } else {
                    0
                };
                self.files
                    .write_bytes(id, &[byte])
                    .map_err(HostError::from_vm)?;
                Ok(0)
            }
            JitFileOp::WriteString => {
                let bytes = {
                    let view = HeapView::new(memory, scratch, &[])?;
                    view.string_word(b)?
                };
                let id = handle_from(memory, scratch, a)?;
                self.files
                    .write_bytes(id, &bytes)
                    .map_err(HostError::from_vm)?;
                Ok(0)
            }
            JitFileOp::WriteHexString => {
                let bytes = {
                    let view = HeapView::new(memory, scratch, &[])?;
                    view.string_word(b)?
                };
                let id = handle_from(memory, scratch, a)?;
                let digits = b"0123456789abcdef";
                let mut hex = Vec::with_capacity(bytes.len().saturating_mul(2));
                for byte in bytes {
                    hex.push(digits[usize::from(byte >> 4)]);
                    hex.push(digits[usize::from(byte & 0x0f)]);
                }
                self.files
                    .write_bytes(id, &hex)
                    .map_err(HostError::from_vm)?;
                Ok(0)
            }
            JitFileOp::FlushFile => {
                let id = handle_from(memory, scratch, a)?;
                if !self.files.handle_open(id) {
                    return Err(HostError::Access);
                }
                Ok(0)
            }
            JitFileOp::FilePosition => {
                let id = handle_from(memory, scratch, a)?;
                let position = self.files.handle_position(id).map_err(HostError::from_vm)?;
                i32::try_from(position).map_err(|_| HostError::Limit)
            }
            JitFileOp::SetFilePosition => {
                let value = scalar_number(b)?;
                let id = handle_from(memory, scratch, a)?;
                if !value.is_finite() || value < 0.0 {
                    return Err(HostError::Range);
                }
                let position = value.trunc() as usize;
                self.files
                    .set_handle_position(id, position as u64)
                    .map_err(HostError::from_vm)?;
                Ok(0)
            }
            JitFileOp::Status => status_operand(&self.files, memory, scratch, a),
            JitFileOp::CurrentFile => {
                let id = self
                    .files
                    .current_input_handle()
                    .map_err(HostError::from_vm)?;
                i32::try_from(id).map_err(|_| HostError::Limit)
            }
            JitFileOp::DeleteFile => {
                let bytes = {
                    let view = HeapView::new(memory, scratch, &[])?;
                    view.string_word(a)?
                };
                let name = utf8_name(bytes)?;
                self.files.delete_file(&name).map_err(HostError::from_vm)?;
                Ok(0)
            }
            JitFileOp::RenameFile => {
                let new_bytes = {
                    let view = HeapView::new(memory, scratch, &[])?;
                    view.string_word(b)?
                };
                let new = utf8_name(new_bytes)?;
                let old_bytes = {
                    let view = HeapView::new(memory, scratch, &[])?;
                    view.string_word(a)?
                };
                let old = utf8_name(old_bytes)?;
                self.files
                    .rename_file(&old, &new)
                    .map_err(HostError::from_vm)?;
                Ok(0)
            }
            JitFileOp::SaveFileState => {
                let id = a as usize;
                if id == 0 {
                    return Err(HostError::Protocol);
                }
                if self.file_saves.len() <= id {
                    self.file_saves.resize(id + 1, None);
                }
                let snapshot = self.files.clone();
                self.file_saves[id] = Some(snapshot);
                Ok(0)
            }
            JitFileOp::RestoreFileState => {
                let id = a as usize;
                let Some(Some(snapshot)) = self.file_saves.get(id) else {
                    return Err(HostError::Protocol);
                };
                self.files = snapshot.clone();
                self.file_saves.truncate(id + 1);
                Ok(0)
            }
        }
    }
}

fn checked_scratch_region(
    memory_len: usize,
    scratch: u32,
    address: u32,
    len: u32,
) -> Result<usize, HostError> {
    let relative = address.checked_sub(scratch).ok_or(HostError::Protocol)?;
    if relative >= super::SCRATCH_BYTES {
        return Err(HostError::Protocol);
    }
    let start = (scratch as usize)
        .checked_add(relative as usize)
        .ok_or(HostError::Protocol)?;
    let end = start.checked_add(len as usize).ok_or(HostError::Protocol)?;
    if end > memory_len
        || relative
            .checked_add(len)
            .is_none_or(|end| end > super::SCRATCH_BYTES)
    {
        return Err(HostError::Protocol);
    }
    Ok(start)
}

fn handle_from(memory: &[u8], scratch: u32, word: u32) -> Result<u32, HostError> {
    let view = HeapView::new(memory, scratch, &[])?;
    view.handle_id(word)
}

fn read_target(
    memory: &[u8],
    scratch: u32,
    handle_word: u32,
    target_word: u32,
) -> Result<(u32, u32), HostError> {
    let view = HeapView::new(memory, scratch, &[])?;
    let max_len = view.string_len(target_word)?;
    let _ = view.handle_id(handle_word)?;
    Ok((max_len, target_word))
}

fn write_target(
    memory: &mut [u8],
    scratch: u32,
    target_word: u32,
    bytes: &[u8],
) -> Result<(), HostError> {
    let address = {
        let view = HeapView::new(memory, scratch, &[])?;
        view.string_write_bounds(target_word, bytes.len())?
    };
    for (index, byte) in bytes.iter().enumerate() {
        write_u32(memory, address + 8 + index * 4, u32::from(*byte)).ok_or(HostError::Protocol)?;
    }
    Ok(())
}

fn status_operand(
    files: &FileTable,
    memory: &[u8],
    scratch: u32,
    word: u32,
) -> Result<i32, HostError> {
    let view = HeapView::new(memory, scratch, &[])?;
    match view.operand_word_kind(word) {
        Some(TAG_DICT) => {
            let id = view.handle_id(word)?;
            Ok(i32::from(files.handle_open(id)))
        }
        Some(TAG_STRING) => {
            let bytes = view.string_word(word)?;
            let exists = std::str::from_utf8(&bytes)
                .ok()
                .is_some_and(|name| files.file_exists(name));
            Ok(i32::from(exists))
        }
        _ => Err(HostError::Type),
    }
}

fn image_matrix(dict: &PsDict, memory: &[u8], scratch: u32) -> Result<[f32; 6], HostError> {
    if let Some(Value::Array(array)) = dict.get("ImageMatrix") {
        let values: Vec<f32> = array.borrow().iter().filter_map(Value::as_number).collect();
        if let Ok(matrix) = <[f32; 6]>::try_from(values) {
            return Ok(matrix);
        }
    }
    let mut matrix = [0.0f32; 6];
    let base = (scratch as usize)
        .checked_add(STATE_BASE_OFFSET as usize)
        .and_then(|value| value.checked_add(STATE_CONTEXT_OFFSET as usize))
        .ok_or(HostError::Protocol)?;
    for (slot, register) in [
        ContextRegister::MatrixA,
        ContextRegister::MatrixB,
        ContextRegister::MatrixC,
        ContextRegister::MatrixD,
        ContextRegister::MatrixE,
        ContextRegister::MatrixF,
    ]
    .into_iter()
    .enumerate()
    {
        let address = base
            .checked_add(register.index() * 4)
            .ok_or(HostError::Protocol)?;
        let bits = read_u32(memory, address).ok_or(HostError::Protocol)?;
        matrix[slot] = f32::from_bits(bits);
    }
    Ok(matrix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ps_vm::ImageSpec;

    fn spec() -> ImageSpec {
        ImageSpec {
            width: 1,
            height: 1,
            components: 1,
            filter: crate::ps_vm::ImageFilter::Raw,
            data: vec![1],
            alpha: None,
        }
    }

    fn string_object(memory: &mut [u8], rel: u32, bytes: &[u8]) {
        let address = HEAP_OFFSET as usize + rel as usize;
        memory[address..address + 4].copy_from_slice(&super::super::KIND_STRING.to_le_bytes());
        memory[address + 4..address + 8].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
        for (index, byte) in bytes.iter().enumerate() {
            let start = address + 8 + index * 4;
            memory[start..start + 4].copy_from_slice(&u32::from(*byte).to_le_bytes());
        }
    }

    #[test]
    fn image_decode_host_is_bounded_and_allocates_ids() {
        let mut host = PsJitHost::new(vec![(1, spec())], vec![]);
        let mut memory = vec![0u8; HEAP_OFFSET as usize + HEAP_BYTES as usize];
        let out_ptr = HEAP_OFFSET + super::super::H_HOST_IMAGE_RESULT;
        assert_eq!(
            host.call_image_decode(&mut memory, 0, 0, out_ptr),
            HOST_IMAGE_RESULT_DECLINED
        );
        let dict_rel = HEAP_OBJECT_BASE;
        let dict_addr = HEAP_OFFSET as usize + dict_rel as usize;
        memory[dict_addr..dict_addr + 4].copy_from_slice(&super::super::KIND_DICT.to_le_bytes());
        let dict_word = super::super::TAG_DICT_BASE | dict_rel;
        assert_eq!(
            host.call_image_decode(&mut memory, 0, dict_word, out_ptr),
            HOST_IMAGE_RESULT_DECLINED
        );
        host.set_image_decoder(Arc::new(|_| Some(spec())));
        let bad_out = memory.len() as u32;
        assert_eq!(
            host.call_image_decode(&mut memory, 0, dict_word, bad_out),
            HOST_IMAGE_RESULT_PROTOCOL
        );
        assert_eq!(
            host.call_image_decode(&mut memory, 0, dict_word, out_ptr),
            HOST_IMAGE_RESULT_OK
        );
        let id = u32::from_le_bytes(
            memory[out_ptr as usize..out_ptr as usize + 4]
                .try_into()
                .unwrap(),
        );
        assert_eq!(id, 2);
        assert_eq!(host.images().len(), 2);
        assert_eq!(host.images()[1].0, 2);
        host.clear_image_decoder();
        assert_eq!(
            host.call_image_decode(&mut memory, 0, dict_word, out_ptr),
            HOST_IMAGE_RESULT_DECLINED
        );
    }

    #[test]
    fn file_op_host_rejects_malformed_envelopes() {
        let mut host = PsJitHost::new(Vec::new(), Vec::new());
        let mut memory = vec![0u8; HEAP_OFFSET as usize + HEAP_BYTES as usize];
        assert_eq!(
            host.call_file_op(&mut memory, 0, JitFileOp::CurrentFile.as_u32(), 0, 0, 1, 0),
            HOST_FILE_ERROR_PROTOCOL
        );
        assert_eq!(
            host.call_file_op(&mut memory, 0, JitFileOp::CurrentFile.as_u32(), 0, 0, 0, 1),
            HOST_FILE_ERROR_PROTOCOL
        );
        assert_eq!(
            host.call_file_op(&mut memory, 0, 99, 0, 0, 0, 0),
            HOST_FILE_ERROR_PROTOCOL
        );
        assert_eq!(
            host.call_file_op(&mut memory, 0, JitFileOp::CurrentFile.as_u32(), 0, 0, 0, 0),
            1
        );
        assert_eq!(
            host.call_file_op(&mut memory, 0, JitFileOp::FlushFile.as_u32(), 0, 0, 0, 0),
            HOST_FILE_ERROR_TYPE
        );
        let mut short_memory = vec![0u8; 32];
        assert_eq!(
            host.call_file_op(&mut short_memory, 0, JitFileOp::Status.as_u32(), 0, 0, 0, 0),
            HOST_FILE_ERROR_PROTOCOL
        );
    }

    #[test]
    fn file_op_host_roundtrips_virtual_files() {
        let mut host = PsJitHost::new(Vec::new(), Vec::new());
        host.file_table_mut()
            .define_file("m", b"abc", true, true)
            .unwrap();
        let mut memory = vec![0u8; HEAP_OFFSET as usize + HEAP_BYTES as usize];
        let name_rel = HEAP_OBJECT_BASE;
        let name_word = super::super::TAG_STRING_BASE | name_rel;
        string_object(&mut memory, name_rel, b"m");
        let access_rel = name_rel + 12;
        let access_word = super::super::TAG_STRING_BASE | access_rel;
        string_object(&mut memory, access_rel, b"r");
        assert_eq!(
            host.call_file_op(
                &mut memory,
                0,
                JitFileOp::File.as_u32(),
                name_word,
                access_word,
                0,
                0
            ),
            1
        );
        assert_eq!(host.file_table().handle_position(1).unwrap(), 0);
    }
}
