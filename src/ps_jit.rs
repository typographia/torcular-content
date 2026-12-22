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

use crate::ps_ir::{InstKind, SourceSpan};
use crate::ps_vm::{ContextRegisters, JitPageState, PageContent};

use wasm_encoder::{
    BlockType, CodeSection, ExportKind, ExportSection, Function, FunctionSection, Ieee32,
    ImportSection, Instruction, MemArg, MemArgTarget, MemorySection, MemoryType, Module,
    TypeSection, ValType,
};

/// Bytes of operand-stack space at address 0.
pub const STACK_BYTES: u32 = 32 * 1024;
/// Input arrays start here (after the operand stack).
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
    let mut state = vec![Slot::Number(None); inputs];
    compiler.emit_program();
    compiler.compile_proc(program.entry(), &mut state)?;
    compiler.emit_loop_tail();
    if state.iter().any(|slot| matches!(slot, Slot::Proc(_))) {
        return Err(Error::Unsupported(
            "a procedure remains on the operand stack".to_string(),
        ));
    }
    let stack_bytes = compiler.max_depth.saturating_mul(4);
    if stack_bytes > STACK_BYTES as usize {
        return Err(Error::Unsupported(format!(
            "operand stack needs {stack_bytes} bytes (limit {STACK_BYTES})"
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

#[derive(Clone, Debug, PartialEq)]
enum Slot {
    Number(Option<f32>),
    Proc(u32),
}

impl Slot {
    fn number_value(&self) -> Option<f32> {
        match self {
            Self::Number(value) => *value,
            Self::Proc(_) => None,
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
        ];
        Self {
            program,
            inputs,
            outputs,
            memory,
            body: Vec::new(),
            locals,
            max_depth: inputs,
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

        // The caller compiles the token body after this prologue.
    }

    fn emit_loop_tail(&mut self) {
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
                    state.push(Slot::Number(Some(value)));
                }
                InstKind::Proc(proc) => state.push(Slot::Proc(proc)),
                InstKind::Op(op) => self.compile_op(op.name(), state)?,
                InstKind::LiteralName(_) | InstKind::Name(_) | InstKind::String(_) => {
                    return Err(Error::Unsupported(
                        "dynamic names, literal names and strings are not supported by the Type 4 JIT"
                            .to_string(),
                    ));
                }
            }
            self.max_depth = self.max_depth.max(state.len());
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
            "pop" => {
                state.pop().ok_or_else(|| self.underflow(operator))?;
                self.local_get(SP);
                self.i32_const(4);
                self.body.push(Instruction::I32Sub);
                self.local_set(SP);
            }
            "exch" => {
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
            "copy" => {
                let count = self.pop_const_state(state, operator, true)?;
                let count = count.ok_or_else(|| {
                    Error::Unsupported(format!("{operator} requires a constant count"))
                })?;
                // Match the VM Type 4 path: truncate/clamp the count and treat
                // an out-of-range count as a no-op.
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
            }
            "index" => {
                let index = self.pop_const_state(state, operator, true)?;
                let index = index.ok_or_else(|| {
                    Error::Unsupported(format!("{operator} requires a constant index"))
                })?;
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
            }
            "roll" => {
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
                    // Runtime count/shift: roll preserves the stack depth, so
                    // the static stack state stays valid.  Match Type 4
                    // semantics: out-of-range counts are a no-op.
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
                self.body.push(Instruction::If(BlockType::Empty));
                self.compile_proc(then_proc, &mut then_state)?;
                self.body.push(Instruction::Else);
                self.body.push(Instruction::End);
                *state = merge_states(&then_state, &base)?;
            }
            "ifelse" => {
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
                self.body.push(Instruction::If(BlockType::Empty));
                self.compile_proc(consequent_proc, &mut then_state)?;
                self.body.push(Instruction::Else);
                self.compile_proc(alternate_proc, &mut else_state)?;
                self.body.push(Instruction::End);
                *state = merge_states(&then_state, &else_state)?;
            }
            "exec" => {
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
                state.push(Slot::Number(Some(depth)));
            }
            "clear" => {
                self.i32_const(0);
                self.local_set(SP);
                state.clear();
            }
            "bind" => match state.last() {
                Some(Slot::Proc(_)) => {}
                Some(Slot::Number(_)) => {
                    state.pop();
                    self.pop_runtime();
                }
                None => {}
            },
            "repeat" => {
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
                    // A constant count can be unrolled so a body that changes
                    // the stack shape still matches the VM.  Runtime counts
                    // keep the stack-neutral loop restriction.
                    let Some(value) = count_value else {
                        return Err(Error::Unsupported(
                            "repeat body changes the stack shape".to_string(),
                        ));
                    };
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
            other => {
                return Err(Error::Unsupported(format!("operator {other:?}")));
            }
        }
        Ok(())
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
