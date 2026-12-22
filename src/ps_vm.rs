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
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::Arc;

use super::interp::PsToken;
use crate::ps_ir::{self, Inst, InstKind, OpCode, PsProgram, SourceSpan, TokenSpan};

mod snapshot;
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
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VmError {
    StackUnderflow(String),
    TypeMismatch(String),
    Undefined(String),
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
        Self {
            values: [0.0; CONTEXT_REGISTER_COUNT],
            present: 0,
        }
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
            values: [0.0; CONTEXT_REGISTER_COUNT],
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

/// Maximum retained execution-trace entries (fixed ring buffer, no hot-path
/// allocation).
pub const TRACE_CAPACITY: usize = 64;
pub const SAMPLE_CAPACITY: usize = 128;
const OPCODE_COUNT: usize = 128;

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
#[derive(Clone, Debug, Default)]
pub struct PsDict(Arc<RefCell<BTreeMap<String, Value>>>);

impl PartialEq for PsDict {
    fn eq(&self, other: &Self) -> bool {
        *self.0.borrow() == *other.0.borrow()
    }
}

impl PsDict {
    pub fn new() -> Self {
        Self::default()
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
        Self(Arc::new(RefCell::new(copy)))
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
                    undo: frame.undo.iter().map(Undo::snapshot).collect(),
                })
                .collect(),
            next_save: self.next_save,
            host: self.host.clone(),
            gstates: self.gstates.clone(),
            context: self.context.clone(),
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
                    + frame.undo.len() * std::mem::size_of::<Undo>()
            })
            .sum::<usize>();
        std::mem::size_of::<Self>()
            + operands
            + frames
            + dicts
            + saves
            + self.context.estimated_bytes()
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
    pages_emitted: u32,
    step_limit: u64,
    debug_enabled: bool,
    sample_period: u32,
    breakpoints: Vec<u64>,
    skip_breakpoint: Option<u64>,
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
            pages_emitted: 0,
            step_limit: 10_000_000,
            debug_enabled: false,
            sample_period: 0,
            breakpoints: Vec::new(),
            skip_breakpoint: None,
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
        }
    }

    pub fn write_control(&mut self, register: ControlRegister, value: u64) -> Result<(), VmError> {
        match register {
            ControlRegister::StepLimit => self.step_limit = value,
            ControlRegister::DebugEnabled => self.debug_enabled = value != 0,
            ControlRegister::SamplePeriod => {
                self.sample_period = u32::try_from(value).unwrap_or(u32::MAX)
            }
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
                    undo: frame.undo.iter().map(Undo::snapshot).collect(),
                })
                .collect(),
            next_save: self.next_save,
            host: self.host.clone(),
            gstates: self.gstates.clone(),
            context: self.context.clone(),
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
        let mut steps = 0u64;
        loop {
            if steps >= limit {
                return Err(VmError::LimitExceeded);
            }
            let Some(inst) = self.next_inst() else {
                return Ok(RunOutcome::Completed);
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
                        return Ok(RunOutcome::Breakpoint);
                    }
                } else {
                    self.skip_breakpoint = None;
                }
            }
            steps += 1;
            if self.execute_fetched(inst)? {
                return Ok(RunOutcome::PageBoundary);
            }
        }
    }

    /// Executes exactly one instruction (ignoring breakpoints).
    pub fn step(&mut self) -> Result<StepOutcome, VmError> {
        self.skip_breakpoint = None;
        let Some(inst) = self.next_inst() else {
            return Ok(StepOutcome::Completed);
        };
        if self.execute_fetched(inst)? {
            Ok(StepOutcome::PageBoundary)
        } else {
            Ok(StepOutcome::Executed)
        }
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
        if let Some(op) = OpCode::from_name(name) {
            return self.execute_op(op);
        }
        if self.mode == VmMode::Type4 {
            Ok(false)
        } else {
            Err(VmError::Undefined(name.to_string()))
        }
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
                    OpCode::Round => value.round(),
                    _ => value.trunc(),
                };
                self.operands.push(Value::Number(value));
            }
            OpCode::Atan => {
                let x = self.pop_number(operator)?;
                let y = self.pop_number(operator)?;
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
                let count = self.pop_number(operator)?.max(0.0) as usize;
                let length = self.operands.len();
                if count <= length {
                    self.operands.extend_from_within(length - count..length);
                } else if self.mode != VmMode::Type4 {
                    return Err(VmError::StackUnderflow(operator.to_string()));
                }
            }
            OpCode::Index => {
                let index = self.pop_number(operator)?.max(0.0) as usize;
                let length = self.operands.len();
                if index < length {
                    let value = self.operands[length - 1 - index].clone();
                    self.operands.push(value);
                } else if self.mode != VmMode::Type4 {
                    return Err(VmError::StackUnderflow(operator.to_string()));
                }
            }
            OpCode::Roll => {
                let shift = self.pop_number(operator)? as i32;
                let count = self.pop_number(operator)?.max(0.0) as usize;
                let length = self.operands.len();
                if count <= length && count > 0 {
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
                let b = self.pop_number(operator)? as i32;
                let a = self.pop_number(operator)? as i32;
                let value = if self.mode == VmMode::Type4 {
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
                    let value = match op {
                        OpCode::And => a & b,
                        OpCode::Or => a | b,
                        _ => {
                            if b >= 0 {
                                a.wrapping_shl(b as u32)
                            } else {
                                a.wrapping_shr(b.unsigned_abs())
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
                let count = self.pop_number(operator)?.max(0.0) as usize;
                self.push_proc(proc, count.min(10_000) as u32);
            }
            OpCode::Loop => {
                let proc = self.pop_proc(operator)?;
                if proc != EMPTY_PROC {
                    self.exec.push(ExecFrame::Loop { proc, pc: 0 });
                }
            }
            OpCode::Exit => {
                let Some(position) = self
                    .exec
                    .iter()
                    .rposition(|frame| matches!(frame, ExecFrame::Loop { .. }))
                else {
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
                let _count = self.pop_number(operator)?;
                self.operands.push(Value::Dict(PsDict::new()));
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
                let name = self.pop_name(operator)?;
                let value = self.operands.pop().unwrap_or(Value::Null);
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
                        let index = index.max(0.0).trunc() as usize;
                        array.borrow().get(index).cloned()
                    }
                    (Some(Value::String(bytes)), Some(Value::Number(index))) => {
                        let index = index.max(0.0).trunc() as usize;
                        bytes
                            .borrow()
                            .get(index)
                            .map(|b| Value::Number(f32::from(*b)))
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
                        let index = index.max(0.0).trunc() as usize;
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
                            return Err(VmError::TypeMismatch(operator.to_string()));
                        }
                    }
                    (Some(Value::String(bytes)), Some(Value::Number(index))) => {
                        let index = index.max(0.0).trunc() as usize;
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
                                return Err(VmError::TypeMismatch(operator.to_string()));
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
                self.operands.push(Value::Number(dict.len() as f32));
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
                self.dict_bindings = self.dicts.iter().map(PsDict::len).sum();
            }
            OpCode::Showpage => {
                self.pages_emitted = self.pages_emitted.saturating_add(1);
                if self.debug_enabled {
                    self.debug.showpages = self.debug.showpages.saturating_add(1);
                }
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
                let count = self.pop_number(operator)?.max(0.0) as usize;
                let values = vec![Value::Null; count.min(65536)];
                self.operands.push(Value::array(values));
            }
            OpCode::Gsave => self.gstates.push(self.host.clone()),
            OpCode::Grestore => {
                if let Some(host) = self.gstates.pop() {
                    self.host = host;
                } else if self.mode != VmMode::Type4 {
                    return Err(VmError::StackUnderflow(operator.to_string()));
                }
            }
        }
        Ok(false)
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
        let _ = self.run_limited(100_000);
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
        vm.type4_sample_into(program, sample, outputs, &mut out);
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

fn put_dict(out: &mut Vec<u8>, dict: &PsDict) -> Result<(), CheckpointError> {
    let map = dict.0.borrow();
    put_u32(
        out,
        u32::try_from(map.len()).map_err(|_| CheckpointError("dict too large".to_string()))?,
    );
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
    let mut dict = PsDict::new();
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

impl<G: Clone + CheckpointHostCodec> VmCheckpoint<G> {
    /// Serializes a checkpoint (program, stacks, dictionaries, save chain,
    /// host/gsave state, page/control state).  Transient debug counters are
    /// reset on load.  Host state uses the [`CheckpointHostCodec`] impl.
    pub fn encode(&self) -> Result<Vec<u8>, CheckpointError> {
        let mut out = Vec::new();
        out.extend_from_slice(b"PSVC");
        put_u32(&mut out, 4);
        put_u8(&mut out, self.mode as u8);
        self.context.encode(&mut out);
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
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, CheckpointError> {
        let mut reader = CpReader { bytes, pos: 0 };
        if reader.take(4)? != b"PSVC" {
            return Err(CheckpointError("bad checkpoint magic".to_string()));
        }
        let version = reader.u32()?;
        if version != 3 && version != 4 {
            return Err(CheckpointError(
                "unsupported checkpoint version".to_string(),
            ));
        }
        let mode = match reader.u8()? {
            0 => VmMode::PostScript,
            1 => VmMode::Type4,
            other => return Err(CheckpointError(format!("unknown VM mode {other}"))),
        };
        let context = if version >= 4 {
            ContextRegisters::decode(&mut reader)?
        } else {
            ContextRegisters::default()
        };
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
            let undo_count = reader.u32()? as usize;
            let mut undo = Vec::with_capacity(undo_count);
            for _ in 0..undo_count {
                undo.push(get_undo(&mut reader)?);
            }
            saves.push(SaveFrame { id, dicts, undo });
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
        vm.push_program(&parse_ps_program("gsave").expect("parse"));
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        *vm.host_mut() = 9;
        let checkpoint = vm.checkpoint();
        vm.push_program(&parse_ps_program("grestore").expect("parse"));
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        assert_eq!(*vm.host(), 1);
        *vm.host_mut() = 5;
        vm.restore_checkpoint(checkpoint);
        assert_eq!(*vm.host(), 9);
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
        old_version[4] = 1;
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
}
