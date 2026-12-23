//! Experimental ISO 32000-1 `/FunctionType 4` PostScript to WebAssembly.
//!
//! The output is a self-contained `wasm32` module with one exported
//! `eval(in_ptr, out_ptr, count)` function and its own linear memory.  Input
//! and output arrays are row-major `f32` values.  The PostScript operand
//! stack lives in linear memory so dynamic `copy`/`index`/`roll` and
//! `ifelse` branches preserve the interpreter's semantics.
//!
//! This crate deliberately has no dependency on `torcular-content`: the PDF
//! layer owns parsing/fallback policy, while this crate owns code generation
//! and the wasm ABI.  The caller keeps the old interpreter as the ground
//! truth for every rejected program.

use std::fmt;
use std::sync::Arc;

use crate::ps_ir::{InstKind, OpCode, SourceSpan};
use crate::ps_vm::{
    ContextRegister, ContextRegisters, HostCommandOpcode, HostRegister, JitPageState, PageContent,
    COLOR_SPACE_CMYK, COLOR_SPACE_GRAY, COLOR_SPACE_RGB, CONTEXT_REGISTER_COUNT,
    HOST_REGISTER_COUNT,
};

use wasm_encoder::{
    BlockType, CodeSection, ExportKind, ExportSection, Function, FunctionSection, Ieee32,
    ImportSection, Instruction, MemArg, MemArgTarget, MemorySection, MemoryType, Module,
    TypeSection, ValType,
};

/// Total scratch-region bytes the host must supply.  The operand stack uses
/// the low [`STACK_LIMIT_BYTES`]; the numeric host-state save area takes the
/// rest.
pub const STACK_BYTES: u32 = 32 * 1024;
/// Operand-stack bytes available before the numeric host-state region.
pub const STACK_LIMIT_BYTES: u32 = 12 * 1024;
/// Numeric host-state region reserved at the top of the scratch region.
pub const STATE_REGION_BYTES: u32 = STACK_BYTES - STACK_LIMIT_BYTES;
const CONTEXT_BYTES: u32 = CONTEXT_REGISTER_COUNT as u32 * 4;
const HOST_BYTES: u32 = HOST_REGISTER_COUNT as u32 * 4;
const DEVICE_FLAGS_BYTES: u32 = 8;
/// One saved numeric gsave entry: context + host registers + device flags,
/// rounded to 8 bytes.
pub const STATE_GSTATE_BYTES: u32 = 304;
/// Offset of the current context/host register bank relative to the state base.
pub const STATE_CONTEXT_OFFSET: u32 = 0;
/// Offset of the current host register bank relative to the state base.
pub const STATE_HOST_OFFSET: u32 = STATE_CONTEXT_OFFSET + CONTEXT_BYTES;
/// Offset of the low/high device-flag words relative to the state base.
pub const STATE_DEVICE_FLAGS_OFFSET: u32 = STATE_HOST_OFFSET + HOST_BYTES;
/// Offset of the current gsave depth (`u32`) relative to the state base.
pub const STATE_DEPTH_OFFSET: u32 = STATE_DEVICE_FLAGS_OFFSET + DEVICE_FLAGS_BYTES + 4;
/// Offset of the per-sample page counter (`u32`) relative to the state base.
pub const STATE_PAGE_COUNT_OFFSET: u32 = STATE_DEPTH_OFFSET + 4;
const STATE_HEADER_BYTES: u32 = STATE_PAGE_COUNT_OFFSET + 4;
/// Maximum nested `gsave` entries the JIT state region can hold.  The rest of
/// the region is the numeric host-command queue.
pub const MAX_GSTATE_DEPTH: u32 = 48;
/// Offset of the queued host-command count (`u32`) relative to the state base.
pub const STATE_COMMAND_COUNT_OFFSET: u32 =
    STATE_HEADER_BYTES + MAX_GSTATE_DEPTH * STATE_GSTATE_BYTES;
/// Offset of the first queued host command relative to the state base.
pub const STATE_COMMAND_BASE_OFFSET: u32 = STATE_COMMAND_COUNT_OFFSET + 4;
/// Bytes per queued host command: opcode/argument-count word + eight f32 args.
pub const HOST_COMMAND_BYTES: u32 = 40;
/// Instrumented-sampling area at the top of the state region.
pub const STATE_SAMPLE_BASE_OFFSET: u32 = STATE_REGION_BYTES - 2048;
/// Runtime sampling period (`u32`, 0 = off) for instrumented modules.
pub const SAMPLE_PERIOD_OFFSET: u32 = STATE_SAMPLE_BASE_OFFSET;
/// Executed-instruction counter (`u32`) for instrumented modules.
pub const SAMPLE_COUNT_OFFSET: u32 = SAMPLE_PERIOD_OFFSET + 4;
/// Number of recorded samples (`u32`).
pub const SAMPLE_RING_COUNT_OFFSET: u32 = SAMPLE_COUNT_OFFSET + 4;
/// Ring of PC-map indices (`u32` each).
pub const SAMPLE_RING_OFFSET: u32 = SAMPLE_RING_COUNT_OFFSET + 4;
pub const SAMPLE_RING_CAPACITY: u32 = 256;
/// Maximum queued JIT host commands (the VM queue is much larger).
pub const JIT_HOST_COMMAND_CAPACITY: u32 =
    (STATE_SAMPLE_BASE_OFFSET - STATE_COMMAND_BASE_OFFSET) / HOST_COMMAND_BYTES;
/// State base relative to the scratch pointer passed to `eval`.
pub const STATE_BASE_OFFSET: u32 = STACK_LIMIT_BYTES;

/// Address of the current context register inside the caller-supplied scratch.
#[must_use]
pub fn context_register_addr(scratch: u32, register: ContextRegister) -> u32 {
    scratch + STATE_BASE_OFFSET + STATE_CONTEXT_OFFSET + register.index() as u32 * 4
}

/// Address of the current host register inside the caller-supplied scratch.
#[must_use]
pub fn host_register_addr(scratch: u32, register: HostRegister) -> u32 {
    scratch + STATE_BASE_OFFSET + STATE_HOST_OFFSET + register.index() as u32 * 4
}

/// Address of the current gsave depth word.
#[must_use]
pub fn gstate_depth_addr(scratch: u32) -> u32 {
    scratch + STATE_BASE_OFFSET + STATE_DEPTH_OFFSET
}

/// Address of the last-sample `showpage` counter.
#[must_use]
pub fn page_count_addr(scratch: u32) -> u32 {
    scratch + STATE_BASE_OFFSET + STATE_PAGE_COUNT_OFFSET
}

/// Address of the queued JIT host-command count.
#[must_use]
pub fn host_command_count_addr(scratch: u32) -> u32 {
    scratch + STATE_BASE_OFFSET + STATE_COMMAND_COUNT_OFFSET
}

/// Address of one queued JIT host command (`{opcode:u16, argc:u16, args:[f32;8]}`).
#[must_use]
pub fn host_command_addr(scratch: u32, index: u32) -> u32 {
    scratch + STATE_BASE_OFFSET + STATE_COMMAND_BASE_OFFSET + index * HOST_COMMAND_BYTES
}

#[must_use]
pub fn sample_period_addr(scratch: u32) -> u32 {
    scratch + STATE_BASE_OFFSET + SAMPLE_PERIOD_OFFSET
}
#[must_use]
pub fn sample_count_addr(scratch: u32) -> u32 {
    scratch + STATE_BASE_OFFSET + SAMPLE_COUNT_OFFSET
}
#[must_use]
pub fn sample_ring_count_addr(scratch: u32) -> u32 {
    scratch + STATE_BASE_OFFSET + SAMPLE_RING_COUNT_OFFSET
}
#[must_use]
pub fn sample_ring_addr(scratch: u32, index: u32) -> u32 {
    scratch + STATE_BASE_OFFSET + SAMPLE_RING_OFFSET + index * 4
}

/// Input arrays start here (after the operand stack and state region).
pub const INPUT_OFFSET: u32 = 32 * 1024;
/// Output arrays start here.  A caller should batch so the output region
/// stays within [`MEMORY_BYTES`].
pub const OUTPUT_OFFSET: u32 = 64 * 1024;
/// Declared linear-memory size.  The eval loop never grows memory.
pub const MEMORY_PAGES: u32 = 4;
/// `MEMORY_PAGES * 64 KiB`.
pub const MEMORY_BYTES: u32 = MEMORY_PAGES * 64 * 1024;

/// Pre-allocated `__indirect_function_table` slots owned by the JIT host.
/// The host patches one slot to a compiled module's `eval`; calling
/// [`call_slot`] is a direct wasm `call_indirect` with no JS trampoline.
pub const SLOT_COUNT: usize = 128;
const STUB_SENTINEL_BASE: i32 = -1000;

#[inline(never)]
extern "C" fn stub_at<const ID: i32>(_scratch: u32, _in: u32, _out: u32, _count: u32) -> i32 {
    std::hint::black_box(STUB_SENTINEL_BASE - ID)
}

macro_rules! stub_pool {
    ($($id:literal),* $(,)?) => {
        [$(stub_at::<$id>),*]
    };
}

#[used]
static STUB_POOL: [extern "C" fn(u32, u32, u32, u32) -> i32; SLOT_COUNT] = stub_pool!(
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49,
    50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69, 70, 71, 72, 73,
    74, 75, 76, 77, 78, 79, 80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 93, 94, 95, 96, 97,
    98, 99, 100, 101, 102, 103, 104, 105, 106, 107, 108, 109, 110, 111, 112, 113, 114, 115, 116,
    117, 118, 119, 120, 121, 122, 123, 124, 125, 126, 127,
);

/// On wasm32 a function pointer's numeric value is its table index; the host
/// patches this index, and the main wasm calls it with `call_indirect`.
#[inline]
pub fn slot_table_index(slot: usize) -> u32 {
    STUB_POOL[slot] as usize as u32
}

/// Invoke the compiled entry installed in `slot`.  Returns 0 on success; an
/// unpatched slot returns its negative sentinel (the caller falls back).
#[inline]
pub fn call_slot(slot: usize, scratch: u32, in_ptr: u32, out_ptr: u32, count: u32) -> i32 {
    (STUB_POOL[slot])(scratch, in_ptr, out_ptr, count)
}

const SCRATCH: u32 = 0;
const IN: u32 = 1;
const OUT: u32 = 2;
const COUNT: u32 = 3;
const IP: u32 = 4;
const OP: u32 = 5;
const SP: u32 = 6;
const SAMPLE: u32 = 7;
const TMP_F32: u32 = 8;
const AVAIL: u32 = 9;
const START: u32 = 10;
const IDX: u32 = 11;
const TMP2_F32: u32 = 12;
const SAMPLE_TMP: u32 = 13;
const SAMPLE_SLOT: u32 = 14;

/// Sentinel f32 bit pattern for PostScript `mark` on the numeric JIT stack.
/// Stack ops copy f32 bits unchanged; counttomark/cleartomark compare bits.
const MARK_BITS: u32 = 0x7fc0_0001;

const MATH_SIN: u32 = 0;
const MATH_COS: u32 = 1;
const MATH_LN: u32 = 2;
const MATH_LOG: u32 = 3;
const MATH_ATAN2: u32 = 5;
const MATH_POW: u32 = 6;
const EVAL_FUNC: u32 = 7;

/// The shared PostScript token/AST type.  The JIT consumes the compiled
/// [`crate::ps_ir::PsProgram`] derived from these tokens, the same IR as the VM.
pub type Token = crate::interp::PsToken;

pub use crate::ps_ir::PsProgram;

/// Where the linear memory comes from.  `Owned` is the standalone/test
/// form; `Imported` is the torcular-web / unkernel-style form where the
/// module imports the host instance's `env.memory` and the caller supplies
/// a scratch stack address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryMode {
    Owned,
    Imported,
}

/// A compiled module plus the arity and memory mode it was emitted for.
#[derive(Clone, Debug)]
pub struct Compiled {
    pub bytes: Vec<u8>,
    pub inputs: usize,
    pub outputs: usize,
    pub memory: MemoryMode,
    /// Logical IR `(proc, pc)` -> wasm body instruction index, with source
    /// spans when the IR was compiled from spanned source.  Also emitted as
    /// the `torcular.pcmap` custom wasm section.
    pub pc_map: Vec<PcMapEntry>,
}

/// One entry of the JIT PC map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcMapEntry {
    pub proc: u32,
    pub pc: u32,
    pub body_index: u32,
    pub source: Option<SourceSpan>,
}

/// Compilation or parse failure.  Every variant means "keep the interpreter".
#[derive(Clone, Debug, PartialEq)]
pub enum Error {
    Parse(String),
    Unsupported(String),
    BadArity(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(message) => write!(f, "postscript parse: {message}"),
            Self::Unsupported(message) => write!(f, "postscript jit unsupported: {message}"),
            Self::BadArity(message) => write!(f, "postscript jit arity: {message}"),
        }
    }
}

impl std::error::Error for Error {}

/// Parse a Type-4 function body with the shared VM parser.  The JIT consumes
/// the resulting shared IR; parse errors keep the interpreter fallback.
pub fn parse(source: &str) -> Result<Vec<Token>, Error> {
    crate::ps_vm::parse_ps_program(source).map_err(|error| Error::Parse(error.to_string()))
}

/// Parse source and emit a module.  `inputs` is the number of `/Domain`
/// components per sample; `outputs` is the number of `/Range` components.
pub fn compile(source: &str, inputs: usize, outputs: usize) -> Result<Compiled, Error> {
    compile_with(source, inputs, outputs, MemoryMode::Owned)
}

/// Parse source and emit a module with the selected memory ABI.
pub fn compile_with(
    source: &str,
    inputs: usize,
    outputs: usize,
    memory: MemoryMode,
) -> Result<Compiled, Error> {
    let (tokens, spans) = crate::ps_vm::parse_ps_program_spanned(source)
        .map_err(|error| Error::Parse(error.to_string()))?;
    let program = crate::ps_ir::compile_tokens_with_spans(&tokens, Some(&spans)).optimize();
    compile_ir_with(&program, inputs, outputs, memory)
}

/// Emit a module for already parsed tokens by compiling the shared IR first.
pub fn compile_tokens(tokens: &[Token], inputs: usize, outputs: usize) -> Result<Compiled, Error> {
    compile_tokens_with(tokens, inputs, outputs, MemoryMode::Owned)
}

pub fn compile_tokens_with(
    tokens: &[Token],
    inputs: usize,
    outputs: usize,
    memory: MemoryMode,
) -> Result<Compiled, Error> {
    let program = crate::ps_ir::compile_tokens(tokens).optimize();
    compile_ir_with(&program, inputs, outputs, memory)
}

/// Emit a module directly from a shared [`PsProgram`] IR.
pub fn compile_ir(program: &PsProgram, inputs: usize, outputs: usize) -> Result<Compiled, Error> {
    compile_ir_with(program, inputs, outputs, MemoryMode::Owned)
}

pub fn compile_ir_with(
    program: &PsProgram,
    inputs: usize,
    outputs: usize,
    memory: MemoryMode,
) -> Result<Compiled, Error> {
    compile_ir_with_options(program, inputs, outputs, memory, false)
}

/// Compiles a module with per-instruction sampling instrumentation.  Hosts set
/// `sample_period_addr(scratch)` and read the ring with `sample_*_addr`.
pub fn compile_ir_instrumented(
    program: &PsProgram,
    inputs: usize,
    outputs: usize,
    memory: MemoryMode,
) -> Result<Compiled, Error> {
    compile_ir_with_options(program, inputs, outputs, memory, true)
}

pub fn compile_ir_with_options(
    program: &PsProgram,
    inputs: usize,
    outputs: usize,
    memory: MemoryMode,
    instrument: bool,
) -> Result<Compiled, Error> {
    if inputs == 0 || inputs > 32 {
        return Err(Error::BadArity(format!(
            "inputs must be 1..=32, got {inputs}"
        )));
    }
    if outputs == 0 || outputs > 32 {
        return Err(Error::BadArity(format!(
            "outputs must be 1..=32, got {outputs}"
        )));
    }

    let mut compiler = Compiler::new(program, inputs, outputs, memory);
    compiler.instrument = instrument;
    let mut state = vec![Slot::Number(None); inputs];
    compiler.emit_program();
    compiler.compile_proc(program.entry(), &mut state)?;
    compiler.emit_loop_tail();
    if state.iter().any(|slot| matches!(slot, Slot::Proc(_))) {
        return Err(Error::Unsupported(
            "a procedure remains on the operand stack".to_string(),
        ));
    }
    if state.iter().any(|slot| matches!(slot, Slot::Mark)) {
        return Err(Error::Unsupported(
            "a mark remains on the operand stack".to_string(),
        ));
    }
    let stack_bytes = compiler.max_depth.saturating_mul(4);
    if stack_bytes > compiler.stack_limit as usize {
        return Err(Error::Unsupported(format!(
            "operand stack needs {stack_bytes} bytes (limit {})",
            compiler.stack_limit
        )));
    }
    let pc_map = compiler.pc_map.clone();
    let bytes = compiler.finish()?;
    Ok(Compiled {
        bytes,
        inputs,
        outputs,
        memory,
        pc_map,
    })
}

/// Compiles a JIT-target [`PageContent`] with precompiled wasm bytes.
///
/// The returned content embeds the shared IR, the page context registers and
/// the compiled module, so a reader can serialize it per page and restore the
/// JIT target without recompiling.
pub fn compile_page_content(
    program: Arc<PsProgram>,
    inputs: usize,
    outputs: usize,
    memory: MemoryMode,
    context: ContextRegisters,
) -> Result<PageContent, Error> {
    let compiled = compile_ir_with(&program, inputs, outputs, memory)?;
    let state = JitPageState::new(
        inputs,
        outputs,
        memory == MemoryMode::Imported,
        Some(compiled.bytes),
    )
    .map_err(|error| Error::BadArity(error.0))?;
    Ok(PageContent::from_jit(program, context, state))
}

/// Restores a JIT-target [`PageContent`].  Uses the embedded compiled wasm
/// bytes when present; otherwise recompiles from the embedded shared IR.
pub fn restore_page_content(content: &PageContent) -> Result<Compiled, Error> {
    let state = content
        .jit_state()
        .ok_or_else(|| Error::Unsupported("page content target is not the JIT".to_string()))?;
    let memory = if state.imported_memory() {
        MemoryMode::Imported
    } else {
        MemoryMode::Owned
    };
    if let Some(bytes) = state.compiled_wasm() {
        return Ok(Compiled {
            bytes: bytes.to_vec(),
            inputs: state.inputs(),
            outputs: state.outputs(),
            memory,
            pc_map: Vec::new(),
        });
    }
    compile_ir_with(content.program(), state.inputs(), state.outputs(), memory)
}

fn op_uses_host_state(op: OpCode) -> bool {
    matches!(
        op,
        OpCode::Gsave
            | OpCode::Grestore
            | OpCode::Showpage
            | OpCode::NewPath
            | OpCode::MoveTo
            | OpCode::LineTo
            | OpCode::CurveTo
            | OpCode::ClosePath
            | OpCode::Rect
            | OpCode::Fill
            | OpCode::Eofill
            | OpCode::Stroke
            | OpCode::Clip
            | OpCode::Eoclip
            | OpCode::SetLineWidth
            | OpCode::SetMiterLimit
            | OpCode::SetLineCap
            | OpCode::SetLineJoin
            | OpCode::SetFlat
            | OpCode::SetStrokeAdjust
            | OpCode::SetOverprint
            | OpCode::SetGray
            | OpCode::SetRgbColor
            | OpCode::SetCmykColor
            | OpCode::SetFillGray
            | OpCode::SetStrokeGray
            | OpCode::SetFillRgbColor
            | OpCode::SetStrokeRgbColor
            | OpCode::SetFillCmykColor
            | OpCode::SetStrokeCmykColor
            | OpCode::SetCharSpacing
            | OpCode::SetWordSpacing
            | OpCode::SetHorizontalScale
            | OpCode::SetTextMatrix
            | OpCode::CurrentLineWidth
            | OpCode::CurrentMiterLimit
            | OpCode::CurrentLineCap
            | OpCode::CurrentLineJoin
            | OpCode::CurrentFlat
            | OpCode::CurrentStrokeAdjust
            | OpCode::CurrentOverprint
            | OpCode::CurrentRgbColor
            | OpCode::CurrentCmykColor
            | OpCode::CurrentPoint
            | OpCode::SetFontId
            | OpCode::SetFontSize
            | OpCode::SetFont
            | OpCode::Show
            | OpCode::Concat
            | OpCode::CurrentMatrix
    )
}

fn program_uses_host_state(program: &PsProgram) -> bool {
    for proc in 0..program.proc_count() as u32 {
        for inst in program.instructions(proc) {
            if let InstKind::Op(op) = inst.decode() {
                if op_uses_host_state(op) {
                    return true;
                }
            }
        }
    }
    false
}

fn program_uses_page_state(program: &PsProgram) -> bool {
    for proc in 0..program.proc_count() as u32 {
        for inst in program.instructions(proc) {
            if let InstKind::Op(op) = inst.decode() {
                match op {
                    OpCode::Showpage
                    | OpCode::NewPath
                    | OpCode::MoveTo
                    | OpCode::LineTo
                    | OpCode::CurveTo
                    | OpCode::ClosePath
                    | OpCode::Rect
                    | OpCode::Fill
                    | OpCode::Eofill
                    | OpCode::Stroke
                    | OpCode::Clip => return true,
                    _ => {}
                }
            }
        }
    }
    false
}

#[derive(Clone, Debug, PartialEq)]
enum Slot {
    Number(Option<f32>),
    Proc(u32),
    Mark,
}

impl Slot {
    fn number_value(&self) -> Option<f32> {
        match self {
            Self::Number(value) => *value,
            Self::Proc(_) | Self::Mark => None,
        }
    }
}

struct Compiler<'a> {
    program: &'a PsProgram,
    inputs: usize,
    outputs: usize,
    memory: MemoryMode,
    body: Vec<Instruction<'static>>,
    locals: Vec<ValType>,
    /// Deepest operand stack observed while compiling, in slots.
    max_depth: usize,
    /// Set after a runtime `copy`/`index` or a shape-changing control-flow
    /// construct makes the stack shape dynamic.  Numeric/stack ops still
    /// compile; control ops needing literal procedures reject until runtime
    /// procedures exist.
    dynamic_stack: bool,
    /// Number of open wasm blocks (`if`/`loop`/`block`) used to resolve PS
    /// `exit` targets.
    nesting: usize,
    /// Nesting level of the block associated with each enclosing PS loop.
    loop_targets: Vec<usize>,
    /// Nesting level of the per-sample block (`showpage` jumps to its end).
    sample_target: Option<usize>,
    /// True when the program touches `showpage` or host-command operators, so
    /// per-sample page/command state must be reset.  Pure numeric Type 4
    /// programs skip those stores.
    page_state: bool,
    /// Operand-stack ceiling.  Programs that touch numeric host state reserve
    /// the top of the scratch region for it; pure numeric programs can use the
    /// whole scratch region as stack.
    stack_limit: u32,
    /// Emit per-instruction sampling counters/ring.
    instrument: bool,
    pc_map: Vec<PcMapEntry>,
}

impl<'a> Compiler<'a> {
    fn new(program: &'a PsProgram, inputs: usize, outputs: usize, memory: MemoryMode) -> Self {
        let locals = vec![
            ValType::I32, // IP
            ValType::I32, // OP
            ValType::I32, // SP
            ValType::I32, // SAMPLE
            ValType::F32, // TMP_F32
            ValType::I32, // AVAIL
            ValType::I32, // START
            ValType::I32, // IDX
            ValType::F32, // TMP2_F32
            ValType::I32, // SAMPLE_TMP
            ValType::I32, // SAMPLE_SLOT
        ];
        Self {
            program,
            inputs,
            outputs,
            memory,
            body: Vec::new(),
            locals,
            max_depth: inputs,
            dynamic_stack: false,
            nesting: 0,
            loop_targets: Vec::new(),
            sample_target: None,
            page_state: program_uses_page_state(program),
            stack_limit: if program_uses_host_state(program) {
                STACK_LIMIT_BYTES
            } else {
                STACK_BYTES
            },
            instrument: false,
            pc_map: Vec::new(),
        }
    }

    fn alloc_local(&mut self, ty: ValType) -> u32 {
        let index = 4 + self.locals.len() as u32;
        self.locals.push(ty);
        index
    }

    fn finish(mut self) -> Result<Vec<u8>, Error> {
        self.body.push(Instruction::I32Const(0));
        self.body.push(Instruction::End);

        let mut types = TypeSection::new();
        // 0: eval(scratch, in_ptr, out_ptr, count) -> i32 (0 = ok)
        types.ty().function(
            [ValType::I32, ValType::I32, ValType::I32, ValType::I32],
            [ValType::I32],
        );
        // 1: f32 -> f32
        types.ty().function([ValType::F32], [ValType::F32]);
        // 2: f32, f32 -> f32
        types
            .ty()
            .function([ValType::F32, ValType::F32], [ValType::F32]);

        let mut imports = ImportSection::new();
        for (name, ty) in [
            ("sin", 1),
            ("cos", 1),
            ("ln", 1),
            ("log", 1),
            ("exp", 1),
            ("atan2", 2),
            ("pow", 2),
        ] {
            imports.import("env", name, wasm_encoder::EntityType::Function(ty));
        }
        if self.memory == MemoryMode::Imported {
            imports.import(
                "env",
                "memory",
                wasm_encoder::EntityType::Memory(MemoryType {
                    minimum: 1,
                    maximum: None,
                    memory64: false,
                    shared: false,
                    page_size_log2: None,
                }),
            );
        }

        let mut functions = FunctionSection::new();
        functions.function(0);

        let mut memories = MemorySection::new();
        if self.memory == MemoryMode::Owned {
            memories.memory(MemoryType {
                minimum: MEMORY_PAGES as u64,
                maximum: Some(MEMORY_PAGES as u64),
                memory64: false,
                shared: false,
                page_size_log2: None,
            });
        }

        let mut exports = ExportSection::new();
        exports.export("memory", ExportKind::Memory, 0);
        exports.export("eval", ExportKind::Func, EVAL_FUNC);

        let locals = self.locals.iter().map(|ty| (1u32, *ty)).collect::<Vec<_>>();
        let mut function = Function::new(locals);
        for instruction in &self.body {
            function.instruction(instruction);
        }

        let mut code = CodeSection::new();
        code.function(&function);

        let pc_map = self.pc_map.clone();
        let mut module = Module::new();
        module.section(&types);
        module.section(&imports);
        module.section(&functions);
        if self.memory == MemoryMode::Owned {
            module.section(&memories);
        }
        module.section(&exports);
        module.section(&code);
        let mut data = Vec::new();
        data.extend_from_slice(&(pc_map.len() as u32).to_le_bytes());
        for entry in &pc_map {
            data.extend_from_slice(&entry.proc.to_le_bytes());
            data.extend_from_slice(&entry.pc.to_le_bytes());
            data.extend_from_slice(&entry.body_index.to_le_bytes());
            match entry.source {
                Some(span) => {
                    data.push(1);
                    data.extend_from_slice(&span.start.to_le_bytes());
                    data.extend_from_slice(&span.end.to_le_bytes());
                    data.extend_from_slice(&span.line.to_le_bytes());
                    data.extend_from_slice(&span.column.to_le_bytes());
                }
                None => data.push(0),
            }
        }
        let section = wasm_encoder::CustomSection {
            name: "torcular.pcmap".into(),
            data: data.into(),
        };
        module.section(&section);
        Ok(module.finish())
    }

    fn emit_program(&mut self) {
        // ip = in_ptr; op = out_ptr; sample = 0
        self.local_get(IN);
        self.local_set(IP);
        self.local_get(OUT);
        self.local_set(OP);
        self.i32_const(0);
        self.local_set(SAMPLE);

        if self.instrument {
            self.emit_state_addr(SAMPLE_COUNT_OFFSET);
            self.i32_const(0);
            self.body.push(Instruction::I32Store(mem_arg()));
            self.emit_state_addr(SAMPLE_RING_COUNT_OFFSET);
            self.i32_const(0);
            self.body.push(Instruction::I32Store(mem_arg()));
        }
        self.body.push(Instruction::Block(BlockType::Empty));
        self.body.push(Instruction::Loop(BlockType::Empty));
        self.local_get(SAMPLE);
        self.local_get(COUNT);
        self.body.push(Instruction::I32GeU);
        self.body.push(Instruction::BrIf(1));

        self.i32_const(0);
        self.local_set(SP);
        for _ in 0..self.inputs {
            self.load_addr(IP, 0);
            self.store_at_sp(0);
            self.local_get(SP);
            self.i32_const(4);
            self.body.push(Instruction::I32Add);
            self.local_set(SP);
            self.local_get(IP);
            self.i32_const(4);
            self.body.push(Instruction::I32Add);
            self.local_set(IP);
        }

        // A per-sample block lets `showpage` stop this sample early without
        // leaving the eval loop.  The loop tail closes it.
        self.body.push(Instruction::Block(BlockType::Empty));
        self.nesting += 1;
        self.sample_target = Some(self.nesting);
        if self.page_state {
            // Type 4 resets the page counter and drains host commands per sample.
            self.emit_state_addr(STATE_PAGE_COUNT_OFFSET);
            self.i32_const(0);
            self.body.push(Instruction::I32Store(mem_arg()));
            self.emit_state_addr(STATE_COMMAND_COUNT_OFFSET);
            self.i32_const(0);
            self.body.push(Instruction::I32Store(mem_arg()));
        }

        // The caller compiles the token body after this prologue.
    }

    fn emit_loop_tail(&mut self) {
        debug_assert_eq!(self.nesting, 1, "per-sample block not closed");
        self.body.push(Instruction::End);
        self.nesting -= 1;

        // avail = sp / 4; start = max(0, avail - outputs)
        self.local_get(SP);
        self.i32_const(2);
        self.body.push(Instruction::I32ShrU);
        self.local_set(AVAIL);
        self.local_get(AVAIL);
        self.i32_const(self.outputs as i32);
        self.body.push(Instruction::I32GtU);
        self.body
            .push(Instruction::If(BlockType::Result(ValType::I32)));
        self.local_get(AVAIL);
        self.i32_const(self.outputs as i32);
        self.body.push(Instruction::I32Sub);
        self.body.push(Instruction::Else);
        self.i32_const(0);
        self.body.push(Instruction::End);
        self.local_set(START);

        for output in 0..self.outputs {
            self.local_get(START);
            self.i32_const(output as i32);
            self.body.push(Instruction::I32Add);
            self.local_set(IDX);
            self.local_get(IDX);
            self.local_get(AVAIL);
            self.body.push(Instruction::I32LtU);
            self.body
                .push(Instruction::If(BlockType::Result(ValType::F32)));
            self.local_get(SCRATCH);
            self.local_get(IDX);
            self.i32_const(4);
            self.body.push(Instruction::I32Mul);
            self.body.push(Instruction::I32Add);
            self.body.push(Instruction::F32Load(MemArg {
                offset: 0,
                align: 2,
                target: MemArgTarget::Memory(0),
                ordering: None,
            }));
            self.body.push(Instruction::Else);
            self.f32_const(0.0);
            self.body.push(Instruction::End);
            self.store_addr(OP, 0);
            self.local_get(OP);
            self.i32_const(4);
            self.body.push(Instruction::I32Add);
            self.local_set(OP);
        }

        self.local_get(SAMPLE);
        self.i32_const(1);
        self.body.push(Instruction::I32Add);
        self.local_set(SAMPLE);
        self.body.push(Instruction::Br(0));
        self.body.push(Instruction::End);
        self.body.push(Instruction::End);
    }

    fn compile_proc(&mut self, proc: u32, state: &mut StackState) -> Result<(), Error> {
        let program = self.program;
        for (pc, inst) in program.instructions(proc).enumerate() {
            self.pc_map.push(PcMapEntry {
                proc,
                pc: pc as u32,
                body_index: self.body.len() as u32,
                source: program.span(proc, pc as u32),
            });
            match inst.decode() {
                InstKind::Number(id) => {
                    let value = program.number(id).ok_or_else(|| {
                        Error::Unsupported(format!("number constant {id} out of range"))
                    })?;
                    self.push_number(value);
                    if !self.dynamic_stack {
                        state.push(Slot::Number(Some(value)));
                    }
                }
                InstKind::Proc(proc) => {
                    if self.dynamic_stack {
                        return Err(Error::Unsupported(
                            "procedure after a dynamic stack operation".to_string(),
                        ));
                    }
                    state.push(Slot::Proc(proc));
                }
                InstKind::Op(op) => self.compile_op(op.name(), state)?,
                InstKind::LiteralName(_) | InstKind::Name(_) | InstKind::String(_) => {
                    return Err(Error::Unsupported(
                        "dynamic names, literal names and strings are not supported by the Type 4 JIT"
                            .to_string(),
                    ));
                }
            }
            if self.instrument {
                let sample_index = self.pc_map.len().saturating_sub(1) as u32;
                self.emit_sample_tick(sample_index);
            }
            if self.dynamic_stack {
                self.max_depth = self.stack_limit as usize / 4;
            } else {
                self.max_depth = self.max_depth.max(state.len());
            }
        }
        Ok(())
    }

    fn compile_op(&mut self, operator: &str, state: &mut StackState) -> Result<(), Error> {
        match operator {
            "cvr" => {}
            "cvi" => {
                self.pop_number(state, operator)?;
                self.load_at_sp(4);
                self.body.push(Instruction::I32TruncSatF32S);
                self.body.push(Instruction::F32ConvertI32S);
                self.store_at_sp(4);
                state.push(Slot::Number(None));
            }
            "add" | "sub" | "mul" | "div" => {
                self.pop_number(state, operator)?;
                self.pop_number(state, operator)?;
                self.binary_f32(match operator {
                    "add" => Binary::Add,
                    "sub" => Binary::Sub,
                    "mul" => Binary::Mul,
                    _ => Binary::Div,
                });
                state.push(Slot::Number(None));
            }
            "idiv" => {
                self.pop_number(state, operator)?;
                self.pop_number(state, operator)?;
                self.binary_f32(Binary::Div);
                self.unary_f32(Unary::Trunc);
                state.push(Slot::Number(None));
            }
            "mod" => {
                self.pop_number(state, operator)?;
                self.pop_number(state, operator)?;
                // Match the VM/legacy Type 4 `rem_euclid`: first the truncated
                // remainder a - b * trunc(a / b), then add |b| when negative.
                self.load_at_sp(8);
                self.load_at_sp(4);
                self.body.push(Instruction::F32Div);
                self.body.push(Instruction::F32Trunc);
                self.local_set(TMP_F32);
                self.load_at_sp(4);
                self.local_get(TMP_F32);
                self.body.push(Instruction::F32Mul);
                self.local_set(TMP2_F32);
                self.load_at_sp(8);
                self.local_get(TMP2_F32);
                self.body.push(Instruction::F32Sub);
                self.store_at_sp(8);
                self.load_at_sp(8);
                self.f32_const(0.0);
                self.body.push(Instruction::F32Lt);
                self.body.push(Instruction::If(BlockType::Empty));
                self.load_at_sp(8);
                self.load_at_sp(4);
                self.body.push(Instruction::F32Abs);
                self.body.push(Instruction::F32Add);
                self.store_at_sp(8);
                self.body.push(Instruction::End);
                self.pop_runtime();
                state.push(Slot::Number(None));
            }
            "exp" => {
                self.pop_number(state, operator)?;
                self.pop_number(state, operator)?;
                self.call_binary_import(MATH_POW);
                state.push(Slot::Number(None));
            }
            "neg" => {
                self.pop_number(state, operator)?;
                self.unary_f32(Unary::Neg);
                state.push(Slot::Number(None));
            }
            "abs" => {
                self.pop_number(state, operator)?;
                self.unary_f32(Unary::Abs);
                state.push(Slot::Number(None));
            }
            "sqrt" => {
                self.pop_number(state, operator)?;
                self.unary_f32(Unary::Sqrt);
                state.push(Slot::Number(None));
            }
            "sin" | "cos" | "ln" | "log" => {
                self.pop_number(state, operator)?;
                self.unary_math(operator);
                state.push(Slot::Number(None));
            }
            "floor" => {
                self.pop_number(state, operator)?;
                self.unary_f32(Unary::Floor);
                state.push(Slot::Number(None));
            }
            "ceiling" => {
                self.pop_number(state, operator)?;
                self.unary_f32(Unary::Ceil);
                state.push(Slot::Number(None));
            }
            "truncate" => {
                self.pop_number(state, operator)?;
                self.unary_f32(Unary::Trunc);
                state.push(Slot::Number(None));
            }
            "round" => {
                self.pop_number(state, operator)?;
                self.unary_round();
                state.push(Slot::Number(None));
            }
            "atan" => {
                self.pop_number(state, operator)?;
                self.pop_number(state, operator)?;
                self.atan();
                state.push(Slot::Number(None));
            }
            "dup" => {
                if self.dynamic_stack {
                    self.emit_runtime_dup();
                } else {
                    if state.is_empty() {
                        return Err(self.underflow(operator));
                    }
                    self.load_at_sp(4);
                    self.store_at_sp(0);
                    self.local_get(SP);
                    self.i32_const(4);
                    self.body.push(Instruction::I32Add);
                    self.local_set(SP);
                    let slot = state.last().cloned().expect("checked non-empty");
                    state.push(slot);
                }
            }
            "pop" => {
                if self.dynamic_stack {
                    self.emit_runtime_pop();
                } else {
                    state.pop().ok_or_else(|| self.underflow(operator))?;
                    self.local_get(SP);
                    self.i32_const(4);
                    self.body.push(Instruction::I32Sub);
                    self.local_set(SP);
                }
            }
            "exch" => {
                if self.dynamic_stack {
                    self.emit_runtime_exch();
                } else {
                    if state.len() < 2 {
                        return Err(self.underflow(operator));
                    }
                    self.load_at_sp(4);
                    self.local_set_f32(TMP_F32);
                    self.load_at_sp(8);
                    self.local_set_f32(TMP2_F32);
                    self.store_local_at_sp(8, TMP_F32);
                    self.store_local_at_sp(4, TMP2_F32);
                    let length = state.len();
                    state.swap(length - 1, length - 2);
                }
            }
            "copy" => {
                if self.dynamic_stack {
                    self.emit_runtime_copy();
                } else {
                    let count = self.pop_const_state(state, operator, true)?;
                    if let Some(count) = count {
                        // Match the VM Type 4 path: truncate/clamp the count
                        // and treat an out-of-range count as a no-op.
                        let count = count.max(0.0) as usize;
                        self.pop_runtime();
                        if count == 0 || count > state.len() {
                            return Ok(());
                        }
                        // After appending i elements, the next source remains
                        // `count` slots below the current SP.
                        for _ in 0..count {
                            self.load_at_sp((count * 4) as u32);
                            self.store_at_sp(0);
                            self.add_sp(4);
                        }
                        let start = state.len() - count;
                        let copied = state[start..].to_vec();
                        state.extend(copied);
                    } else {
                        if state.iter().any(|slot| matches!(slot, Slot::Proc(_))) {
                            return Err(Error::Unsupported(
                                "dynamic copy over a procedure".to_string(),
                            ));
                        }
                        self.emit_runtime_copy();
                        self.dynamic_stack = true;
                        state.clear();
                    }
                }
            }
            "index" => {
                if self.dynamic_stack {
                    self.emit_runtime_index();
                } else {
                    let index = self.pop_const_state(state, operator, true)?;
                    if let Some(index) = index {
                        let index = index.max(0.0) as usize;
                        self.pop_runtime();
                        if index >= state.len() {
                            return Ok(());
                        }
                        self.load_at_sp((index as u32 + 1) * 4);
                        self.store_at_sp(0);
                        self.add_sp(4);
                        let slot = state[state.len() - 1 - index].clone();
                        state.push(slot);
                    } else {
                        if state.iter().any(|slot| matches!(slot, Slot::Proc(_))) {
                            return Err(Error::Unsupported(
                                "dynamic index over a procedure".to_string(),
                            ));
                        }
                        self.emit_runtime_index();
                        self.dynamic_stack = true;
                        state.clear();
                    }
                }
            }
            "roll" => {
                if self.dynamic_stack {
                    self.emit_runtime_roll();
                } else {
                    let shift = self.pop_const_state(state, operator, true)?;
                    let count = self.pop_const_state(state, operator, true)?;
                    if let (Some(shift), Some(count)) = (shift, count) {
                        let count = count.max(0.0) as usize;
                        let shift = shift as i32;
                        if count <= 1 || count > state.len() {
                            self.pop_runtime();
                            self.pop_runtime();
                            return Ok(());
                        }
                        let start = state.len() - count;
                        if state[start..]
                            .iter()
                            .any(|slot| matches!(slot, Slot::Proc(_)))
                        {
                            return Err(Error::Unsupported("roll over a procedure".to_string()));
                        }
                        let shift = shift.rem_euclid(count as i32) as usize;
                        let base = self.alloc_local(ValType::F32);
                        for _ in 1..count {
                            self.alloc_local(ValType::F32);
                        }
                        self.pop_runtime();
                        self.pop_runtime();
                        for index in 0..count {
                            self.load_at_sp(((count - index) * 4) as u32);
                            self.local_set(base + index as u32);
                        }
                        for index in 0..count {
                            let source = (index + count - shift) % count;
                            self.local_get(base + source as u32);
                            self.store_at_sp(((count - index) * 4) as u32);
                        }
                        let mut slice = state[start..].to_vec();
                        slice.rotate_right(shift);
                        state.truncate(start);
                        state.extend(slice);
                    } else {
                        // Runtime count/shift: roll preserves the stack depth,
                        // so the static stack state stays valid.
                        self.emit_runtime_roll();
                    }
                }
            }
            "true" => {
                self.push_number(1.0);
                state.push(Slot::Number(Some(1.0)));
            }
            "false" => {
                self.push_number(0.0);
                state.push(Slot::Number(Some(0.0)));
            }
            "eq" | "ne" | "gt" | "ge" | "lt" | "le" => {
                self.pop_number(state, operator)?;
                self.pop_number(state, operator)?;
                self.compare(operator);
                state.push(Slot::Number(None));
            }
            "and" | "or" | "bitshift" => {
                self.pop_number(state, operator)?;
                self.pop_number(state, operator)?;
                self.bitwise(operator);
                state.push(Slot::Number(None));
            }
            "not" => {
                self.pop_number(state, operator)?;
                self.unary_f32(Unary::Trunc);
                self.i32_not();
                state.push(Slot::Number(None));
            }
            "if" => {
                if self.dynamic_stack {
                    return Err(Error::Unsupported(
                        "if after a dynamic stack operation".to_string(),
                    ));
                }
                let proc = state.pop().ok_or_else(|| self.underflow(operator))?;
                let condition = state.pop().ok_or_else(|| self.underflow(operator))?;
                if !matches!(condition, Slot::Number(_)) {
                    return Err(Error::Unsupported(
                        "if condition is not numeric".to_string(),
                    ));
                }
                let Slot::Proc(then_proc) = proc else {
                    return Err(Error::Unsupported(
                        "if without a literal procedure".to_string(),
                    ));
                };
                self.emit_if_condition();
                let base = state.clone();
                let mut then_state = base.clone();
                let saved_dynamic = self.dynamic_stack;
                self.body.push(Instruction::If(BlockType::Empty));
                self.nesting += 1;
                self.compile_proc(then_proc, &mut then_state)?;
                let then_dynamic = self.dynamic_stack;
                self.dynamic_stack = saved_dynamic;
                self.body.push(Instruction::Else);
                self.body.push(Instruction::End);
                self.nesting -= 1;
                let combined = saved_dynamic || then_dynamic || !same_shape(&base, &then_state);
                self.dynamic_stack = combined;
                if combined {
                    state.clear();
                } else {
                    *state = merge_states(&then_state, &base)?;
                }
            }
            "ifelse" => {
                if self.dynamic_stack {
                    return Err(Error::Unsupported(
                        "ifelse after a dynamic stack operation".to_string(),
                    ));
                }
                let alternate = state.pop().ok_or_else(|| self.underflow(operator))?;
                let consequent = state.pop().ok_or_else(|| self.underflow(operator))?;
                let condition = state.pop().ok_or_else(|| self.underflow(operator))?;
                if !matches!(condition, Slot::Number(_)) {
                    return Err(Error::Unsupported(
                        "ifelse condition is not numeric".to_string(),
                    ));
                }
                let Slot::Proc(alternate_proc) = alternate else {
                    return Err(Error::Unsupported(
                        "ifelse without a literal alternate".to_string(),
                    ));
                };
                let Slot::Proc(consequent_proc) = consequent else {
                    return Err(Error::Unsupported(
                        "ifelse without a literal consequent".to_string(),
                    ));
                };
                self.emit_if_condition();
                let base = state.clone();
                let mut then_state = base.clone();
                let mut else_state = base.clone();
                let saved_dynamic = self.dynamic_stack;
                self.body.push(Instruction::If(BlockType::Empty));
                self.nesting += 1;
                self.compile_proc(consequent_proc, &mut then_state)?;
                let then_dynamic = self.dynamic_stack;
                self.dynamic_stack = saved_dynamic;
                self.body.push(Instruction::Else);
                self.compile_proc(alternate_proc, &mut else_state)?;
                let else_dynamic = self.dynamic_stack;
                self.dynamic_stack = saved_dynamic;
                self.body.push(Instruction::End);
                self.nesting -= 1;
                let combined = saved_dynamic
                    || then_dynamic
                    || else_dynamic
                    || !same_shape(&then_state, &else_state);
                self.dynamic_stack = combined;
                if combined {
                    state.clear();
                } else {
                    *state = merge_states(&then_state, &else_state)?;
                }
            }
            "exec" => {
                if self.dynamic_stack {
                    return Err(Error::Unsupported(
                        "exec after a dynamic stack operation".to_string(),
                    ));
                }
                let proc = state.pop().ok_or_else(|| self.underflow(operator))?;
                let Slot::Proc(body) = proc else {
                    return Err(Error::Unsupported(
                        "exec without a literal procedure".to_string(),
                    ));
                };
                self.compile_proc(body, state)?;
            }
            "count" => {
                let depth = state.len() as f32;
                self.local_get(SP);
                self.i32_const(2);
                self.body.push(Instruction::I32ShrU);
                self.body.push(Instruction::F32ConvertI32U);
                self.store_at_sp(0);
                self.add_sp(4);
                if !self.dynamic_stack {
                    state.push(Slot::Number(Some(depth)));
                }
            }
            "clear" => {
                self.i32_const(0);
                self.local_set(SP);
                state.clear();
                self.dynamic_stack = false;
            }
            "bind" => {
                if self.dynamic_stack {
                    self.emit_runtime_pop();
                } else {
                    match state.last() {
                        Some(Slot::Proc(_)) => {}
                        Some(Slot::Number(_)) | Some(Slot::Mark) => {
                            state.pop();
                            self.pop_runtime();
                        }
                        None => {}
                    }
                }
            }
            "repeat" => {
                if self.dynamic_stack {
                    return Err(Error::Unsupported(
                        "repeat after a dynamic stack operation".to_string(),
                    ));
                }
                let proc = state.pop().ok_or_else(|| self.underflow(operator))?;
                let count = state.pop().ok_or_else(|| self.underflow(operator))?;
                if !matches!(count, Slot::Number(_)) {
                    return Err(Error::Unsupported(
                        "repeat expects a numeric count".to_string(),
                    ));
                }
                let count_value = count.number_value();
                let Slot::Proc(body) = proc else {
                    return Err(Error::Unsupported(
                        "repeat without a literal procedure".to_string(),
                    ));
                };
                let base = state.clone();
                let body_len = self.body.len();
                let locals_len = self.locals.len();
                let pc_map_len = self.pc_map.len();
                let mut dry_state = base.clone();
                self.compile_proc(body, &mut dry_state)?;
                let same = same_shape(&base, &dry_state);
                self.body.truncate(body_len);
                self.locals.truncate(locals_len);
                self.pc_map.truncate(pc_map_len);
                if !same {
                    // A constant count can be unrolled; a runtime count is
                    // compiled as a loop and leaves the stack shape dynamic
                    // (runtime SP tracks each iteration).
                    if let Some(value) = count_value {
                        let count = (value.max(0.0) as usize).min(10_000);
                        if count > 64 {
                            return Err(Error::Unsupported(
                                "repeat body changes the stack shape".to_string(),
                            ));
                        }
                        self.pop_runtime();
                        let mut unrolled = base.clone();
                        for _ in 0..count {
                            self.compile_proc(body, &mut unrolled)?;
                        }
                        *state = unrolled;
                        return Ok(());
                    }
                    let counter = self.alloc_local(ValType::I32);
                    self.pop_runtime();
                    self.load_at_sp(0);
                    self.body.push(Instruction::I32TruncSatF32S);
                    self.local_set(counter);
                    self.local_get(counter);
                    self.i32_const(0);
                    self.body.push(Instruction::I32LtS);
                    self.body.push(Instruction::If(BlockType::Empty));
                    self.i32_const(0);
                    self.local_set(counter);
                    self.body.push(Instruction::End);
                    self.local_get(counter);
                    self.i32_const(10_000);
                    self.body.push(Instruction::I32GtS);
                    self.body.push(Instruction::If(BlockType::Empty));
                    self.i32_const(10_000);
                    self.local_set(counter);
                    self.body.push(Instruction::End);
                    self.body.push(Instruction::Block(BlockType::Empty));
                    self.body.push(Instruction::Loop(BlockType::Empty));
                    self.local_get(counter);
                    self.i32_const(0);
                    self.body.push(Instruction::I32LeS);
                    self.body.push(Instruction::BrIf(1));
                    let mut loop_state = base.clone();
                    self.compile_proc(body, &mut loop_state)?;
                    self.local_get(counter);
                    self.i32_const(1);
                    self.body.push(Instruction::I32Sub);
                    self.local_set(counter);
                    self.body.push(Instruction::Br(0));
                    self.body.push(Instruction::End);
                    self.body.push(Instruction::End);
                    self.dynamic_stack = true;
                    state.clear();
                    return Ok(());
                }
                let counter = self.alloc_local(ValType::I32);
                // Pop the count, then load it from the slot SP now points at.
                self.pop_runtime();
                self.load_at_sp(0);
                self.body.push(Instruction::I32TruncSatF32S);
                self.local_set(counter);
                // Match the VM: negative/NaN counts clamp to 0, huge counts
                // cap at 10,000 iterations.
                self.local_get(counter);
                self.i32_const(0);
                self.body.push(Instruction::I32LtS);
                self.body.push(Instruction::If(BlockType::Empty));
                self.i32_const(0);
                self.local_set(counter);
                self.body.push(Instruction::End);
                self.local_get(counter);
                self.i32_const(10_000);
                self.body.push(Instruction::I32GtS);
                self.body.push(Instruction::If(BlockType::Empty));
                self.i32_const(10_000);
                self.local_set(counter);
                self.body.push(Instruction::End);
                self.body.push(Instruction::Block(BlockType::Empty));
                self.body.push(Instruction::Loop(BlockType::Empty));
                self.local_get(counter);
                self.i32_const(0);
                self.body.push(Instruction::I32LeS);
                self.body.push(Instruction::BrIf(1));
                let mut loop_state = base.clone();
                self.compile_proc(body, &mut loop_state)?;
                self.local_get(counter);
                self.i32_const(1);
                self.body.push(Instruction::I32Sub);
                self.local_set(counter);
                self.body.push(Instruction::Br(0));
                self.body.push(Instruction::End);
                self.body.push(Instruction::End);
                *state = base;
            }
            "loop" => {
                if self.dynamic_stack {
                    return Err(Error::Unsupported(
                        "loop after a dynamic stack operation".to_string(),
                    ));
                }
                let proc = state.pop().ok_or_else(|| self.underflow(operator))?;
                let Slot::Proc(body) = proc else {
                    return Err(Error::Unsupported(
                        "loop without a literal procedure".to_string(),
                    ));
                };
                let base = state.clone();
                self.body.push(Instruction::Block(BlockType::Empty));
                self.nesting += 1;
                let target = self.nesting;
                self.body.push(Instruction::Loop(BlockType::Empty));
                self.nesting += 1;
                self.loop_targets.push(target);
                let mut loop_state = base.clone();
                self.compile_proc(body, &mut loop_state)?;
                self.body.push(Instruction::Br(0));
                self.body.push(Instruction::End);
                self.body.push(Instruction::End);
                self.nesting -= 2;
                self.loop_targets.pop();
                self.dynamic_stack = true;
                state.clear();
            }
            "exit" => {
                if let Some(&target) = self.loop_targets.last() {
                    let depth = self.nesting.saturating_sub(target) as u32;
                    self.body.push(Instruction::Br(depth));
                }
                // Type 4: exit outside a loop is a no-op.
            }
            "stopped" => {
                if self.dynamic_stack {
                    return Err(Error::Unsupported(
                        "stopped after a dynamic stack operation".to_string(),
                    ));
                }
                let proc = state.pop().ok_or_else(|| self.underflow(operator))?;
                let Slot::Proc(body) = proc else {
                    return Err(Error::Unsupported(
                        "stopped without a literal procedure".to_string(),
                    ));
                };
                let saved_dynamic = self.dynamic_stack;
                let mut body_state = state.clone();
                self.compile_proc(body, &mut body_state)?;
                let body_dynamic = self.dynamic_stack;
                let combined = saved_dynamic || body_dynamic || !same_shape(state, &body_state);
                self.dynamic_stack = saved_dynamic;
                self.push_number(0.0);
                self.dynamic_stack = combined;
                if combined {
                    state.clear();
                } else {
                    state.push(Slot::Number(Some(0.0)));
                }
            }
            "for" => {
                if self.dynamic_stack {
                    return Err(Error::Unsupported(
                        "for after a dynamic stack operation".to_string(),
                    ));
                }
                let proc = state.pop().ok_or_else(|| self.underflow(operator))?;
                let limit_slot = state.pop().ok_or_else(|| self.underflow(operator))?;
                let step_slot = state.pop().ok_or_else(|| self.underflow(operator))?;
                let current_slot = state.pop().ok_or_else(|| self.underflow(operator))?;
                if !matches!(limit_slot, Slot::Number(_))
                    || !matches!(step_slot, Slot::Number(_))
                    || !matches!(current_slot, Slot::Number(_))
                {
                    return Err(Error::Unsupported(
                        "for expects numeric current/step/limit".to_string(),
                    ));
                }
                let Slot::Proc(body) = proc else {
                    return Err(Error::Unsupported(
                        "for without a literal procedure".to_string(),
                    ));
                };
                let base = state.clone();
                let current = self.alloc_local(ValType::F32);
                let step = self.alloc_local(ValType::F32);
                let limit = self.alloc_local(ValType::F32);
                self.load_at_sp(4);
                self.local_set(limit);
                self.load_at_sp(8);
                self.local_set(step);
                self.load_at_sp(12);
                self.local_set(current);
                self.pop_runtime();
                self.pop_runtime();
                self.pop_runtime();
                self.body.push(Instruction::Block(BlockType::Empty));
                self.nesting += 1;
                let target = self.nesting;
                self.body.push(Instruction::Loop(BlockType::Empty));
                self.nesting += 1;
                self.loop_targets.push(target);
                // active = step != 0 && (step >= 0 ? current <= limit : current >= limit)
                self.local_get(step);
                self.f32_const(0.0);
                self.body.push(Instruction::F32Ne);
                self.local_get(step);
                self.f32_const(0.0);
                self.body.push(Instruction::F32Ge);
                self.body
                    .push(Instruction::If(BlockType::Result(ValType::I32)));
                self.local_get(current);
                self.local_get(limit);
                self.body.push(Instruction::F32Le);
                self.body.push(Instruction::Else);
                self.local_get(current);
                self.local_get(limit);
                self.body.push(Instruction::F32Ge);
                self.body.push(Instruction::End);
                self.body.push(Instruction::I32And);
                self.body.push(Instruction::I32Eqz);
                self.body.push(Instruction::BrIf(1));
                // push current
                self.local_get(SCRATCH);
                self.local_get(SP);
                self.body.push(Instruction::I32Add);
                self.local_get(current);
                self.body.push(Instruction::F32Store(mem_arg()));
                self.add_sp(4);
                self.local_get(current);
                self.local_get(step);
                self.body.push(Instruction::F32Add);
                self.local_set(current);
                let mut loop_state = base.clone();
                loop_state.push(Slot::Number(None));
                self.compile_proc(body, &mut loop_state)?;
                self.body.push(Instruction::Br(0));
                self.body.push(Instruction::End);
                self.body.push(Instruction::End);
                self.nesting -= 2;
                self.loop_targets.pop();
                let combined = self.dynamic_stack || !same_shape(&base, &loop_state);
                self.dynamic_stack = combined;
                if combined {
                    state.clear();
                } else {
                    *state = base;
                }
            }
            "forall" => {
                if self.dynamic_stack {
                    return Err(Error::Unsupported(
                        "forall after a dynamic stack operation".to_string(),
                    ));
                }
                let proc = state.pop().ok_or_else(|| self.underflow(operator))?;
                let Slot::Proc(_body) = proc else {
                    return Err(Error::Unsupported(
                        "forall without a literal procedure".to_string(),
                    ));
                };
                // Type 4 numeric stacks only hold numbers; forall over a
                // number is a no-op.  If a collection slot is present, pop it
                // from the runtime stack as well.
                if let Some(slot) = state.pop() {
                    if !matches!(slot, Slot::Number(_)) {
                        return Err(Error::Unsupported(
                            "forall over a non-numeric collection".to_string(),
                        ));
                    }
                    self.pop_runtime();
                }
            }
            "setlinewidth" | "setmiterlimit" | "setlinecap" | "setlinejoin" | "setflat"
            | "setoverprint" => {
                self.pop_number(state, operator)?;
                self.load_at_sp(4);
                self.local_set_f32(TMP_F32);
                self.pop_runtime();
                let offset = match operator {
                    "setlinewidth" => {
                        STATE_CONTEXT_OFFSET + ContextRegister::LineWidth.index() as u32 * 4
                    }
                    "setmiterlimit" => {
                        STATE_CONTEXT_OFFSET + ContextRegister::MiterLimit.index() as u32 * 4
                    }
                    "setlinecap" => STATE_HOST_OFFSET + HostRegister::LineCap.index() as u32 * 4,
                    "setlinejoin" => STATE_HOST_OFFSET + HostRegister::LineJoin.index() as u32 * 4,
                    "setflat" => STATE_HOST_OFFSET + HostRegister::Flatness.index() as u32 * 4,
                    _ => STATE_HOST_OFFSET + HostRegister::Overprint.index() as u32 * 4,
                };
                if matches!(operator, "setoverprint") {
                    self.emit_bool_from_number();
                }
                self.emit_state_addr(offset);
                self.local_get(TMP_F32);
                self.body.push(Instruction::F32Store(mem_arg()));
            }
            "setstrokeadjust" => {
                self.pop_number(state, operator)?;
                self.load_at_sp(4);
                self.local_set_f32(TMP_F32);
                self.pop_runtime();
                self.emit_bool_from_number();
                let offset = STATE_HOST_OFFSET + HostRegister::StrokeAdjust.index() as u32 * 4;
                self.emit_state_addr(offset);
                self.local_get(TMP_F32);
                self.body.push(Instruction::F32Store(mem_arg()));
            }
            "setgray" => {
                self.pop_number(state, operator)?;
                self.load_at_sp(4);
                self.clamp_unit_f32();
                self.local_set_f32(TMP_F32);
                self.pop_runtime();
                for register in [
                    ContextRegister::FillRed,
                    ContextRegister::FillGreen,
                    ContextRegister::FillBlue,
                    ContextRegister::StrokeRed,
                    ContextRegister::StrokeGreen,
                    ContextRegister::StrokeBlue,
                ] {
                    let offset = STATE_CONTEXT_OFFSET + register.index() as u32 * 4;
                    self.emit_state_addr(offset);
                    self.local_get(TMP_F32);
                    self.body.push(Instruction::F32Store(mem_arg()));
                }
            }
            "setrgbcolor" => {
                self.pop_number(state, operator)?;
                self.pop_number(state, operator)?;
                self.pop_number(state, operator)?;
                self.load_at_sp(4);
                self.clamp_unit_f32();
                let blue = self.alloc_local(ValType::F32);
                self.local_set(blue);
                self.pop_runtime();
                self.load_at_sp(4);
                self.clamp_unit_f32();
                let green = self.alloc_local(ValType::F32);
                self.local_set(green);
                self.pop_runtime();
                self.load_at_sp(4);
                self.clamp_unit_f32();
                let red = self.alloc_local(ValType::F32);
                self.local_set(red);
                self.pop_runtime();
                for (register, local) in [
                    (ContextRegister::FillRed, red),
                    (ContextRegister::FillGreen, green),
                    (ContextRegister::FillBlue, blue),
                    (ContextRegister::StrokeRed, red),
                    (ContextRegister::StrokeGreen, green),
                    (ContextRegister::StrokeBlue, blue),
                ] {
                    let offset = STATE_CONTEXT_OFFSET + register.index() as u32 * 4;
                    self.emit_state_addr(offset);
                    self.local_get(local);
                    self.body.push(Instruction::F32Store(mem_arg()));
                }
            }
            "newpath" => {
                for register in [
                    HostRegister::PathX,
                    HostRegister::PathY,
                    HostRegister::PathStartX,
                    HostRegister::PathStartY,
                    HostRegister::PathSubpathCount,
                ] {
                    self.emit_store_host_const(register, 0.0);
                }
                self.emit_command_from_locals(HostCommandOpcode::NewPath, &[]);
            }
            "moveto" => {
                self.pop_number(state, operator)?;
                self.pop_number(state, operator)?;
                let y = self.alloc_local(ValType::F32);
                let x = self.alloc_local(ValType::F32);
                self.load_at_sp(4);
                self.local_set(y);
                self.load_at_sp(8);
                self.local_set(x);
                self.emit_store_host_local(HostRegister::PathX, x);
                self.emit_store_host_local(HostRegister::PathY, y);
                self.emit_store_host_local(HostRegister::PathStartX, x);
                self.emit_store_host_local(HostRegister::PathStartY, y);
                let offset = STATE_HOST_OFFSET + HostRegister::PathSubpathCount.index() as u32 * 4;
                self.emit_state_addr(offset);
                self.emit_state_addr(offset);
                self.body.push(Instruction::F32Load(mem_arg()));
                self.f32_const(1.0);
                self.body.push(Instruction::F32Add);
                self.body.push(Instruction::F32Store(mem_arg()));
                self.emit_command_from_locals(HostCommandOpcode::MoveTo, &[x, y]);
                self.pop_runtime();
                self.pop_runtime();
            }
            "lineto" => {
                self.pop_number(state, operator)?;
                self.pop_number(state, operator)?;
                let y = self.alloc_local(ValType::F32);
                let x = self.alloc_local(ValType::F32);
                self.load_at_sp(4);
                self.local_set(y);
                self.load_at_sp(8);
                self.local_set(x);
                self.emit_store_host_local(HostRegister::PathX, x);
                self.emit_store_host_local(HostRegister::PathY, y);
                self.emit_command_from_locals(HostCommandOpcode::LineTo, &[x, y]);
                self.pop_runtime();
                self.pop_runtime();
            }
            "curveto" => {
                for _ in 0..6 {
                    self.pop_number(state, operator)?;
                }
                let mut locals = Vec::new();
                for index in 0..6 {
                    let local = self.alloc_local(ValType::F32);
                    self.load_at_sp(((6 - index) * 4) as u32);
                    self.local_set(local);
                    locals.push(local);
                }
                self.emit_store_host_local(HostRegister::PathX, locals[4]);
                self.emit_store_host_local(HostRegister::PathY, locals[5]);
                self.emit_command_from_locals(HostCommandOpcode::CurveTo, &locals);
                for _ in 0..6 {
                    self.pop_runtime();
                }
            }
            "closepath" => {
                self.emit_store_host_state_to_host(HostRegister::PathX, HostRegister::PathStartX);
                self.emit_store_host_state_to_host(HostRegister::PathY, HostRegister::PathStartY);
                self.emit_command_from_locals(HostCommandOpcode::ClosePath, &[]);
            }
            "rect" => {
                for _ in 0..4 {
                    self.pop_number(state, operator)?;
                }
                let mut locals = Vec::new();
                for index in 0..4 {
                    let local = self.alloc_local(ValType::F32);
                    self.load_at_sp(((4 - index) * 4) as u32);
                    self.local_set(local);
                    locals.push(local);
                }
                for register in [HostRegister::PathX, HostRegister::PathStartX] {
                    self.emit_store_host_local(register, locals[0]);
                }
                for register in [HostRegister::PathY, HostRegister::PathStartY] {
                    self.emit_store_host_local(register, locals[1]);
                }
                let offset = STATE_HOST_OFFSET + HostRegister::PathSubpathCount.index() as u32 * 4;
                self.emit_state_addr(offset);
                self.emit_state_addr(offset);
                self.body.push(Instruction::F32Load(mem_arg()));
                self.f32_const(1.0);
                self.body.push(Instruction::F32Add);
                self.body.push(Instruction::F32Store(mem_arg()));
                self.emit_command_from_locals(HostCommandOpcode::Rect, &locals);
                for _ in 0..4 {
                    self.pop_runtime();
                }
            }
            "fill" | "eofill" | "stroke" | "clip" | "eoclip" => {
                let opcode = match operator {
                    "fill" => HostCommandOpcode::Fill,
                    "eofill" => HostCommandOpcode::Eofill,
                    "stroke" => HostCommandOpcode::Stroke,
                    "clip" => HostCommandOpcode::Clip,
                    _ => HostCommandOpcode::Eoclip,
                };
                self.emit_command_from_locals(opcode, &[]);
            }
            "setfontid" | "setfontsize" => {
                self.pop_number(state, operator)?;
                self.load_at_sp(4);
                self.local_set_f32(TMP_F32);
                self.pop_runtime();
                let register = if operator == "setfontid" {
                    HostRegister::TextFont
                } else {
                    HostRegister::TextSize
                };
                self.emit_store_host_local(register, TMP_F32);
            }
            "setcmykcolor" => {
                for _ in 0..4 {
                    self.pop_number(state, operator)?;
                }
                let mut locals = Vec::new();
                for index in 0..4 {
                    self.load_at_sp(((4 - index) * 4) as u32);
                    self.clamp_unit_f32();
                    let local = self.alloc_local(ValType::F32);
                    self.local_set(local);
                    locals.push(local);
                }
                for _ in 0..4 {
                    self.pop_runtime();
                }
                for (register, local) in [
                    (HostRegister::FillCyan, locals[0]),
                    (HostRegister::FillMagenta, locals[1]),
                    (HostRegister::FillYellow, locals[2]),
                    (HostRegister::FillBlack, locals[3]),
                    (HostRegister::StrokeCyan, locals[0]),
                    (HostRegister::StrokeMagenta, locals[1]),
                    (HostRegister::StrokeYellow, locals[2]),
                    (HostRegister::StrokeBlack, locals[3]),
                ] {
                    self.emit_store_host_local(register, local);
                }
            }
            "setcharspacing" | "setwordspacing" | "sethorizontalscale" => {
                self.pop_number(state, operator)?;
                self.load_at_sp(4);
                self.local_set_f32(TMP_F32);
                self.pop_runtime();
                let register = match operator {
                    "setcharspacing" => HostRegister::TextCharSpacing,
                    "setwordspacing" => HostRegister::TextWordSpacing,
                    _ => HostRegister::TextHorizontalScale,
                };
                self.emit_store_host_local(register, TMP_F32);
            }
            "settextmatrix" => {
                for _ in 0..6 {
                    self.pop_number(state, operator)?;
                }
                let registers = [
                    HostRegister::TextMatrixA,
                    HostRegister::TextMatrixB,
                    HostRegister::TextMatrixC,
                    HostRegister::TextMatrixD,
                    HostRegister::TextMatrixE,
                    HostRegister::TextMatrixF,
                ];
                let mut locals = Vec::new();
                for index in 0..6 {
                    let local = self.alloc_local(ValType::F32);
                    self.load_at_sp(((6 - index) * 4) as u32);
                    self.local_set(local);
                    locals.push(local);
                }
                for _ in 0..6 {
                    self.pop_runtime();
                }
                for (register, local) in registers.into_iter().zip(locals) {
                    self.emit_store_host_local(register, local);
                }
            }
            "currentlinewidth"
            | "currentmiterlimit"
            | "currentlinecap"
            | "currentlinejoin"
            | "currentflat"
            | "currentstrokeadjust"
            | "currentoverprint" => {
                let offset = match operator {
                    "currentlinewidth" => {
                        STATE_CONTEXT_OFFSET + ContextRegister::LineWidth.index() as u32 * 4
                    }
                    "currentmiterlimit" => {
                        STATE_CONTEXT_OFFSET + ContextRegister::MiterLimit.index() as u32 * 4
                    }
                    "currentlinecap" => {
                        STATE_HOST_OFFSET + HostRegister::LineCap.index() as u32 * 4
                    }
                    "currentlinejoin" => {
                        STATE_HOST_OFFSET + HostRegister::LineJoin.index() as u32 * 4
                    }
                    "currentflat" => STATE_HOST_OFFSET + HostRegister::Flatness.index() as u32 * 4,
                    "currentstrokeadjust" => {
                        STATE_HOST_OFFSET + HostRegister::StrokeAdjust.index() as u32 * 4
                    }
                    _ => STATE_HOST_OFFSET + HostRegister::Overprint.index() as u32 * 4,
                };
                self.emit_push_state_value(offset);
                if matches!(operator, "currentstrokeadjust" | "currentoverprint") {
                    self.f32_const(0.0);
                    self.body.push(Instruction::F32Ne);
                    self.body.push(Instruction::F32ConvertI32U);
                    self.store_at_sp(4);
                }
                if !self.dynamic_stack {
                    state.push(Slot::Number(None));
                }
            }
            "currentrgbcolor" => {
                for register in [
                    ContextRegister::FillRed,
                    ContextRegister::FillGreen,
                    ContextRegister::FillBlue,
                ] {
                    let offset = STATE_CONTEXT_OFFSET + register.index() as u32 * 4;
                    self.emit_push_state_value(offset);
                    if !self.dynamic_stack {
                        state.push(Slot::Number(None));
                    }
                }
            }
            "currentcmykcolor" => {
                for register in [
                    HostRegister::FillCyan,
                    HostRegister::FillMagenta,
                    HostRegister::FillYellow,
                    HostRegister::FillBlack,
                ] {
                    let offset = STATE_HOST_OFFSET + register.index() as u32 * 4;
                    self.emit_push_state_value(offset);
                    if !self.dynamic_stack {
                        state.push(Slot::Number(None));
                    }
                }
            }
            "currentpoint" => {
                for register in [HostRegister::PathX, HostRegister::PathY] {
                    let offset = STATE_HOST_OFFSET + register.index() as u32 * 4;
                    self.emit_push_state_value(offset);
                    if !self.dynamic_stack {
                        state.push(Slot::Number(None));
                    }
                }
            }
            "setfillgray" => self.compile_gray_color(state, operator, true)?,
            "setstrokegray" => self.compile_gray_color(state, operator, false)?,
            "setfillrgbcolor" => self.compile_rgb_color(state, operator, true)?,
            "setstrokergbcolor" => self.compile_rgb_color(state, operator, false)?,
            "setfillcmykcolor" => self.compile_cmyk_color(state, operator, true)?,
            "setstrokecmykcolor" => self.compile_cmyk_color(state, operator, false)?,
            "concat" => {
                for _ in 0..6 {
                    self.pop_number(state, operator)?;
                }
                let mut args = Vec::new();
                for index in 0..6 {
                    let local = self.alloc_local(ValType::F32);
                    self.load_at_sp(((6 - index) * 4) as u32);
                    self.local_set(local);
                    args.push(local);
                }
                let offsets = [
                    ContextRegister::MatrixA,
                    ContextRegister::MatrixB,
                    ContextRegister::MatrixC,
                    ContextRegister::MatrixD,
                    ContextRegister::MatrixE,
                    ContextRegister::MatrixF,
                ];
                let mut ctm = Vec::new();
                for register in offsets {
                    let local = self.alloc_local(ValType::F32);
                    self.emit_state_addr(STATE_CONTEXT_OFFSET + register.index() as u32 * 4);
                    self.body.push(Instruction::F32Load(mem_arg()));
                    self.local_set(local);
                    ctm.push(local);
                }
                let a = args[0];
                let b = args[1];
                let c = args[2];
                let d = args[3];
                let e = args[4];
                let f = args[5];
                // [a b c d e f] x CTM
                let results = [
                    (ContextRegister::MatrixA, 0, a, ctm[0], b, ctm[2], None),
                    (ContextRegister::MatrixB, 1, a, ctm[1], b, ctm[3], None),
                    (ContextRegister::MatrixC, 2, c, ctm[0], d, ctm[2], None),
                    (ContextRegister::MatrixD, 3, c, ctm[1], d, ctm[3], None),
                    (
                        ContextRegister::MatrixE,
                        4,
                        e,
                        ctm[0],
                        f,
                        ctm[2],
                        Some(ctm[4]),
                    ),
                    (
                        ContextRegister::MatrixF,
                        5,
                        e,
                        ctm[1],
                        f,
                        ctm[3],
                        Some(ctm[5]),
                    ),
                ];
                for (register, _, left, left_matrix, right, right_matrix, add) in results {
                    self.emit_state_addr(STATE_CONTEXT_OFFSET + register.index() as u32 * 4);
                    self.local_get(left);
                    self.local_get(left_matrix);
                    self.body.push(Instruction::F32Mul);
                    self.local_get(right);
                    self.local_get(right_matrix);
                    self.body.push(Instruction::F32Mul);
                    self.body.push(Instruction::F32Add);
                    if let Some(add) = add {
                        self.local_get(add);
                        self.body.push(Instruction::F32Add);
                    }
                    self.body.push(Instruction::F32Store(mem_arg()));
                }
                self.emit_command_from_locals(HostCommandOpcode::Concat, &args);
                for _ in 0..6 {
                    self.pop_runtime();
                }
            }
            "currentmatrix" => {
                for register in [
                    ContextRegister::MatrixA,
                    ContextRegister::MatrixB,
                    ContextRegister::MatrixC,
                    ContextRegister::MatrixD,
                    ContextRegister::MatrixE,
                    ContextRegister::MatrixF,
                ] {
                    let offset = STATE_CONTEXT_OFFSET + register.index() as u32 * 4;
                    self.emit_push_state_value(offset);
                    if !self.dynamic_stack {
                        state.push(Slot::Number(None));
                    }
                }
            }
            "gsave" => {
                self.emit_gsave();
            }
            "grestore" => {
                self.emit_grestore();
            }
            "showpage" => {
                self.emit_command_from_locals(HostCommandOpcode::ShowPage, &[]);
                self.emit_page_count();
                let target = self.sample_target.ok_or_else(|| {
                    Error::Unsupported("showpage outside the eval sample".to_string())
                })?;
                let depth = self.nesting.saturating_sub(target) as u32;
                self.body.push(Instruction::Br(depth));
            }
            "mark" => {
                self.push_number(f32::from_bits(MARK_BITS));
                if !self.dynamic_stack {
                    state.push(Slot::Mark);
                }
            }
            "counttomark" => {
                self.emit_runtime_counttomark();
                if !self.dynamic_stack {
                    state.push(Slot::Number(None));
                }
            }
            "cleartomark" => {
                self.emit_runtime_cleartomark();
                if !self.dynamic_stack {
                    if let Some(position) =
                        state.iter().rposition(|slot| matches!(slot, Slot::Mark))
                    {
                        state.truncate(position);
                    }
                }
            }
            other => {
                return Err(Error::Unsupported(format!("operator {other:?}")));
            }
        }
        Ok(())
    }

    fn emit_store_context_local(&mut self, register: ContextRegister, local: u32) {
        let offset = STATE_CONTEXT_OFFSET + register.index() as u32 * 4;
        self.emit_state_addr(offset);
        self.local_get(local);
        self.body.push(Instruction::F32Store(mem_arg()));
    }

    fn compile_gray_color(
        &mut self,
        state: &mut StackState,
        operator: &str,
        fill: bool,
    ) -> Result<(), Error> {
        self.pop_number(state, operator)?;
        self.load_at_sp(4);
        self.clamp_unit_f32();
        self.local_set_f32(TMP_F32);
        self.pop_runtime();
        let registers = if fill {
            [
                ContextRegister::FillRed,
                ContextRegister::FillGreen,
                ContextRegister::FillBlue,
            ]
        } else {
            [
                ContextRegister::StrokeRed,
                ContextRegister::StrokeGreen,
                ContextRegister::StrokeBlue,
            ]
        };
        for register in registers {
            self.emit_store_context_local(register, TMP_F32);
        }
        self.emit_store_host_const(
            if fill {
                HostRegister::FillColorSpace
            } else {
                HostRegister::StrokeColorSpace
            },
            COLOR_SPACE_GRAY,
        );
        Ok(())
    }

    fn compile_rgb_color(
        &mut self,
        state: &mut StackState,
        operator: &str,
        fill: bool,
    ) -> Result<(), Error> {
        for _ in 0..3 {
            self.pop_number(state, operator)?;
        }
        let mut locals = Vec::new();
        for index in 0..3 {
            self.load_at_sp(((3 - index) * 4) as u32);
            self.clamp_unit_f32();
            let local = self.alloc_local(ValType::F32);
            self.local_set(local);
            locals.push(local);
        }
        for _ in 0..3 {
            self.pop_runtime();
        }
        let registers = if fill {
            [
                ContextRegister::FillRed,
                ContextRegister::FillGreen,
                ContextRegister::FillBlue,
            ]
        } else {
            [
                ContextRegister::StrokeRed,
                ContextRegister::StrokeGreen,
                ContextRegister::StrokeBlue,
            ]
        };
        for (register, local) in registers.into_iter().zip(locals) {
            self.emit_store_context_local(register, local);
        }
        self.emit_store_host_const(
            if fill {
                HostRegister::FillColorSpace
            } else {
                HostRegister::StrokeColorSpace
            },
            COLOR_SPACE_RGB,
        );
        Ok(())
    }

    fn compile_cmyk_color(
        &mut self,
        state: &mut StackState,
        operator: &str,
        fill: bool,
    ) -> Result<(), Error> {
        for _ in 0..4 {
            self.pop_number(state, operator)?;
        }
        let mut locals = Vec::new();
        for index in 0..4 {
            self.load_at_sp(((4 - index) * 4) as u32);
            self.clamp_unit_f32();
            let local = self.alloc_local(ValType::F32);
            self.local_set(local);
            locals.push(local);
        }
        for _ in 0..4 {
            self.pop_runtime();
        }
        let registers = if fill {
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
        for (register, local) in registers.into_iter().zip(locals) {
            self.emit_store_host_local(register, local);
        }
        self.emit_store_host_const(
            if fill {
                HostRegister::FillColorSpace
            } else {
                HostRegister::StrokeColorSpace
            },
            COLOR_SPACE_CMYK,
        );
        Ok(())
    }

    fn clamp_unit_f32(&mut self) {
        self.f32_const(0.0);
        self.body.push(Instruction::F32Max);
        self.f32_const(1.0);
        self.body.push(Instruction::F32Min);
    }

    fn emit_bool_from_number(&mut self) {
        self.local_get(TMP_F32);
        self.f32_const(0.0);
        self.body.push(Instruction::F32Ne);
        self.body.push(Instruction::F32ConvertI32U);
        self.local_set_f32(TMP_F32);
    }

    fn emit_store_host_const(&mut self, register: HostRegister, value: f32) {
        let offset = STATE_HOST_OFFSET + register.index() as u32 * 4;
        self.emit_state_addr(offset);
        self.f32_const(value);
        self.body.push(Instruction::F32Store(mem_arg()));
    }

    fn emit_store_host_state_to_host(&mut self, destination: HostRegister, source: HostRegister) {
        let destination_offset = STATE_HOST_OFFSET + destination.index() as u32 * 4;
        let source_offset = STATE_HOST_OFFSET + source.index() as u32 * 4;
        self.emit_state_addr(destination_offset);
        self.emit_state_addr(source_offset);
        self.body.push(Instruction::F32Load(mem_arg()));
        self.body.push(Instruction::F32Store(mem_arg()));
    }

    fn emit_store_host_local(&mut self, register: HostRegister, local: u32) {
        let offset = STATE_HOST_OFFSET + register.index() as u32 * 4;
        self.emit_state_addr(offset);
        self.local_get(local);
        self.body.push(Instruction::F32Store(mem_arg()));
    }

    fn emit_command_from_locals(&mut self, opcode: HostCommandOpcode, locals: &[u32]) {
        let count = self.alloc_local(ValType::I32);
        let base = self.alloc_local(ValType::I32);
        self.emit_state_addr(STATE_COMMAND_COUNT_OFFSET);
        self.body.push(Instruction::I32Load(mem_arg()));
        self.local_set(count);
        self.local_get(count);
        self.i32_const(JIT_HOST_COMMAND_CAPACITY as i32);
        self.body.push(Instruction::I32LtU);
        self.body.push(Instruction::If(BlockType::Empty));
        self.emit_state_addr(STATE_COMMAND_BASE_OFFSET);
        self.local_get(count);
        self.i32_const(HOST_COMMAND_BYTES as i32);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Add);
        self.local_set(base);
        self.local_get(base);
        self.i32_const((opcode as u32 | (locals.len() as u32) << 16) as i32);
        self.body.push(Instruction::I32Store(mem_arg()));
        for (index, local) in locals.iter().enumerate() {
            self.local_get(base);
            self.i32_const(4 + index as i32 * 4);
            self.body.push(Instruction::I32Add);
            self.local_get(*local);
            self.body.push(Instruction::F32Store(mem_arg()));
        }
        self.emit_state_addr(STATE_COMMAND_COUNT_OFFSET);
        self.local_get(count);
        self.i32_const(1);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::I32Store(mem_arg()));
        self.body.push(Instruction::End);
    }

    fn emit_push_state_value(&mut self, offset: u32) {
        self.emit_state_addr(offset);
        self.body.push(Instruction::F32Load(mem_arg()));
        self.local_set_f32(TMP_F32);
        self.local_get(SCRATCH);
        self.local_get(SP);
        self.body.push(Instruction::I32Add);
        self.local_get(TMP_F32);
        self.body.push(Instruction::F32Store(mem_arg()));
        self.add_sp(4);
    }

    fn emit_sample_tick(&mut self, pc_index: u32) {
        self.emit_state_addr(SAMPLE_COUNT_OFFSET);
        self.emit_state_addr(SAMPLE_COUNT_OFFSET);
        self.body.push(Instruction::I32Load(mem_arg()));
        self.i32_const(1);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::I32Store(mem_arg()));
        self.emit_state_addr(SAMPLE_PERIOD_OFFSET);
        self.body.push(Instruction::I32Load(mem_arg()));
        self.local_set(SAMPLE_TMP);
        self.local_get(SAMPLE_TMP);
        self.i32_const(0);
        self.body.push(Instruction::I32GtS);
        self.body.push(Instruction::If(BlockType::Empty));
        self.emit_state_addr(SAMPLE_COUNT_OFFSET);
        self.body.push(Instruction::I32Load(mem_arg()));
        self.local_get(SAMPLE_TMP);
        self.body.push(Instruction::I32RemS);
        self.i32_const(0);
        self.body.push(Instruction::I32Eq);
        self.body.push(Instruction::If(BlockType::Empty));
        self.emit_state_addr(SAMPLE_COUNT_OFFSET);
        self.body.push(Instruction::I32Load(mem_arg()));
        self.local_get(SAMPLE_TMP);
        self.body.push(Instruction::I32DivS);
        self.i32_const((SAMPLE_RING_CAPACITY - 1) as i32);
        self.body.push(Instruction::I32And);
        self.local_set(SAMPLE_SLOT);
        self.emit_state_addr(SAMPLE_RING_OFFSET);
        self.local_get(SAMPLE_SLOT);
        self.i32_const(4);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Add);
        self.i32_const(pc_index as i32);
        self.body.push(Instruction::I32Store(mem_arg()));
        self.emit_state_addr(SAMPLE_RING_COUNT_OFFSET);
        self.emit_state_addr(SAMPLE_RING_COUNT_OFFSET);
        self.body.push(Instruction::I32Load(mem_arg()));
        self.i32_const(1);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::I32Store(mem_arg()));
        self.body.push(Instruction::End);
        self.body.push(Instruction::End);
    }

    fn emit_state_addr(&mut self, offset: u32) {
        self.local_get(SCRATCH);
        self.i32_const((STATE_BASE_OFFSET + offset) as i32);
        self.body.push(Instruction::I32Add);
    }

    fn emit_copy_state(&mut self, src: u32, dst: u32) {
        let index = self.alloc_local(ValType::I32);
        self.i32_const(0);
        self.local_set(index);
        self.body.push(Instruction::Block(BlockType::Empty));
        self.body.push(Instruction::Loop(BlockType::Empty));
        self.local_get(index);
        self.i32_const((STATE_GSTATE_BYTES / 4) as i32);
        self.body.push(Instruction::I32GeU);
        self.body.push(Instruction::BrIf(1));
        self.local_get(dst);
        self.local_get(index);
        self.i32_const(4);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Add);
        self.local_get(src);
        self.local_get(index);
        self.i32_const(4);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::I32Load(mem_arg()));
        self.body.push(Instruction::I32Store(mem_arg()));
        self.local_get(index);
        self.i32_const(1);
        self.body.push(Instruction::I32Add);
        self.local_set(index);
        self.body.push(Instruction::Br(0));
        self.body.push(Instruction::End);
        self.body.push(Instruction::End);
    }

    fn emit_gsave(&mut self) {
        let depth = self.alloc_local(ValType::I32);
        let src = self.alloc_local(ValType::I32);
        let dst = self.alloc_local(ValType::I32);
        self.emit_state_addr(STATE_DEPTH_OFFSET);
        self.body.push(Instruction::I32Load(mem_arg()));
        self.local_set(depth);
        self.local_get(depth);
        self.i32_const(MAX_GSTATE_DEPTH as i32);
        self.body.push(Instruction::I32LtU);
        self.body.push(Instruction::If(BlockType::Empty));
        self.emit_state_addr(STATE_CONTEXT_OFFSET);
        self.local_set(src);
        self.emit_state_addr(STATE_HEADER_BYTES);
        self.local_get(depth);
        self.i32_const(STATE_GSTATE_BYTES as i32);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Add);
        self.local_set(dst);
        self.emit_copy_state(src, dst);
        self.emit_state_addr(STATE_DEPTH_OFFSET);
        self.local_get(depth);
        self.i32_const(1);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::I32Store(mem_arg()));
        self.body.push(Instruction::End);
    }

    fn emit_grestore(&mut self) {
        let depth = self.alloc_local(ValType::I32);
        let src = self.alloc_local(ValType::I32);
        let dst = self.alloc_local(ValType::I32);
        self.emit_state_addr(STATE_DEPTH_OFFSET);
        self.body.push(Instruction::I32Load(mem_arg()));
        self.local_set(depth);
        self.local_get(depth);
        self.i32_const(0);
        self.body.push(Instruction::I32GtU);
        self.body.push(Instruction::If(BlockType::Empty));
        self.local_get(depth);
        self.i32_const(1);
        self.body.push(Instruction::I32Sub);
        self.local_set(depth);
        self.emit_state_addr(STATE_HEADER_BYTES);
        self.local_get(depth);
        self.i32_const(STATE_GSTATE_BYTES as i32);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Add);
        self.local_set(src);
        self.emit_state_addr(STATE_CONTEXT_OFFSET);
        self.local_set(dst);
        self.emit_copy_state(src, dst);
        self.emit_state_addr(STATE_DEPTH_OFFSET);
        self.local_get(depth);
        self.body.push(Instruction::I32Store(mem_arg()));
        self.body.push(Instruction::End);
    }

    fn emit_page_count(&mut self) {
        self.emit_state_addr(STATE_PAGE_COUNT_OFFSET);
        self.emit_state_addr(STATE_PAGE_COUNT_OFFSET);
        self.body.push(Instruction::I32Load(mem_arg()));
        self.i32_const(1);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::I32Store(mem_arg()));
    }

    fn emit_runtime_counttomark(&mut self) {
        let index = self.alloc_local(ValType::I32);
        let available = self.alloc_local(ValType::I32);
        let found = self.alloc_local(ValType::I32);
        let result = self.alloc_local(ValType::I32);
        self.local_get(SP);
        self.i32_const(2);
        self.body.push(Instruction::I32ShrU);
        self.local_set(available);
        self.local_get(available);
        self.local_set(result);
        self.i32_const(0);
        self.local_set(index);
        self.i32_const(0);
        self.local_set(found);
        self.body.push(Instruction::Block(BlockType::Empty));
        self.body.push(Instruction::Loop(BlockType::Empty));
        self.local_get(index);
        self.local_get(available);
        self.body.push(Instruction::I32GeS);
        self.body.push(Instruction::BrIf(1));
        // if found == 0 and stack[available - 1 - index] is MARK, result = index, found = 1
        self.local_get(found);
        self.i32_const(0);
        self.body.push(Instruction::I32Eq);
        self.body.push(Instruction::If(BlockType::Empty));
        self.local_get(SCRATCH);
        self.local_get(SP);
        self.local_get(index);
        self.i32_const(1);
        self.body.push(Instruction::I32Add);
        self.i32_const(4);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Sub);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::F32Load(mem_arg()));
        self.body.push(Instruction::I32ReinterpretF32);
        self.i32_const(MARK_BITS as i32);
        self.body.push(Instruction::I32Eq);
        self.body.push(Instruction::If(BlockType::Empty));
        self.local_get(index);
        self.local_set(result);
        self.i32_const(1);
        self.local_set(found);
        self.body.push(Instruction::End);
        self.body.push(Instruction::End);
        self.local_get(index);
        self.i32_const(1);
        self.body.push(Instruction::I32Add);
        self.local_set(index);
        self.body.push(Instruction::Br(0));
        self.body.push(Instruction::End);
        self.body.push(Instruction::End);
        // push result as f32 at SP
        self.local_get(SCRATCH);
        self.local_get(SP);
        self.body.push(Instruction::I32Add);
        self.local_get(result);
        self.body.push(Instruction::F32ConvertI32S);
        self.body.push(Instruction::F32Store(mem_arg()));
        self.add_sp(4);
    }

    fn emit_runtime_cleartomark(&mut self) {
        let index = self.alloc_local(ValType::I32);
        let available = self.alloc_local(ValType::I32);
        let found = self.alloc_local(ValType::I32);
        let remove = self.alloc_local(ValType::I32);
        self.local_get(SP);
        self.i32_const(2);
        self.body.push(Instruction::I32ShrU);
        self.local_set(available);
        self.i32_const(0);
        self.local_set(index);
        self.i32_const(0);
        self.local_set(found);
        self.body.push(Instruction::Block(BlockType::Empty));
        self.body.push(Instruction::Loop(BlockType::Empty));
        self.local_get(index);
        self.local_get(available);
        self.body.push(Instruction::I32GeS);
        self.body.push(Instruction::BrIf(1));
        self.local_get(found);
        self.i32_const(0);
        self.body.push(Instruction::I32Eq);
        self.body.push(Instruction::If(BlockType::Empty));
        self.local_get(SCRATCH);
        self.local_get(SP);
        self.local_get(index);
        self.i32_const(1);
        self.body.push(Instruction::I32Add);
        self.i32_const(4);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Sub);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::F32Load(mem_arg()));
        self.body.push(Instruction::I32ReinterpretF32);
        self.i32_const(MARK_BITS as i32);
        self.body.push(Instruction::I32Eq);
        self.body.push(Instruction::If(BlockType::Empty));
        self.local_get(index);
        self.i32_const(1);
        self.body.push(Instruction::I32Add);
        self.local_set(remove);
        self.i32_const(1);
        self.local_set(found);
        self.body.push(Instruction::End);
        self.body.push(Instruction::End);
        self.local_get(index);
        self.i32_const(1);
        self.body.push(Instruction::I32Add);
        self.local_set(index);
        self.body.push(Instruction::Br(0));
        self.body.push(Instruction::End);
        self.body.push(Instruction::End);
        self.local_get(found);
        self.body.push(Instruction::If(BlockType::Empty));
        self.local_get(SP);
        self.local_get(remove);
        self.i32_const(4);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Sub);
        self.local_set(SP);
        self.body.push(Instruction::End);
    }

    fn emit_runtime_dup(&mut self) {
        self.local_get(SP);
        self.i32_const(4);
        self.body.push(Instruction::I32GeU);
        self.body.push(Instruction::If(BlockType::Empty));
        self.load_at_sp(4);
        self.store_at_sp(0);
        self.add_sp(4);
        self.body.push(Instruction::End);
    }

    fn emit_runtime_pop(&mut self) {
        self.local_get(SP);
        self.i32_const(4);
        self.body.push(Instruction::I32GeU);
        self.body.push(Instruction::If(BlockType::Empty));
        self.pop_runtime();
        self.body.push(Instruction::End);
    }

    fn emit_runtime_exch(&mut self) {
        self.local_get(SP);
        self.i32_const(8);
        self.body.push(Instruction::I32GeU);
        self.body.push(Instruction::If(BlockType::Empty));
        self.load_at_sp(4);
        self.local_set_f32(TMP_F32);
        self.load_at_sp(8);
        self.local_set_f32(TMP2_F32);
        self.store_local_at_sp(8, TMP_F32);
        self.store_local_at_sp(4, TMP2_F32);
        self.body.push(Instruction::End);
    }

    fn emit_runtime_copy(&mut self) {
        let count = self.alloc_local(ValType::I32);
        let avail = self.alloc_local(ValType::I32);
        let index = self.alloc_local(ValType::I32);
        self.load_at_sp(4);
        self.body.push(Instruction::I32TruncSatF32S);
        self.local_set(count);
        self.pop_runtime();
        self.local_get(SP);
        self.i32_const(2);
        self.body.push(Instruction::I32ShrU);
        self.local_set(avail);
        self.local_get(count);
        self.i32_const(0);
        self.body.push(Instruction::I32GtS);
        self.local_get(count);
        self.local_get(avail);
        self.body.push(Instruction::I32LeS);
        self.body.push(Instruction::I32And);
        self.local_get(SP);
        self.local_get(count);
        self.i32_const(4);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Add);
        self.i32_const(self.stack_limit as i32);
        self.body.push(Instruction::I32LeU);
        self.body.push(Instruction::I32And);
        self.body.push(Instruction::If(BlockType::Empty));
        self.i32_const(0);
        self.local_set(index);
        self.body.push(Instruction::Block(BlockType::Empty));
        self.body.push(Instruction::Loop(BlockType::Empty));
        self.local_get(index);
        self.local_get(count);
        self.body.push(Instruction::I32GeS);
        self.body.push(Instruction::BrIf(1));
        self.local_get(SCRATCH);
        self.local_get(SP);
        self.local_get(count);
        self.i32_const(4);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Sub);
        self.body.push(Instruction::I32Add);
        self.local_get(index);
        self.i32_const(4);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::F32Load(mem_arg()));
        self.local_set(TMP_F32);
        self.local_get(SCRATCH);
        self.local_get(SP);
        self.body.push(Instruction::I32Add);
        self.local_get(index);
        self.i32_const(4);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Add);
        self.local_get(TMP_F32);
        self.body.push(Instruction::F32Store(mem_arg()));
        self.local_get(index);
        self.i32_const(1);
        self.body.push(Instruction::I32Add);
        self.local_set(index);
        self.body.push(Instruction::Br(0));
        self.body.push(Instruction::End);
        self.body.push(Instruction::End);
        self.local_get(SP);
        self.local_get(count);
        self.i32_const(4);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Add);
        self.local_set(SP);
        self.body.push(Instruction::End);
    }

    fn emit_runtime_index(&mut self) {
        let index = self.alloc_local(ValType::I32);
        let avail = self.alloc_local(ValType::I32);
        self.load_at_sp(4);
        self.body.push(Instruction::I32TruncSatF32S);
        self.local_set(index);
        self.pop_runtime();
        self.local_get(SP);
        self.i32_const(2);
        self.body.push(Instruction::I32ShrU);
        self.local_set(avail);
        self.local_get(index);
        self.i32_const(0);
        self.body.push(Instruction::I32GeS);
        self.local_get(index);
        self.local_get(avail);
        self.body.push(Instruction::I32LtS);
        self.body.push(Instruction::I32And);
        self.local_get(SP);
        self.i32_const(4);
        self.body.push(Instruction::I32Add);
        self.i32_const(self.stack_limit as i32);
        self.body.push(Instruction::I32LeU);
        self.body.push(Instruction::I32And);
        self.body.push(Instruction::If(BlockType::Empty));
        self.local_get(SCRATCH);
        self.local_get(SP);
        self.local_get(index);
        self.i32_const(1);
        self.body.push(Instruction::I32Add);
        self.i32_const(4);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Sub);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::F32Load(mem_arg()));
        self.local_set(TMP_F32);
        self.local_get(SCRATCH);
        self.local_get(SP);
        self.body.push(Instruction::I32Add);
        self.local_get(TMP_F32);
        self.body.push(Instruction::F32Store(mem_arg()));
        self.add_sp(4);
        self.body.push(Instruction::End);
    }

    fn emit_runtime_roll(&mut self) {
        let count_local = self.alloc_local(ValType::I32);
        let shift_local = self.alloc_local(ValType::I32);
        let avail_local = self.alloc_local(ValType::I32);
        self.load_at_sp(4);
        self.body.push(Instruction::I32TruncSatF32S);
        self.local_set(shift_local);
        self.load_at_sp(8);
        self.body.push(Instruction::I32TruncSatF32S);
        self.local_set(count_local);
        self.pop_runtime();
        self.pop_runtime();
        self.local_get(SP);
        self.i32_const(2);
        self.body.push(Instruction::I32ShrU);
        self.local_set(avail_local);
        self.local_get(count_local);
        self.i32_const(0);
        self.body.push(Instruction::I32GtS);
        self.local_get(count_local);
        self.local_get(avail_local);
        self.body.push(Instruction::I32LeS);
        self.body.push(Instruction::I32And);
        self.body.push(Instruction::If(BlockType::Empty));
        self.local_get(shift_local);
        self.local_get(count_local);
        self.body.push(Instruction::I32RemS);
        self.local_set(shift_local);
        self.local_get(shift_local);
        self.i32_const(0);
        self.body.push(Instruction::I32LtS);
        self.body.push(Instruction::If(BlockType::Empty));
        self.local_get(shift_local);
        self.local_get(count_local);
        self.body.push(Instruction::I32Add);
        self.local_set(shift_local);
        self.body.push(Instruction::End);
        self.local_get(shift_local);
        self.i32_const(0);
        self.body.push(Instruction::I32Ne);
        self.body.push(Instruction::If(BlockType::Empty));
        let base = self.alloc_local(ValType::I32);
        self.local_get(SCRATCH);
        self.local_get(SP);
        self.local_get(count_local);
        self.i32_const(4);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Sub);
        self.body.push(Instruction::I32Add);
        self.local_set(base);
        let first_len = self.alloc_local(ValType::I32);
        self.local_get(count_local);
        self.local_get(shift_local);
        self.body.push(Instruction::I32Sub);
        self.local_set(first_len);
        let zero = self.alloc_local(ValType::I32);
        self.i32_const(0);
        self.local_set(zero);
        self.emit_reverse_range(base, zero, first_len);
        self.emit_reverse_range(base, first_len, shift_local);
        self.emit_reverse_range(base, zero, count_local);
        self.body.push(Instruction::End);
        self.body.push(Instruction::End);
    }

    fn emit_reverse_range(&mut self, base: u32, start: u32, len: u32) {
        let left = self.alloc_local(ValType::I32);
        let right = self.alloc_local(ValType::I32);
        let tmp = self.alloc_local(ValType::F32);
        self.local_get(start);
        self.local_set(left);
        self.local_get(start);
        self.local_get(len);
        self.body.push(Instruction::I32Add);
        self.i32_const(1);
        self.body.push(Instruction::I32Sub);
        self.local_set(right);
        self.body.push(Instruction::Block(BlockType::Empty));
        self.body.push(Instruction::Loop(BlockType::Empty));
        self.local_get(left);
        self.local_get(right);
        self.body.push(Instruction::I32GeS);
        self.body.push(Instruction::BrIf(1));
        self.local_get(base);
        self.local_get(left);
        self.i32_const(4);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::F32Load(mem_arg()));
        self.local_set(tmp);
        self.local_get(base);
        self.local_get(right);
        self.i32_const(4);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::F32Load(mem_arg()));
        self.local_set(TMP2_F32);
        self.local_get(base);
        self.local_get(left);
        self.i32_const(4);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Add);
        self.local_get(TMP2_F32);
        self.body.push(Instruction::F32Store(mem_arg()));
        self.local_get(base);
        self.local_get(right);
        self.i32_const(4);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Add);
        self.local_get(tmp);
        self.body.push(Instruction::F32Store(mem_arg()));
        self.local_get(left);
        self.i32_const(1);
        self.body.push(Instruction::I32Add);
        self.local_set(left);
        self.local_get(right);
        self.i32_const(1);
        self.body.push(Instruction::I32Sub);
        self.local_set(right);
        self.body.push(Instruction::Br(0));
        self.body.push(Instruction::End);
        self.body.push(Instruction::End);
    }

    fn emit_if_condition(&mut self) {
        self.load_at_sp(4);
        self.f32_const(0.0);
        self.body.push(Instruction::F32Ne);
        self.pop_runtime();
    }

    fn pop_number(&mut self, state: &mut StackState, operator: &str) -> Result<(), Error> {
        if self.dynamic_stack {
            return Ok(());
        }
        state
            .pop()
            .filter(|slot| matches!(slot, Slot::Number(_)))
            .map(|_| ())
            .ok_or_else(|| self.underflow(operator))
    }

    fn pop_const_state(
        &self,
        state: &mut StackState,
        operator: &str,
        require_number: bool,
    ) -> Result<Option<f32>, Error> {
        if self.dynamic_stack {
            return Ok(None);
        }
        let slot = state.pop().ok_or_else(|| self.underflow(operator))?;
        if require_number && !matches!(slot, Slot::Number(_)) {
            return Err(Error::Unsupported(format!("{operator} expects numbers")));
        }
        Ok(slot.number_value())
    }

    fn underflow(&self, operator: &str) -> Error {
        Error::Unsupported(format!("{operator}: operand stack underflow"))
    }

    fn push_number(&mut self, value: f32) {
        self.local_get(SCRATCH);
        self.local_get(SP);
        self.body.push(Instruction::I32Add);
        self.f32_const(value);
        self.body.push(Instruction::F32Store(mem_arg()));
        self.add_sp(4);
    }

    fn add_sp(&mut self, bytes: u32) {
        self.local_get(SP);
        self.i32_const(bytes as i32);
        self.body.push(Instruction::I32Add);
        self.local_set(SP);
    }

    fn pop_runtime(&mut self) {
        self.local_get(SP);
        self.i32_const(4);
        self.body.push(Instruction::I32Sub);
        self.local_set(SP);
    }

    fn load_at_sp(&mut self, offset_from_sp: u32) {
        self.local_get(SCRATCH);
        self.local_get(SP);
        self.i32_const(offset_from_sp as i32);
        self.body.push(Instruction::I32Sub);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::F32Load(mem_arg()));
    }

    fn store_local_at_sp(&mut self, offset_from_sp: u32, local: u32) {
        self.local_get(SCRATCH);
        self.local_get(SP);
        self.i32_const(offset_from_sp as i32);
        self.body.push(Instruction::I32Sub);
        self.body.push(Instruction::I32Add);
        self.local_get(local);
        self.body.push(Instruction::F32Store(mem_arg()));
    }

    fn store_at_sp(&mut self, offset_from_sp: u32) {
        self.local_set(TMP2_F32);
        self.local_get(SCRATCH);
        self.local_get(SP);
        self.i32_const(offset_from_sp as i32);
        self.body.push(Instruction::I32Sub);
        self.body.push(Instruction::I32Add);
        self.local_get(TMP2_F32);
        self.body.push(Instruction::F32Store(mem_arg()));
    }

    fn load_addr(&mut self, local: u32, offset: i32) {
        self.local_get(local);
        if offset != 0 {
            self.i32_const(offset);
            self.body.push(Instruction::I32Add);
        }
        self.body.push(Instruction::F32Load(mem_arg()));
    }

    fn store_addr(&mut self, local: u32, offset: i32) {
        self.local_set(TMP2_F32);
        self.local_get(local);
        if offset != 0 {
            self.i32_const(offset);
            self.body.push(Instruction::I32Add);
        }
        self.local_get(TMP2_F32);
        self.body.push(Instruction::F32Store(mem_arg()));
    }

    fn local_get(&mut self, local: u32) {
        self.body.push(Instruction::LocalGet(local));
    }

    fn local_set(&mut self, local: u32) {
        self.body.push(Instruction::LocalSet(local));
    }

    fn local_set_f32(&mut self, local: u32) {
        self.body.push(Instruction::LocalSet(local));
    }

    fn i32_const(&mut self, value: i32) {
        self.body.push(Instruction::I32Const(value));
    }

    fn f32_const(&mut self, value: f32) {
        self.body.push(Instruction::F32Const(Ieee32::from(value)));
    }

    fn binary_f32(&mut self, op: Binary) {
        self.load_at_sp(8);
        self.load_at_sp(4);
        match op {
            Binary::Add => self.body.push(Instruction::F32Add),
            Binary::Sub => self.body.push(Instruction::F32Sub),
            Binary::Mul => self.body.push(Instruction::F32Mul),
            Binary::Div => self.body.push(Instruction::F32Div),
        }
        self.store_at_sp(8);
        self.pop_runtime();
    }

    fn unary_f32(&mut self, op: Unary) {
        self.load_at_sp(4);
        match op {
            Unary::Neg => self.body.push(Instruction::F32Neg),
            Unary::Abs => self.body.push(Instruction::F32Abs),
            Unary::Sqrt => {
                // Match the VM/Rust `f32::max`: NaN clamps to 0.  wasm
                // `f32.max` instead propagates NaN.
                self.local_set(TMP_F32);
                self.local_get(TMP_F32);
                self.f32_const(0.0);
                self.body.push(Instruction::F32Gt);
                self.body
                    .push(Instruction::If(BlockType::Result(ValType::F32)));
                self.local_get(TMP_F32);
                self.body.push(Instruction::Else);
                self.f32_const(0.0);
                self.body.push(Instruction::End);
                self.body.push(Instruction::F32Sqrt);
            }
            Unary::Floor => self.body.push(Instruction::F32Floor),
            Unary::Ceil => self.body.push(Instruction::F32Ceil),
            Unary::Trunc => self.body.push(Instruction::F32Trunc),
        }
        self.store_at_sp(4);
    }

    fn unary_round(&mut self) {
        // Rust `f32::round` is exact half-away-from-zero.  For |x| >= 2^23
        // every f32 is already an integer, so adding 0.5 can round to the
        // wrong neighbour; return x unchanged in that range.
        self.load_at_sp(4);
        self.body.push(Instruction::F32Abs);
        self.f32_const(8_388_608.0);
        self.body.push(Instruction::F32Ge);
        self.body
            .push(Instruction::If(BlockType::Result(ValType::F32)));
        self.load_at_sp(4);
        self.body.push(Instruction::Else);
        self.f32_const(0.5);
        self.load_at_sp(4);
        self.body.push(Instruction::F32Copysign);
        self.local_set(TMP2_F32);
        self.load_at_sp(4);
        self.local_get(TMP2_F32);
        self.body.push(Instruction::F32Add);
        self.body.push(Instruction::F32Trunc);
        self.body.push(Instruction::End);
        self.store_at_sp(4);
    }

    fn unary_math(&mut self, operator: &str) {
        self.load_at_sp(4);
        match operator {
            "sin" | "cos" => {
                self.f32_const(std::f32::consts::PI / 180.0);
                self.body.push(Instruction::F32Mul);
                self.call_unary_import(if operator == "sin" {
                    MATH_SIN
                } else {
                    MATH_COS
                });
            }
            "ln" | "log" => {
                // Match the VM/Rust `f32::max`: NaN clamps to MIN_POSITIVE.
                // wasm `f32.max` would propagate NaN instead.
                self.local_set(TMP_F32);
                self.local_get(TMP_F32);
                self.f32_const(f32::MIN_POSITIVE);
                self.body.push(Instruction::F32Gt);
                self.body
                    .push(Instruction::If(BlockType::Result(ValType::F32)));
                self.local_get(TMP_F32);
                self.body.push(Instruction::Else);
                self.f32_const(f32::MIN_POSITIVE);
                self.body.push(Instruction::End);
                self.call_unary_import(if operator == "ln" { MATH_LN } else { MATH_LOG });
            }
            _ => unreachable!(),
        }
        self.store_at_sp(4);
    }

    fn atan(&mut self) {
        // Stack is [y, x]; the interpreter computes y.atan2(x) in degrees.
        self.load_at_sp(8);
        self.load_at_sp(4);
        self.body.push(Instruction::Call(MATH_ATAN2));
        self.f32_const(180.0 / std::f32::consts::PI);
        self.body.push(Instruction::F32Mul);
        self.local_set(TMP2_F32);
        self.local_get(TMP2_F32);
        self.f32_const(0.0);
        self.body.push(Instruction::F32Lt);
        self.body.push(Instruction::If(BlockType::Empty));
        self.local_get(TMP2_F32);
        self.f32_const(360.0);
        self.body.push(Instruction::F32Add);
        self.local_set(TMP2_F32);
        self.body.push(Instruction::End);
        self.local_get(TMP2_F32);
        self.store_at_sp(8);
        self.pop_runtime();
    }

    fn compare(&mut self, operator: &str) {
        self.load_at_sp(8);
        self.load_at_sp(4);
        match operator {
            "eq" => self.body.push(Instruction::F32Eq),
            "ne" => self.body.push(Instruction::F32Ne),
            "gt" => self.body.push(Instruction::F32Gt),
            "ge" => self.body.push(Instruction::F32Ge),
            "lt" => self.body.push(Instruction::F32Lt),
            "le" => self.body.push(Instruction::F32Le),
            _ => unreachable!(),
        }
        self.body.push(Instruction::F32ConvertI32U);
        self.store_at_sp(8);
        self.pop_runtime();
    }

    fn bitwise(&mut self, operator: &str) {
        self.load_at_sp(8);
        self.body.push(Instruction::I32TruncSatF32S);
        self.local_set(AVAIL);
        self.load_at_sp(4);
        self.body.push(Instruction::I32TruncSatF32S);
        self.local_set(START);
        match operator {
            "and" => {
                self.local_get(AVAIL);
                self.local_get(START);
                self.body.push(Instruction::I32And);
                self.i32_const(0);
                self.body.push(Instruction::I32Ne);
            }
            "or" => {
                self.local_get(AVAIL);
                self.local_get(START);
                self.body.push(Instruction::I32Or);
                self.i32_const(0);
                self.body.push(Instruction::I32Ne);
            }
            "bitshift" => {
                self.local_get(START);
                self.i32_const(0);
                self.body.push(Instruction::I32GeS);
                self.body
                    .push(Instruction::If(BlockType::Result(ValType::I32)));
                self.local_get(AVAIL);
                self.local_get(START);
                self.body.push(Instruction::I32Shl);
                self.body.push(Instruction::Else);
                self.local_get(AVAIL);
                self.i32_const(0);
                self.local_get(START);
                self.body.push(Instruction::I32Sub);
                self.body.push(Instruction::I32ShrS);
                self.body.push(Instruction::End);
                self.i32_const(0);
                self.body.push(Instruction::I32Ne);
            }
            _ => unreachable!(),
        }
        self.body.push(Instruction::F32ConvertI32U);
        self.store_at_sp(8);
        self.pop_runtime();
    }

    fn i32_not(&mut self) {
        // not: (value as i32) == 0 ? 1 : 0
        self.load_at_sp(4);
        self.body.push(Instruction::I32TruncSatF32S);
        self.body.push(Instruction::I32Eqz);
        self.body.push(Instruction::F32ConvertI32U);
        self.store_at_sp(4);
    }

    fn call_unary_import(&mut self, function: u32) {
        self.body.push(Instruction::Call(function));
    }

    fn call_binary_import(&mut self, function: u32) {
        self.load_at_sp(8);
        self.load_at_sp(4);
        self.body.push(Instruction::Call(function));
        self.store_at_sp(8);
        self.pop_runtime();
    }
}

type StackState = Vec<Slot>;

#[derive(Clone, Copy)]
enum Binary {
    Add,
    Sub,
    Mul,
    Div,
}

#[derive(Clone, Copy)]
enum Unary {
    Neg,
    Abs,
    Sqrt,
    Floor,
    Ceil,
    Trunc,
}

fn mem_arg() -> MemArg {
    MemArg {
        offset: 0,
        align: 2,
        target: MemArgTarget::Memory(0),
        ordering: None,
    }
}

fn same_shape(left: &[Slot], right: &[Slot]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(a, b)| matches!((a, b), (Slot::Number(_), Slot::Number(_))))
}

fn merge_states(left: &[Slot], right: &[Slot]) -> Result<StackState, Error> {
    if !same_shape(left, right) {
        return Err(Error::Unsupported(
            "branch leaves different stack shapes".to_string(),
        ));
    }
    if left.iter().any(|slot| matches!(slot, Slot::Proc(_))) {
        return Err(Error::Unsupported(
            "branch leaves a procedure on the operand stack".to_string(),
        ));
    }
    Ok(left.iter().map(|_| Slot::Number(None)).collect())
}
