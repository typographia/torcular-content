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

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use crate::ps_ir::{InstKind, OpCode, SourceSpan};
use crate::ps_vm::{
    CodespaceRange, ContextRegister, ContextRegisters, FontMetrics, HostCommandOpcode,
    HostRegister, ImageSpec, JitPageState, PageContent, PsDict, VmMode, COLOR_SPACE_CMYK,
    COLOR_SPACE_GRAY, COLOR_SPACE_RGB, CONTEXT_REGISTER_COUNT, HOST_REGISTER_COUNT,
    MAX_SHOW_TEXT_CODE,
};

mod host;
pub use host::{
    JitFileOp, PsJitHost, HOST_FILE_ERROR_ACCESS, HOST_FILE_ERROR_LIMIT, HOST_FILE_ERROR_PROTOCOL,
    HOST_FILE_ERROR_RANGE, HOST_FILE_ERROR_TYPE, HOST_FILE_ERROR_UNDEFINED, HOST_FILE_OP_IMPORT,
    HOST_FILE_READ_EOF, HOST_IMAGE_DECODE_IMPORT, HOST_IMAGE_RESULT_BYTES,
    HOST_IMAGE_RESULT_DECLINED, HOST_IMAGE_RESULT_OK, HOST_IMAGE_RESULT_PROTOCOL,
};

use wasm_encoder::{
    BlockType, CodeSection, ConstExpr, DataCountSection, DataSection, ExportKind, ExportSection,
    Function, FunctionSection, GlobalSection, GlobalType, Ieee32, ImportSection, Instruction,
    MemArg, MemArgTarget, MemorySection, MemoryType, Module, TypeSection, ValType,
};

/// Operand-stack plus numeric host-state bytes at the start of the
/// caller-supplied scratch region.  The operand stack uses the low
/// [`STACK_LIMIT_BYTES`]; the numeric host-state save area takes the rest.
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
pub const STATE_GSTATE_BYTES: u32 = (CONTEXT_BYTES + HOST_BYTES + DEVICE_FLAGS_BYTES + 7) & !7;
/// Offset of the current context/host register bank relative to the state base.
pub const STATE_CONTEXT_OFFSET: u32 = 0;
/// Offset of the current host register bank relative to the state base.
pub const STATE_HOST_OFFSET: u32 = STATE_CONTEXT_OFFSET + CONTEXT_BYTES;
/// Offset of the low/high device-flag words relative to the state base.
pub const STATE_DEVICE_FLAGS_OFFSET: u32 = STATE_HOST_OFFSET + HOST_BYTES;
/// Offset of the `u32` text-register presence mask relative to the state base.
/// It uses the four bytes of alignment padding inside the saved gsave state
/// entry, so `gsave`/`grestore` copy it along with the register banks.
pub const STATE_TEXT_PRESENCE_OFFSET: u32 = STATE_DEVICE_FLAGS_OFFSET + DEVICE_FLAGS_BYTES;
/// Offset of the current gsave depth (`u32`) relative to the state base.
pub const STATE_DEPTH_OFFSET: u32 = STATE_DEVICE_FLAGS_OFFSET + DEVICE_FLAGS_BYTES + 4;
const _: () = assert!(STATE_TEXT_PRESENCE_OFFSET + 4 == STATE_DEPTH_OFFSET);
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
/// Bytes reserved at the top of the state region for instrumentation:
/// period/count/ring-count words plus the fixed PC-map ring.
const SAMPLE_AREA_BYTES: u32 = 16 + 256 * 4;
/// Instrumented-sampling area at the top of the state region.
pub const STATE_SAMPLE_BASE_OFFSET: u32 = STATE_REGION_BYTES - SAMPLE_AREA_BYTES;
/// Runtime sampling period (`u32`, 0 = off) for instrumented modules.
pub const SAMPLE_PERIOD_OFFSET: u32 = STATE_SAMPLE_BASE_OFFSET;
/// Executed-instruction counter (`u32`) for instrumented modules.
pub const SAMPLE_COUNT_OFFSET: u32 = SAMPLE_PERIOD_OFFSET + 4;
/// Number of recorded samples (`u32`).
pub const SAMPLE_RING_COUNT_OFFSET: u32 = SAMPLE_COUNT_OFFSET + 4;
/// Ring of PC-map indices (`u32` each).
pub const SAMPLE_RING_OFFSET: u32 = SAMPLE_RING_COUNT_OFFSET + 4;
pub const SAMPLE_RING_CAPACITY: u32 = 256;
const _: () = assert!(SAMPLE_RING_OFFSET + SAMPLE_RING_CAPACITY * 4 <= STATE_REGION_BYTES);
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

/// Address of the text-register presence mask (`u32`) used for VM-compatible
/// defaults when `show` reads unset text registers.
#[must_use]
pub fn text_presence_addr(scratch: u32) -> u32 {
    scratch + STATE_BASE_OFFSET + STATE_TEXT_PRESENCE_OFFSET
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
/// Declared linear-memory size for the largest module.  Owned modules only
/// declare the pages their font metadata needs (at least the base 12 pages).
pub const MEMORY_PAGES: u32 = (SCRATCH_BYTES + 65_535) / 65_536;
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
const TMP2_F32: u32 = 12;
const SAMPLE_TMP: u32 = 13;
const SAMPLE_SLOT: u32 = 14;

/// Sentinel f32 bit pattern for PostScript `mark` on the numeric JIT stack.
/// Stack ops copy f32 bits unchanged; counttomark/cleartomark compare bits.
const MARK_BITS: u32 = 0x7fc0_0001;

// --- Tagged heap representation -------------------------------------------
//
// Every operand slot remains one f32 (4 bytes) in linear memory so the
// existing numeric ABI is unchanged.  Finite numbers use their normal f32 bit
// pattern; heap data uses quiet-NaN bit patterns:
//
//   bits 31..21: 0x7fc0_0000 mask (all tagged words compare equal to TAG_BASE)
//   bits 21..19: 3-bit type tag
//   bits 18..0 : 19-bit payload (name/string id, heap offset, save id)
//
// Heap offsets are relative to the scratch-relative heap base and must stay
// below HEAP_BYTES (512 KiB = 0x80000, so a 19-bit payload is sufficient).
// Object layouts:
//
//   array  [kind=1][len][elem0]...       elements are tagged f32 words
//   string [kind=2][len][byte0]...       bytes stored one per u32 word
//   dict   [kind=3][count][head_rel]     entries are 12 bytes:
//          [next_rel][name_id][value]
//
// A zero relative offset is the null handle throughout the heap.

const TAG_MASK: u32 = 0x7fc0_0000;
const TAG_BASE: u32 = 0x7fc0_0000;
const TAG_TYPE_SHIFT: u32 = 19;
const TAG_TYPE_MASK: u32 = 7;
const PAYLOAD_MASK: u32 = 0x0007_ffff;

const TAG_BOOL: u32 = 0;
const TAG_NAME: u32 = 1;
const TAG_STRING: u32 = 2;
const TAG_ARRAY: u32 = 3;
const TAG_DICT: u32 = 4;
const TAG_SAVE: u32 = 5;
const TAG_NULL: u32 = 6;
const TAG_PROC: u32 = 7;

const KIND_ARRAY: u32 = 1;
const KIND_STRING: u32 = 2;
const KIND_DICT: u32 = 3;

const TAG_NAME_BASE: u32 = TAG_BASE | (TAG_NAME << TAG_TYPE_SHIFT);
const TAG_STRING_BASE: u32 = TAG_BASE | (TAG_STRING << TAG_TYPE_SHIFT);
const TAG_ARRAY_BASE: u32 = TAG_BASE | (TAG_ARRAY << TAG_TYPE_SHIFT);
const TAG_DICT_BASE: u32 = TAG_BASE | (TAG_DICT << TAG_TYPE_SHIFT);
const TAG_SAVE_BASE: u32 = TAG_BASE | (TAG_SAVE << TAG_TYPE_SHIFT);
const TAG_PROC_BASE: u32 = TAG_BASE | (TAG_PROC << TAG_TYPE_SHIFT);
const NULL_WORD: u32 = TAG_BASE | (TAG_NULL << TAG_TYPE_SHIFT);
const BOOL_FALSE_PAYLOAD: u32 = 0x2a5a0;
const BOOL_TRUE_PAYLOAD: u32 = BOOL_FALSE_PAYLOAD + 1;
const BOOL_FALSE_WORD: u32 = TAG_BASE | (TAG_BOOL << TAG_TYPE_SHIFT) | BOOL_FALSE_PAYLOAD;
const BOOL_TRUE_WORD: u32 = TAG_BASE | (TAG_BOOL << TAG_TYPE_SHIFT) | BOOL_TRUE_PAYLOAD;

/// Heap region offset and size relative to the scratch pointer passed to
/// `eval`.  The host must supply [`SCRATCH_BYTES`] bytes for any module that
/// uses the tagged heap; the heap is never addressed at an absolute linear
/// memory offset, so imported-memory hosts cannot collide with their own
/// allocations.
pub const HEAP_OFFSET: u32 = 256 * 1024;
pub const HEAP_SIZE_BYTES: u32 = 512 * 1024;
/// Offset of baked font lookup metadata relative to the scratch pointer.
pub const FONT_DATA_OFFSET: u32 = HEAP_OFFSET + HEAP_SIZE_BYTES;
/// Maximum bytes of baked font lookup metadata copied into the scratch region
/// per module.  Tables beyond this budget reject at compile time so the caller
/// keeps the VM fallback.
pub const MAX_BAKED_FONT_TABLE_BYTES: usize = 2 * 1024 * 1024;
/// Total caller-supplied scratch bytes needed by heap or baked-font programs.
pub const SCRATCH_BYTES: u32 = FONT_DATA_OFFSET + MAX_BAKED_FONT_TABLE_BYTES as u32;
const HEAP_BYTES: u32 = HEAP_SIZE_BYTES;
/// Mutable wasm global holding `scratch + HEAP_OFFSET`, set once at `eval`
/// entry so helpers and literal stores address the caller's heap safely.
const HEAP_GLOBAL: u32 = 0;
const EXEC_DEPTH_GLOBAL: u32 = 1;
const STOP_SAMPLE_GLOBAL: u32 = 2;
const RUNTIME_ERROR_GLOBAL: u32 = 3;
const LOOP_DEPTH_GLOBAL: u32 = 4;
const EXIT_TARGET_GLOBAL: u32 = 5;
const SNAPSHOT_DEPTH_GLOBAL: u32 = 6;
/// Mutable wasm global holding `scratch + FONT_DATA_OFFSET`.
const FONT_DATA_GLOBAL: u32 = 7;
/// Mutable wasm global holding the next runtime `ShowImage` id.
const IMAGE_COUNTER_GLOBAL: u32 = 8;
const FONT_CODE_GLOBAL_BASE: u32 = 9;
const MAX_PROC_CALL_DEPTH: u32 = 64;
const MAX_SNAPSHOT_DEPTH: u32 = 128;

/// `eval` result for exhausting the fixed host-command queue at runtime.
pub const EVAL_ERROR_COMMAND_QUEUE: i32 = 1;
/// `eval` result for exceeding the bounded runtime procedure recursion depth.
pub const EVAL_ERROR_RECURSION_DEPTH: i32 = 2;
/// `eval` result for a PostScript-mode runtime type error (for example
/// `exec`/`if`/`ifelse`/`loop`/`for`/`forall` over a non-procedure value, or
/// `exit` outside a dynamically dispatched loop).
pub const EVAL_ERROR_TYPE: i32 = 3;
/// `eval` result for a PostScript-mode undefined dynamic name.
pub const EVAL_ERROR_UNDEFINED: i32 = 4;
/// `eval` result for a failed runtime image decode through the host hook.
pub const EVAL_ERROR_IMAGE_DECODE: i32 = 5;
/// `eval` result for a PostScript file-table invalidaccess error.
pub const EVAL_ERROR_INVALID_ACCESS: i32 = 6;
/// `eval` result for a PostScript file-table rangecheck error.
pub const EVAL_ERROR_RANGE: i32 = 7;
/// `eval` result for a PostScript file-table limitcheck error.
pub const EVAL_ERROR_LIMIT: i32 = 8;
/// `eval` result for a malformed or bounded host import request.
pub const EVAL_ERROR_HOST_PROTOCOL: i32 = 9;
const NAME_LEN_TABLE: u32 = 1024;
const HEAP_OBJECT_BASE: u32 = 32 * 1024;
const MAX_NAME_IDS: u32 = (HEAP_OBJECT_BASE - NAME_LEN_TABLE) / 8;
const NAME_RANK_TABLE: u32 = NAME_LEN_TABLE + MAX_NAME_IDS * 4;

// Runtime header stored at heap offset 0.  All values are relative heap
// offsets except the counters.
const H_TOP: u32 = 0;
const H_DICT_DEPTH: u32 = 4;
const H_DICT_HANDLES: u32 = 8;
const MAX_DICTS: u32 = 64;
const H_SAVE_DEPTH: u32 = H_DICT_HANDLES + MAX_DICTS * 4;
const MAX_SAVES: u32 = 32;
const H_SAVE_FRAMES: u32 = H_SAVE_DEPTH + 4;
const H_UNDO_HEAD: u32 = H_SAVE_FRAMES + MAX_SAVES * 16;
const H_SAVE_NEXT: u32 = H_UNDO_HEAD + 4;
/// Reserved heap-header block where the optional host image decoder writes
/// `[image_id: u32, matrix: [f32; 6]]`.
const H_HOST_IMAGE_RESULT: u32 = H_SAVE_NEXT + 4;
const H_HEADER_END: u32 = H_HOST_IMAGE_RESULT + HOST_IMAGE_RESULT_BYTES;
const _: () = assert!(H_HEADER_END <= NAME_LEN_TABLE);
/// Sentinel dictionary key carrying the numeric handle id in a JIT file
/// handle.  It is outside every valid program name id.
const FILE_HANDLE_KEY_ID: u32 = 0x7fff_fffe;
const _: () = assert!(NAME_RANK_TABLE + MAX_NAME_IDS * 4 <= HEAP_OBJECT_BASE);

const SAVE_FRAME_BYTES: u32 = 16;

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

/// Explicit compilation options for the JIT emitter.
///
/// `mode` selects the host-command protocol.  [`VmMode::Type4`] preserves the
/// original numeric Type 4 contract (no graphics-state commands, matching the
/// VM's Type 4 suppression); [`VmMode::PostScript`] emits the same appended
/// state commands (`SaveState`/`RestoreState`, colour space/colour, line
/// state and `SetDash`) as the VM in PostScript mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompileOptions {
    pub memory: MemoryMode,
    pub instrument: bool,
    pub mode: VmMode,
    /// Emit `env.__torcular_ps_image_decode` when a runtime image dictionary
    /// cannot be baked and the host supplies a decoder.
    pub host_image_decode: bool,
    /// Emit `env.__torcular_ps_file_op` for PostScript file operators.
    pub host_file_table: bool,
}

impl CompileOptions {
    #[must_use]
    pub const fn type4(memory: MemoryMode) -> Self {
        Self {
            memory,
            instrument: false,
            mode: VmMode::Type4,
            host_image_decode: false,
            host_file_table: false,
        }
    }

    #[must_use]
    pub const fn postscript(memory: MemoryMode) -> Self {
        Self {
            memory,
            instrument: false,
            mode: VmMode::PostScript,
            host_image_decode: false,
            host_file_table: false,
        }
    }

    #[must_use]
    pub const fn instrumented(mut self) -> Self {
        self.instrument = true;
        self
    }

    #[must_use]
    pub const fn with_host_image_decode(mut self) -> Self {
        self.host_image_decode = true;
        self
    }

    #[must_use]
    pub const fn with_host_file_table(mut self) -> Self {
        self.host_file_table = true;
        self
    }
}

impl Default for CompileOptions {
    fn default() -> Self {
        Self::type4(MemoryMode::Owned)
    }
}

/// Maximum number of fonts compiled into one module's width metadata table.
const MAX_BAKED_FONTS: usize = 64;
const MAX_FONT_CODE_ENTRIES: usize = 1 << 20;

#[derive(Clone, Copy, Debug)]
struct WidthRun {
    start: u32,
    end: u32,
    width_bits: u32,
}

#[derive(Clone, Debug)]
struct BakedFont {
    id: u32,
    code_bytes: u8,
    vertical: bool,
    default_bits: u32,
    widths_len: u32,
    runs_offset: u32,
    runs_len: u32,
    overrides_offset: u32,
    overrides_len: u32,
    vertical_origins_offset: u32,
    vertical_origins_len: u32,
    horizontal_width_overrides_offset: u32,
    horizontal_width_overrides_len: u32,
    codespaces: Vec<CodespaceRange>,
    default_vertical_origin_y: f32,
    default_horizontal_width: f32,
}

#[derive(Clone, Debug, Default)]
struct BakedFonts {
    fonts: Vec<BakedFont>,
    data: Vec<u8>,
}

fn font_table_bytes(
    runs: usize,
    overrides: usize,
    origins: usize,
    horizontal: usize,
) -> Option<usize> {
    runs.checked_mul(12)?
        .checked_add(overrides.checked_mul(8)?)?
        .checked_add(origins.checked_mul(12)?)?
        .checked_add(horizontal.checked_mul(8)?)
}

fn bake_fonts(fonts: &[(u32, FontMetrics)]) -> Result<BakedFonts, Error> {
    let mut by_id = BTreeMap::new();
    for (id, metrics) in fonts {
        by_id.insert(*id, metrics);
    }
    if by_id.len() > MAX_BAKED_FONTS {
        return Err(Error::Unsupported(format!(
            "baked font table has {} fonts (limit {MAX_BAKED_FONTS})",
            by_id.len()
        )));
    }
    let mut baked = Vec::with_capacity(by_id.len());
    let mut data = Vec::new();
    let mut total_bytes = 0usize;
    for (id, metrics) in by_id {
        if !(1..=4).contains(&metrics.code_bytes) {
            return Err(Error::Unsupported(format!(
                "font {id} uses unsupported code shape {} (expected 1..=4)",
                metrics.code_bytes
            )));
        }
        for range in &metrics.codespaces {
            if !range.is_supported() {
                return Err(Error::Unsupported(format!(
                    "font {id} has an unsupported codespace range"
                )));
            }
        }
        if metrics.widths.len() > MAX_FONT_CODE_ENTRIES {
            return Err(Error::Unsupported(format!(
                "font {id} dense width table has {} entries (limit {MAX_FONT_CODE_ENTRIES})",
                metrics.widths.len()
            )));
        }
        let default_bits = metrics.default_width.to_bits();
        let mut runs: Vec<WidthRun> = Vec::new();
        let mut code = 0usize;
        while code < metrics.widths.len() {
            let bits = metrics.widths[code].to_bits();
            if bits == default_bits {
                code += 1;
                continue;
            }
            let start = code;
            code += 1;
            while code < metrics.widths.len() && metrics.widths[code].to_bits() == bits {
                code += 1;
            }
            runs.push(WidthRun {
                start: start as u32,
                end: code as u32,
                width_bits: bits,
            });
        }
        let widths_len = metrics.widths.len() as u32;
        let overrides: Vec<(u32, f32)> = metrics
            .width_overrides
            .iter()
            .copied()
            .filter(|&(code, width)| code >= widths_len && width.to_bits() != default_bits)
            .collect();
        let required = font_table_bytes(
            runs.len(),
            overrides.len(),
            metrics.vertical_origins.len(),
            metrics.horizontal_width_overrides.len(),
        )
        .ok_or_else(|| Error::Unsupported(format!("font {id} table size overflows")))?;
        if total_bytes.saturating_add(required) > MAX_BAKED_FONT_TABLE_BYTES {
            return Err(Error::Unsupported(format!(
                "baked font metadata needs {} bytes (limit {MAX_BAKED_FONT_TABLE_BYTES})",
                total_bytes.saturating_add(required)
            )));
        }
        total_bytes += required;
        let runs_offset = data.len() as u32;
        for run in &runs {
            data.extend_from_slice(&run.start.to_le_bytes());
            data.extend_from_slice(&run.end.to_le_bytes());
            data.extend_from_slice(&run.width_bits.to_le_bytes());
        }
        let overrides_offset = data.len() as u32;
        for &(code, width) in &overrides {
            data.extend_from_slice(&code.to_le_bytes());
            data.extend_from_slice(&width.to_bits().to_le_bytes());
        }
        let vertical_origins_offset = data.len() as u32;
        for &(code, x, y) in &metrics.vertical_origins {
            data.extend_from_slice(&code.to_le_bytes());
            data.extend_from_slice(&x.to_bits().to_le_bytes());
            data.extend_from_slice(&y.to_bits().to_le_bytes());
        }
        let horizontal_width_overrides_offset = data.len() as u32;
        for &(code, width) in &metrics.horizontal_width_overrides {
            data.extend_from_slice(&code.to_le_bytes());
            data.extend_from_slice(&width.to_bits().to_le_bytes());
        }
        if data.len() != total_bytes || data.len() > MAX_BAKED_FONT_TABLE_BYTES {
            return Err(Error::Unsupported(format!(
                "baked font metadata exceeds the {MAX_BAKED_FONT_TABLE_BYTES}-byte limit"
            )));
        }
        baked.push(BakedFont {
            id,
            code_bytes: metrics.code_bytes,
            vertical: metrics.vertical,
            default_bits,
            widths_len,
            runs_offset,
            runs_len: runs.len() as u32,
            overrides_offset,
            overrides_len: overrides.len() as u32,
            vertical_origins_offset,
            vertical_origins_len: metrics.vertical_origins.len() as u32,
            horizontal_width_overrides_offset,
            horizontal_width_overrides_len: metrics.horizontal_width_overrides.len() as u32,
            codespaces: metrics.codespaces.clone(),
            default_vertical_origin_y: metrics.default_vertical_origin_y,
            default_horizontal_width: metrics.default_horizontal_width,
        });
    }
    Ok(BakedFonts { fonts: baked, data })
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
    /// Image table entries baked from statically known PostScript `image`
    /// dictionaries.  Register these with the host before executing the
    /// module; `ShowImage` commands reference these ids.
    pub images: Vec<(u32, ImageSpec)>,
    /// Program name table indexed by JIT name id, for hosts decoding a
    /// runtime dictionary through the optional image hook.
    pub names: Vec<String>,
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
    compile_with_mode(source, inputs, outputs, memory, VmMode::Type4)
}

/// Parse source and emit a module with an explicit host-command protocol.
pub fn compile_with_mode(
    source: &str,
    inputs: usize,
    outputs: usize,
    memory: MemoryMode,
    mode: VmMode,
) -> Result<Compiled, Error> {
    compile_with_mode_and_fonts(source, inputs, outputs, memory, mode, &[])
}

/// Parse source and emit a module with baked font metrics for `show`.
pub fn compile_with_fonts(
    source: &str,
    inputs: usize,
    outputs: usize,
    memory: MemoryMode,
    fonts: &[(u32, FontMetrics)],
) -> Result<Compiled, Error> {
    compile_with_mode_and_fonts(source, inputs, outputs, memory, VmMode::Type4, fonts)
}

/// Parse source and emit a module with an explicit host-command protocol and
/// baked font metrics for `show`.
pub fn compile_with_mode_and_fonts(
    source: &str,
    inputs: usize,
    outputs: usize,
    memory: MemoryMode,
    mode: VmMode,
    fonts: &[(u32, FontMetrics)],
) -> Result<Compiled, Error> {
    let (tokens, spans) = crate::ps_vm::parse_ps_program_spanned(source)
        .map_err(|error| Error::Parse(error.to_string()))?;
    let program = crate::ps_ir::compile_tokens_with_spans(&tokens, Some(&spans)).optimize();
    compile_ir_for_mode_with_fonts(&program, inputs, outputs, memory, mode, fonts)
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
    compile_tokens_with_mode(tokens, inputs, outputs, memory, VmMode::Type4)
}

pub fn compile_tokens_with_mode(
    tokens: &[Token],
    inputs: usize,
    outputs: usize,
    memory: MemoryMode,
    mode: VmMode,
) -> Result<Compiled, Error> {
    compile_tokens_with_mode_and_fonts(tokens, inputs, outputs, memory, mode, &[])
}

/// Emit a module for parsed tokens with baked font metrics for `show`.
pub fn compile_tokens_with_fonts(
    tokens: &[Token],
    inputs: usize,
    outputs: usize,
    memory: MemoryMode,
    fonts: &[(u32, FontMetrics)],
) -> Result<Compiled, Error> {
    compile_tokens_with_mode_and_fonts(tokens, inputs, outputs, memory, VmMode::Type4, fonts)
}

/// Emit a module for parsed tokens with an explicit host-command protocol and
/// baked font metrics for `show`.
pub fn compile_tokens_with_mode_and_fonts(
    tokens: &[Token],
    inputs: usize,
    outputs: usize,
    memory: MemoryMode,
    mode: VmMode,
    fonts: &[(u32, FontMetrics)],
) -> Result<Compiled, Error> {
    let program = crate::ps_ir::compile_tokens(tokens).optimize();
    compile_ir_for_mode_with_fonts(&program, inputs, outputs, memory, mode, fonts)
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
    compile_ir_for_mode(program, inputs, outputs, memory, VmMode::Type4)
}

/// Emit a module for a shared program with baked font metrics for `show`.
pub fn compile_ir_with_fonts(
    program: &PsProgram,
    inputs: usize,
    outputs: usize,
    memory: MemoryMode,
    fonts: &[(u32, FontMetrics)],
) -> Result<Compiled, Error> {
    compile_ir_for_mode_with_fonts(program, inputs, outputs, memory, VmMode::Type4, fonts)
}

/// Emit a module for a shared program with an explicit host-command mode.
/// [`VmMode::Type4`] keeps the numeric function contract; [`VmMode::PostScript`]
/// emits the page state command stream.
pub fn compile_ir_for_mode(
    program: &PsProgram,
    inputs: usize,
    outputs: usize,
    memory: MemoryMode,
    mode: VmMode,
) -> Result<Compiled, Error> {
    compile_ir_for_mode_with_fonts(program, inputs, outputs, memory, mode, &[])
}

/// Emit a module for a shared program with an explicit host-command mode and
/// baked font metrics for `show`.
pub fn compile_ir_for_mode_with_fonts(
    program: &PsProgram,
    inputs: usize,
    outputs: usize,
    memory: MemoryMode,
    mode: VmMode,
    fonts: &[(u32, FontMetrics)],
) -> Result<Compiled, Error> {
    compile_ir_with_compile_options_and_fonts(
        program,
        inputs,
        outputs,
        CompileOptions {
            memory,
            instrument: false,
            mode,
            host_image_decode: false,
            host_file_table: false,
        },
        fonts,
    )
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
    compile_ir_with_compile_options(
        program,
        inputs,
        outputs,
        CompileOptions {
            memory,
            instrument,
            mode: VmMode::Type4,
            host_image_decode: false,
            host_file_table: false,
        },
    )
}

/// Emit a module from explicit [`CompileOptions`] (memory, instrumentation
/// and host-command mode).  Existing helpers delegate here with Type 4 mode.
pub fn compile_ir_with_compile_options(
    program: &PsProgram,
    inputs: usize,
    outputs: usize,
    options: CompileOptions,
) -> Result<Compiled, Error> {
    compile_ir_with_compile_options_and_fonts(program, inputs, outputs, options, &[])
}

/// Emit a module from explicit options while baking host-resolved font metrics
/// for `show` and statically known `setfont` operands.
pub fn compile_ir_with_compile_options_and_fonts(
    program: &PsProgram,
    inputs: usize,
    outputs: usize,
    options: CompileOptions,
    fonts: &[(u32, FontMetrics)],
) -> Result<Compiled, Error> {
    compile_ir_with_compile_options_fonts_and_decoder(
        program, inputs, outputs, options, fonts, None,
    )
}

/// Emit a module with explicit options, baked fonts and an optional
/// host image-decoder hook used while baking image dictionaries.
pub fn compile_ir_with_compile_options_fonts_and_decoder(
    program: &PsProgram,
    inputs: usize,
    outputs: usize,
    options: CompileOptions,
    fonts: &[(u32, FontMetrics)],
    image_decoder: Option<Arc<dyn Fn(&PsDict) -> Option<ImageSpec>>>,
) -> Result<Compiled, Error> {
    let memory = options.memory;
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
    let has_file_operators =
        options.mode == VmMode::PostScript && postscript_file_operator(program).is_some();
    if has_file_operators && !options.host_file_table {
        if let Some(operator) = postscript_file_operator(program) {
            return Err(Error::Unsupported(format!(
                "operator \"{operator}\" requires the VM file-table host interface"
            )));
        }
    }
    let baked_images = bake_image_sites(
        program,
        options.mode,
        inputs,
        options.host_image_decode,
        image_decoder,
    )?;
    let uses_host_image_import = baked_images.needs_host_image_import();
    let file_names = options.mode == VmMode::PostScript
        && options.host_file_table
        && program_has_file_operator_name(program);
    let uses_host_file_import = options.mode == VmMode::PostScript
        && options.host_file_table
        && (has_file_operators || file_names);
    let extra_imports = u32::from(uses_host_image_import) + u32::from(uses_host_file_import);
    let host_image_import = uses_host_image_import.then_some(7u32);
    let host_file_import =
        uses_host_file_import.then_some(7u32 + u32::from(uses_host_image_import));
    let uses_show = program_uses_show(program);
    let uses_setfont = program_uses_setfont(program);
    let baked = if uses_show || uses_setfont {
        bake_fonts(fonts)?
    } else {
        BakedFonts::default()
    };

    let mut compiler = Compiler::new(
        program,
        inputs,
        outputs,
        options,
        &baked,
        &baked_images,
        (extra_imports, host_image_import, host_file_import),
    );
    let mut state = vec![Slot::Number(None); inputs];

    compiler.emit_program();
    compiler.compile_proc(program.entry(), &mut state)?;
    compiler.emit_loop_tail();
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
    if compiler.heap_state {
        let mut name_count = 0u32;
        while program.name(name_count).is_some() {
            name_count += 1;
        }
        if name_count > MAX_NAME_IDS {
            return Err(Error::Unsupported(format!(
                "program has {name_count} names (limit {MAX_NAME_IDS}) for the tagged JIT heap"
            )));
        }
    }
    if compiler.command_sites > JIT_HOST_COMMAND_CAPACITY {
        return Err(Error::Unsupported(format!(
            "program can emit {} host commands (JIT queue capacity {JIT_HOST_COMMAND_CAPACITY})",
            compiler.command_sites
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
        images: baked_images.images,
        names: program_name_table(program),
    })
}

fn program_name_table(program: &PsProgram) -> Vec<String> {
    let mut names = Vec::new();
    let mut name_id = 0u32;
    while let Some(name) = program.name(name_id) {
        names.push(name.to_string());
        name_id += 1;
    }
    names
}

fn program_has_file_operator_name(program: &PsProgram) -> bool {
    let mut name_id = 0u32;
    while let Some(name) = program.name(name_id) {
        if is_postscript_file_operator(name) {
            return true;
        }
        name_id += 1;
    }
    false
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
    compile_page_content_with_mode(program, inputs, outputs, memory, context, VmMode::Type4)
}

/// Compiles JIT-target [`PageContent`] with an explicit host-command mode.
/// The mode is stored in the `PSPC` header, so both embedded wasm bytes and
/// lazy recompilation from the embedded IR preserve the page protocol.
pub fn compile_page_content_with_mode(
    program: Arc<PsProgram>,
    inputs: usize,
    outputs: usize,
    memory: MemoryMode,
    context: ContextRegisters,
    mode: VmMode,
) -> Result<PageContent, Error> {
    compile_page_content_with_mode_and_fonts(program, inputs, outputs, memory, context, mode, &[])
}

/// Compiles a JIT-target [`PageContent`] with baked font metrics for `show`
/// in the default Type 4 mode.
pub fn compile_page_content_with_fonts(
    program: Arc<PsProgram>,
    inputs: usize,
    outputs: usize,
    memory: MemoryMode,
    context: ContextRegisters,
    fonts: &[(u32, FontMetrics)],
) -> Result<PageContent, Error> {
    compile_page_content_with_mode_and_fonts(
        program,
        inputs,
        outputs,
        memory,
        context,
        VmMode::Type4,
        fonts,
    )
}

/// Compiles a JIT-target [`PageContent`] with an explicit host-command mode
/// and baked font metrics.  The fonts are stored on the returned content so a
/// lazy restore can recompile from the embedded IR.
pub fn compile_page_content_with_mode_and_fonts(
    program: Arc<PsProgram>,
    inputs: usize,
    outputs: usize,
    memory: MemoryMode,
    context: ContextRegisters,
    mode: VmMode,
    fonts: &[(u32, FontMetrics)],
) -> Result<PageContent, Error> {
    let Compiled { bytes, images, .. } =
        compile_ir_for_mode_with_fonts(&program, inputs, outputs, memory, mode, fonts)?;
    let state = JitPageState::new(inputs, outputs, memory == MemoryMode::Imported, Some(bytes))
        .map_err(|error| Error::BadArity(error.0))?;
    let content =
        PageContent::from_jit_with_mode(program, context, state, mode).with_fonts(fonts.to_vec());
    Ok(if images.is_empty() {
        content
    } else {
        content.with_images(images)
    })
}

/// Compiles JIT-target page content from an existing [`PageContent`]'s
/// program, mode, context and font table.
pub fn compile_page_content_from_content(
    content: &PageContent,
    inputs: usize,
    outputs: usize,
    memory: MemoryMode,
) -> Result<PageContent, Error> {
    let mut compiled = compile_page_content_with_mode_and_fonts(
        content.shared_program(),
        inputs,
        outputs,
        memory,
        content.context().clone(),
        content.mode(),
        content.fonts(),
    )?;
    if !content.images().is_empty() {
        compiled = compiled.with_images(content.images().to_vec());
    }
    Ok(compiled)
}

/// Restores a JIT-target [`PageContent`].  Uses the embedded compiled wasm
/// bytes when present; otherwise recompiles from the embedded shared IR and
/// the content's font table.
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
            images: content.images().to_vec(),
            names: program_name_table(content.program()),
        });
    }
    let mut compiled = compile_ir_for_mode_with_fonts(
        content.program(),
        state.inputs(),
        state.outputs(),
        memory,
        content.mode(),
        content.fonts(),
    )?;
    if !content.images().is_empty() {
        compiled.images = content.images().to_vec();
    }
    Ok(compiled)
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
            | OpCode::SetDash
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
            | OpCode::SetFillAlpha
            | OpCode::SetStrokeAlpha
            | OpCode::SetBlendMode
            | OpCode::SetTextRenderMode
            | OpCode::CurrentFillAlpha
            | OpCode::CurrentStrokeAlpha
            | OpCode::CurrentBlendMode
            | OpCode::CurrentTextRenderMode
            | OpCode::FillStroke
            | OpCode::EofillStroke
            | OpCode::BeginGroup
            | OpCode::EndGroup
            | OpCode::SetSoftMask
            | OpCode::ClearSoftMask
            | OpCode::SetFillPattern
            | OpCode::SetStrokePattern
            | OpCode::SetFillShading
            | OpCode::SetStrokeShading
            | OpCode::ShowShading
            | OpCode::EndText
            | OpCode::SetFillProfile
            | OpCode::SetStrokeProfile
            | OpCode::SetRenderIntent
            | OpCode::SetBlackPoint
            | OpCode::BeginGroupMeta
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
    program_uses_showimageid(program)
        || program_uses_image_operator(program)
        || program_names_any(program, op_uses_host_state)
}

fn op_uses_heap(op: OpCode) -> bool {
    matches!(
        op,
        OpCode::Dict
            | OpCode::Begin
            | OpCode::End
            | OpCode::Def
            | OpCode::Load
            | OpCode::Where
            | OpCode::Known
            | OpCode::Get
            | OpCode::Put
            | OpCode::Currentdict
            | OpCode::Countdictstack
            | OpCode::Cleardictstack
            | OpCode::Save
            | OpCode::Restore
            | OpCode::Store
            | OpCode::Undef
            | OpCode::Maxlength
            | OpCode::Length
            | OpCode::LeftArray
            | OpCode::RightArray
            | OpCode::LeftDict
            | OpCode::RightDict
            | OpCode::Array
    )
}

fn program_uses_heap(program: &PsProgram) -> bool {
    for proc in 0..program.proc_count() as u32 {
        for inst in program.instructions(proc) {
            match inst.decode() {
                InstKind::LiteralName(_) | InstKind::String(_) => return true,
                InstKind::Op(op) if op_uses_heap(op) => return true,
                _ => {}
            }
        }
    }
    false
}

fn program_names_any(program: &PsProgram, predicate: impl Fn(OpCode) -> bool) -> bool {
    let mut name_id = 0u32;
    while let Some(name) = program.name(name_id) {
        if OpCode::from_name(name).is_some_and(&predicate) {
            return true;
        }
        name_id += 1;
    }
    false
}

fn program_uses_show(program: &PsProgram) -> bool {
    for proc in 0..program.proc_count() as u32 {
        for inst in program.instructions(proc) {
            if let InstKind::Op(op) = inst.decode() {
                if op == OpCode::Show {
                    return true;
                }
            }
        }
    }
    program_names_any(program, |op| op == OpCode::Show)
}

fn program_uses_setfont(program: &PsProgram) -> bool {
    for proc in 0..program.proc_count() as u32 {
        for inst in program.instructions(proc) {
            if let InstKind::Op(op) = inst.decode() {
                if op == OpCode::SetFont {
                    return true;
                }
            }
        }
    }
    program_names_any(program, |op| op == OpCode::SetFont)
}

fn program_uses_image_operator(program: &PsProgram) -> bool {
    for proc in 0..program.proc_count() as u32 {
        for inst in program.instructions(proc) {
            if let InstKind::Name(id) = inst.decode() {
                if program.name(id) == Some("image") {
                    return true;
                }
            }
        }
    }
    false
}

#[derive(Clone, Debug, PartialEq)]
enum StaticImageValue {
    Number(f32),
    Bool(bool),
    Null,
    Name(u32),
    String(usize),
    Array(usize),
    Dict(usize),
    Unknown,
    RuntimeNumber,
    RuntimeInteger,
    RuntimeBool,
}

#[derive(Clone, Debug, PartialEq)]
enum ImageAbsValue {
    Static(StaticImageValue),
    Mark,
    Proc(u32),
    Save(usize),
    Choice(Vec<ImageAbsValue>),
}

#[derive(Clone, Debug, Default, PartialEq)]
struct ImageArena {
    strings: Vec<Vec<u8>>,
    arrays: Vec<Vec<ImageAbsValue>>,
    dicts: Vec<Vec<(u32, ImageAbsValue)>>,
}

impl ImageArena {
    fn add_string(&mut self, bytes: Vec<u8>) -> usize {
        let id = self.strings.len();
        self.strings.push(bytes);
        id
    }

    fn add_array(&mut self, values: Vec<ImageAbsValue>) -> usize {
        let id = self.arrays.len();
        self.arrays.push(values);
        id
    }

    fn add_dict(&mut self, entries: Vec<(u32, ImageAbsValue)>) -> usize {
        let id = self.dicts.len();
        self.dicts.push(entries);
        id
    }

    fn dict_insert(&mut self, dict: usize, key: u32, value: ImageAbsValue) {
        let Some(entries) = self.dicts.get_mut(dict) else {
            return;
        };
        if let Some(entry) = entries.iter_mut().find(|(candidate, _)| *candidate == key) {
            entry.1 = value;
        } else {
            entries.push((key, value));
        }
    }

    fn dict_remove(&mut self, dict: usize, key: u32) {
        if let Some(entries) = self.dicts.get_mut(dict) {
            entries.retain(|(candidate, _)| *candidate != key);
        }
    }

    fn dict_get(&self, dict: usize, key: u32) -> Option<&ImageAbsValue> {
        self.dicts
            .get(dict)?
            .iter()
            .find(|(candidate, _)| *candidate == key)
            .map(|(_, value)| value)
    }
}

#[derive(Clone)]
struct ArenaRemap {
    strings: Vec<(usize, usize)>,
    arrays: Vec<(usize, usize)>,
    dicts: Vec<(usize, usize)>,
}

fn remap_id(map: &[(usize, usize)], id: usize) -> usize {
    map.iter()
        .find(|(old, _)| *old == id)
        .map_or(id, |(_, new)| *new)
}

fn value_references_changed(
    value: &ImageAbsValue,
    strings: &[bool],
    arrays: &[bool],
    dicts: &[bool],
) -> bool {
    match value {
        ImageAbsValue::Static(StaticImageValue::String(id)) => {
            strings.get(*id).copied().unwrap_or(false)
        }
        ImageAbsValue::Static(StaticImageValue::Array(id)) => {
            arrays.get(*id).copied().unwrap_or(false)
        }
        ImageAbsValue::Static(StaticImageValue::Dict(id)) => {
            dicts.get(*id).copied().unwrap_or(false)
        }
        ImageAbsValue::Choice(values) => values
            .iter()
            .any(|inner| value_references_changed(inner, strings, arrays, dicts)),
        _ => false,
    }
}

impl ArenaRemap {
    fn identity() -> Self {
        Self {
            strings: Vec::new(),
            arrays: Vec::new(),
            dicts: Vec::new(),
        }
    }

    fn remap_static(&self, value: &StaticImageValue) -> StaticImageValue {
        match value {
            StaticImageValue::String(id) => StaticImageValue::String(remap_id(&self.strings, *id)),
            StaticImageValue::Array(id) => StaticImageValue::Array(remap_id(&self.arrays, *id)),
            StaticImageValue::Dict(id) => StaticImageValue::Dict(remap_id(&self.dicts, *id)),
            other => other.clone(),
        }
    }

    fn remap_value(&self, value: &ImageAbsValue) -> ImageAbsValue {
        match value {
            ImageAbsValue::Static(value) => ImageAbsValue::Static(self.remap_static(value)),
            ImageAbsValue::Choice(values) => {
                ImageAbsValue::Choice(values.iter().map(|v| self.remap_value(v)).collect())
            }
            ImageAbsValue::Mark => ImageAbsValue::Mark,
            ImageAbsValue::Proc(proc) => ImageAbsValue::Proc(*proc),
            ImageAbsValue::Save(save) => ImageAbsValue::Save(*save),
        }
    }
}

impl ImageArena {
    fn import_branch_general(&mut self, base: &Self, branch: &Self) -> ArenaRemap {
        let mut changed_strings = vec![false; base.strings.len()];
        let mut changed_arrays = vec![false; base.arrays.len()];
        let mut changed_dicts = vec![false; base.dicts.len()];
        for index in 0..base.strings.len() {
            if branch.strings.get(index) != Some(&base.strings[index]) {
                changed_strings[index] = true;
            }
        }
        for index in 0..base.arrays.len() {
            if branch.arrays.get(index) != Some(&base.arrays[index]) {
                changed_arrays[index] = true;
            }
        }
        for index in 0..base.dicts.len() {
            if branch.dicts.get(index) != Some(&base.dicts[index]) {
                changed_dicts[index] = true;
            }
        }
        loop {
            let mut changed = false;
            for index in 0..base.arrays.len() {
                if !changed_arrays[index]
                    && branch.arrays.get(index).is_some_and(|items| {
                        items.iter().any(|item| {
                            value_references_changed(
                                item,
                                &changed_strings,
                                &changed_arrays,
                                &changed_dicts,
                            )
                        })
                    })
                {
                    changed_arrays[index] = true;
                    changed = true;
                }
            }
            for index in 0..base.dicts.len() {
                if !changed_dicts[index]
                    && branch.dicts.get(index).is_some_and(|entries| {
                        entries.iter().any(|(_, item)| {
                            value_references_changed(
                                item,
                                &changed_strings,
                                &changed_arrays,
                                &changed_dicts,
                            )
                        })
                    })
                {
                    changed_dicts[index] = true;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let copy_strings: Vec<usize> = (0..base.strings.len())
            .filter(|index| changed_strings[*index])
            .chain(base.strings.len()..branch.strings.len())
            .collect();
        let copy_arrays: Vec<usize> = (0..base.arrays.len())
            .filter(|index| changed_arrays[*index])
            .chain(base.arrays.len()..branch.arrays.len())
            .collect();
        let copy_dicts: Vec<usize> = (0..base.dicts.len())
            .filter(|index| changed_dicts[*index])
            .chain(base.dicts.len()..branch.dicts.len())
            .collect();
        let mut remap = ArenaRemap::identity();
        for id in copy_strings {
            let new_id = self.strings.len();
            remap.strings.push((id, new_id));
            self.strings.push(Vec::new());
        }
        for id in copy_arrays {
            let new_id = self.arrays.len();
            remap.arrays.push((id, new_id));
            self.arrays.push(Vec::new());
        }
        for id in copy_dicts {
            let new_id = self.dicts.len();
            remap.dicts.push((id, new_id));
            self.dicts.push(Vec::new());
        }
        for (id, new_id) in &remap.strings {
            self.strings[*new_id] = branch.strings[*id].clone();
        }
        for (id, new_id) in &remap.arrays {
            self.arrays[*new_id] = branch.arrays[*id]
                .iter()
                .map(|value| remap.remap_value(value))
                .collect();
        }
        for (id, new_id) in &remap.dicts {
            self.dicts[*new_id] = branch.dicts[*id]
                .iter()
                .map(|(key, value)| (*key, remap.remap_value(value)))
                .collect();
        }
        remap
    }
}

const IMAGE_HASH_OFFSET: u32 = 0x811c_9dc5;
const IMAGE_HASH_PRIME: u32 = 0x0100_0193;
const IMAGE_HASH_DEPTH_LIMIT: u32 = 32;
const IMAGE_HASH_DEPTH_VALUE: u32 = 0x9e37_79b9;
const MAX_FIXED_IMAGES: usize = 1024;

fn image_hash_step(hash: u32, value: u32) -> u32 {
    (hash ^ value).wrapping_mul(IMAGE_HASH_PRIME)
}

fn static_image_value_hash(
    arena: &ImageArena,
    value: &StaticImageValue,
    depth: u32,
) -> Option<u32> {
    if depth > IMAGE_HASH_DEPTH_LIMIT {
        return Some(IMAGE_HASH_DEPTH_VALUE);
    }
    match value {
        StaticImageValue::Number(number) => {
            let mut hash = image_hash_step(IMAGE_HASH_OFFSET, 0x01);
            hash = image_hash_step(hash, number.to_bits());
            Some(hash)
        }
        StaticImageValue::Bool(flag) => {
            let mut hash = image_hash_step(IMAGE_HASH_OFFSET, 0x02);
            hash = image_hash_step(hash, u32::from(*flag));
            Some(hash)
        }
        StaticImageValue::Name(id) => {
            let mut hash = image_hash_step(IMAGE_HASH_OFFSET, 0x03);
            hash = image_hash_step(hash, *id);
            Some(hash)
        }
        StaticImageValue::String(id) => {
            let bytes = arena.strings.get(*id)?;
            let mut hash = image_hash_step(IMAGE_HASH_OFFSET, 0x04);
            hash = image_hash_step(hash, bytes.len() as u32);
            for byte in bytes {
                hash = image_hash_step(hash, u32::from(*byte));
            }
            Some(hash)
        }
        StaticImageValue::Array(id) => {
            let items = arena.arrays.get(*id)?;
            let mut hash = image_hash_step(IMAGE_HASH_OFFSET, 0x05);
            hash = image_hash_step(hash, items.len() as u32);
            for item in items {
                let ImageAbsValue::Static(item) = item else {
                    return None;
                };
                hash = image_hash_step(hash, static_image_value_hash(arena, item, depth + 1)?);
            }
            Some(hash)
        }
        StaticImageValue::Dict(id) => {
            let entries = arena.dicts.get(*id)?;
            let mut hash = image_hash_step(IMAGE_HASH_OFFSET, 0x06);
            hash = image_hash_step(hash, entries.len() as u32);
            let mut acc = 0u32;
            for (key, value) in entries {
                let ImageAbsValue::Static(value) = value else {
                    return None;
                };
                let mut entry_hash = image_hash_step(IMAGE_HASH_OFFSET, *key);
                entry_hash = image_hash_step(
                    entry_hash,
                    static_image_value_hash(arena, value, depth + 1)?,
                );
                acc = acc.wrapping_add(entry_hash);
            }
            hash = image_hash_step(hash, acc);
            Some(hash)
        }
        StaticImageValue::Null => Some(image_hash_step(IMAGE_HASH_OFFSET, 0x07)),
        StaticImageValue::Unknown
        | StaticImageValue::RuntimeNumber
        | StaticImageValue::RuntimeInteger
        | StaticImageValue::RuntimeBool => None,
    }
}

fn image_abs_value_hash(arena: &ImageArena, value: &ImageAbsValue) -> Option<u32> {
    let ImageAbsValue::Static(value) = value else {
        return None;
    };
    static_image_value_hash(arena, value, 0)
}

fn image_matrices_equal(left: Option<[f32; 6]>, right: Option<[f32; 6]>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left
            .iter()
            .zip(right.iter())
            .all(|(left, right)| left.to_bits() == right.to_bits()),
        (None, None) => true,
        _ => false,
    }
}

fn image_abs_value_same(left: &ImageAbsValue, right: &ImageAbsValue) -> bool {
    match (left, right) {
        (
            ImageAbsValue::Static(StaticImageValue::Number(left)),
            ImageAbsValue::Static(StaticImageValue::Number(right)),
        ) => left.to_bits() == right.to_bits(),
        _ => left == right,
    }
}

#[derive(Clone, Debug, PartialEq)]
struct ImageSiteObservation {
    hash: u32,
    spec: ImageSpec,
    matrix: Option<[f32; 6]>,
}

#[derive(Clone, Debug, PartialEq)]
struct DynamicImageVariant {
    hash: u32,
    image_id: u32,
    matrix: Option<[f32; 6]>,
}

#[derive(Clone, Debug)]
enum BakedImageSite {
    /// Static `/ImageMatrix` values, or `None` to read the live CTM registers.
    /// The runtime image id is allocated from `IMAGE_COUNTER_GLOBAL`.
    Spec { matrix: Option<[f32; 6]> },
    /// A fixed baked image id (used when alternative runtime specs required a
    /// distinct id mapping).
    Fixed {
        image_id: u32,
        matrix: Option<[f32; 6]>,
    },
    /// Runtime dictionary dispatch over pre-baked alternatives.  When
    /// `host_fallback` is set, a runtime dictionary whose hash has no baked
    /// variant is sent to the optional host image decoder.
    Dynamic {
        variants: Vec<DynamicImageVariant>,
        host_fallback: bool,
    },
    /// A runtime image site delegated to the optional host image decoder.
    /// Non-dictionary operands keep the VM's no-op/type-error split.
    HostDecode,
    /// A statically known non-dictionary operand: a no-op in Type 4 and a
    /// runtime type error in PostScript mode.
    NonDictionary,
    /// No operand was present on the operand stack.
    EmptyStack,
}

#[derive(Clone, Debug, Default)]
struct BakedImages {
    sites: BTreeMap<(u32, u32), BakedImageSite>,
    images: Vec<(u32, ImageSpec)>,
    observations: BTreeMap<(u32, u32), Vec<ImageSiteObservation>>,
    host_fallback_sites: BTreeSet<(u32, u32)>,
    non_dict_sites: BTreeSet<(u32, u32)>,
    fixed_mode: bool,
}

impl BakedImages {
    fn needs_host_image_import(&self) -> bool {
        !self.host_fallback_sites.is_empty()
            || self.sites.values().any(|site| {
                matches!(
                    site,
                    BakedImageSite::HostDecode
                        | BakedImageSite::Dynamic {
                            host_fallback: true,
                            ..
                        }
                )
            })
    }

    fn normalize_fixed_sites(&mut self) -> Result<(), Error> {
        let mut specs: Vec<ImageSpec> = Vec::new();
        let mut site_variants: BTreeMap<(u32, u32), Vec<DynamicImageVariant>> = BTreeMap::new();
        for (site, observations) in &self.observations {
            if !matches!(self.sites.get(site), Some(BakedImageSite::Spec { .. })) {
                continue;
            }
            let mut variants: Vec<DynamicImageVariant> = Vec::new();
            for observation in observations {
                let image_id = if let Some(index) =
                    specs.iter().position(|spec| spec == &observation.spec)
                {
                    index as u32 + 1
                } else {
                    if specs.len() >= MAX_FIXED_IMAGES {
                        return Err(Error::Unsupported(
                            "operator \"image\": baked alternative image table exceeds the bounded limit"
                                .to_string(),
                        ));
                    }
                    specs.push(observation.spec.clone());
                    specs.len() as u32
                };
                let variant = DynamicImageVariant {
                    hash: observation.hash,
                    image_id,
                    matrix: observation.matrix,
                };
                if !variants.contains(&variant) {
                    variants.push(variant);
                }
            }
            if variants.len() > 1 {
                let mut deduped: Vec<DynamicImageVariant> = Vec::new();
                for variant in variants {
                    if deduped.iter().any(|existing| existing.hash == variant.hash) {
                        continue;
                    }
                    deduped.push(variant);
                }
                variants = deduped;
            }
            site_variants.insert(*site, variants);
        }
        let sites: Vec<(u32, u32)> = self.sites.keys().copied().collect();
        for site in sites {
            let entry = self.sites.get(&site).cloned();
            match entry {
                Some(BakedImageSite::Spec { .. }) => {
                    let Some(variants) = site_variants.remove(&site) else {
                        return Err(Error::Unsupported(
                            "operator \"image\": baked site has no image variant observations"
                                .to_string(),
                        ));
                    };
                    let host_fallback = self.host_fallback_sites.contains(&site);
                    let mixed_non_dict = self.non_dict_sites.contains(&site);
                    let replacement = if variants.len() == 1 && !host_fallback && !mixed_non_dict {
                        BakedImageSite::Fixed {
                            image_id: variants[0].image_id,
                            matrix: variants[0].matrix,
                        }
                    } else {
                        BakedImageSite::Dynamic {
                            variants,
                            host_fallback,
                        }
                    };
                    self.sites.insert(site, replacement);
                }
                _ => {}
            }
        }
        self.images = specs
            .into_iter()
            .enumerate()
            .map(|(index, spec)| (index as u32 + 1, spec))
            .collect();
        Ok(())
    }
}

fn static_image_value_known(arena: &ImageArena, value: &StaticImageValue, depth: usize) -> bool {
    if depth > 64 {
        return false;
    }
    match value {
        StaticImageValue::Number(_)
        | StaticImageValue::Bool(_)
        | StaticImageValue::Null
        | StaticImageValue::Name(_) => true,
        StaticImageValue::String(id) => arena.strings.get(*id).is_some(),
        StaticImageValue::Array(id) => arena.arrays.get(*id).is_some_and(|items| {
            items
                .iter()
                .all(|item| image_abs_value_known(arena, item, depth + 1))
        }),
        StaticImageValue::Dict(id) => arena.dicts.get(*id).is_some_and(|entries| {
            entries
                .iter()
                .all(|(_, value)| image_abs_value_known(arena, value, depth + 1))
        }),
        StaticImageValue::Unknown
        | StaticImageValue::RuntimeNumber
        | StaticImageValue::RuntimeInteger
        | StaticImageValue::RuntimeBool => false,
    }
}

fn image_abs_value_known(arena: &ImageArena, value: &ImageAbsValue, depth: usize) -> bool {
    match value {
        ImageAbsValue::Static(value) => static_image_value_known(arena, value, depth),
        ImageAbsValue::Mark
        | ImageAbsValue::Proc(_)
        | ImageAbsValue::Save(_)
        | ImageAbsValue::Choice(_) => false,
    }
}

fn static_image_value_number(value: &StaticImageValue) -> Option<f32> {
    match value {
        StaticImageValue::Number(number) => Some(*number),
        StaticImageValue::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
        _ => None,
    }
}

fn image_abs_value_to_vm(
    program: &PsProgram,
    arena: &ImageArena,
    value: &ImageAbsValue,
    depth: usize,
) -> Option<crate::ps_vm::Value> {
    let ImageAbsValue::Static(value) = value else {
        return None;
    };
    Some(match value {
        StaticImageValue::Number(number) => crate::ps_vm::Value::Number(*number),
        StaticImageValue::Bool(flag) => crate::ps_vm::Value::Bool(*flag),
        StaticImageValue::Null => crate::ps_vm::Value::Null,
        StaticImageValue::Name(id) => crate::ps_vm::Value::Name(Arc::from(program.name(*id)?)),
        StaticImageValue::String(id) => {
            crate::ps_vm::Value::string(arena.strings.get(*id)?.clone())
        }
        StaticImageValue::Array(id) => {
            if depth > 64 {
                return None;
            }
            let items = arena.arrays.get(*id)?;
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(image_abs_value_to_vm(program, arena, item, depth + 1)?);
            }
            crate::ps_vm::Value::array(values)
        }
        StaticImageValue::Dict(id) => {
            if depth > 64 {
                return None;
            }
            let entries = arena.dicts.get(*id)?;
            let mut dict = crate::ps_vm::PsDict::new();
            for (key_id, value) in entries {
                let key = program.name(*key_id)?;
                dict.insert(
                    key.to_string(),
                    image_abs_value_to_vm(program, arena, value, depth + 1)?,
                );
            }
            crate::ps_vm::Value::Dict(dict)
        }
        StaticImageValue::Unknown
        | StaticImageValue::RuntimeNumber
        | StaticImageValue::RuntimeInteger
        | StaticImageValue::RuntimeBool => return None,
    })
}

fn decode_static_image_dictionary(
    program: &PsProgram,
    arena: &ImageArena,
    dict_id: usize,
    decoder: Option<&dyn Fn(&PsDict) -> Option<ImageSpec>>,
) -> Result<(ImageSpec, Option<[f32; 6]>), String> {
    let entries = arena
        .dicts
        .get(dict_id)
        .ok_or_else(|| "image dictionary handle is invalid".to_string())?;
    if !entries.iter().all(|(_, value)| {
        matches!(value, ImageAbsValue::Static(value) if static_image_value_known(arena, value, 0))
    }) {
        return Err("image dictionary contains non-static values".to_string());
    }
    let matrix = match entries
        .iter()
        .rev()
        .find(|(key_id, _)| program.name(*key_id) == Some("ImageMatrix"))
        .map(|(_, value)| value)
    {
        Some(ImageAbsValue::Static(StaticImageValue::Array(id))) => {
            let items = arena.arrays.get(*id);
            let numbers: Vec<f32> = items
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| match item {
                            ImageAbsValue::Static(value) => static_image_value_number(value),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            if numbers.len() == 6 {
                Some([
                    numbers[0], numbers[1], numbers[2], numbers[3], numbers[4], numbers[5],
                ])
            } else {
                None
            }
        }
        _ => None,
    };
    let mut dict = crate::ps_vm::PsDict::new();
    for (key_id, value) in entries {
        let key = program
            .name(*key_id)
            .ok_or_else(|| "image dictionary key is not a static name".to_string())?;
        let value = image_abs_value_to_vm(program, arena, value, 0)
            .ok_or_else(|| "image dictionary value is not a static value".to_string())?;
        dict.insert(key.to_string(), value);
    }
    if let Some(decoder) = decoder {
        if let Some(spec) = decoder(&dict) {
            return Ok((spec, matrix));
        }
    }
    let tokens = vec![Token::Op("image".to_string())];
    let image_program = crate::ps_ir::compile_arc(&tokens);
    let mut vm = crate::ps_vm::Vm::<()>::default();
    vm.push(crate::ps_vm::Value::Dict(dict));
    vm.push_compiled(image_program);
    match vm.run() {
        Ok(crate::ps_vm::RunOutcome::Completed) => {}
        Ok(outcome) => return Err(format!("image did not complete ({outcome:?})")),
        Err(error) => return Err(error.to_string()),
    }
    let spec = vm
        .image_spec(1)
        .cloned()
        .ok_or_else(|| "image dictionary produced no image spec".to_string())?;
    Ok((spec, matrix))
}

const MAX_IMAGE_CHOICE_VARIANTS: usize = 256;

fn image_non_static_error(detail: &str) -> String {
    format!("image dictionary contains non-static values ({detail})")
}

fn expand_image_value_for_bake(
    src: &ImageArena,
    dst: &mut ImageArena,
    value: &ImageAbsValue,
    depth: usize,
) -> Result<Vec<ImageAbsValue>, String> {
    if depth > 64 {
        return Err(image_non_static_error(
            "value nesting exceeds the static baking depth limit",
        ));
    }
    match value {
        ImageAbsValue::Static(StaticImageValue::Number(_))
        | ImageAbsValue::Static(StaticImageValue::Bool(_))
        | ImageAbsValue::Static(StaticImageValue::Null)
        | ImageAbsValue::Static(StaticImageValue::Name(_)) => Ok(vec![value.clone()]),
        ImageAbsValue::Static(StaticImageValue::String(id)) => {
            let bytes = src
                .strings
                .get(*id)
                .ok_or_else(|| image_non_static_error("string handle is invalid"))?;
            let new_id = dst.add_string(bytes.clone());
            Ok(vec![ImageAbsValue::Static(StaticImageValue::String(
                new_id,
            ))])
        }
        ImageAbsValue::Static(StaticImageValue::Array(id)) => {
            let items = src
                .arrays
                .get(*id)
                .ok_or_else(|| image_non_static_error("array handle is invalid"))?;
            let mut combinations: Vec<Vec<ImageAbsValue>> = vec![Vec::new()];
            for item in items {
                let expanded = expand_image_value_for_bake(src, dst, item, depth + 1)?;
                if expanded.is_empty() {
                    return Err(image_non_static_error(
                        "array contains an empty alternative set",
                    ));
                }
                if combinations.len() > MAX_IMAGE_CHOICE_VARIANTS / expanded.len() {
                    return Err(format!(
                        "image dictionary bounded choice expansion exceeds the static limit of {MAX_IMAGE_CHOICE_VARIANTS} variants"
                    ));
                }
                let mut next = Vec::with_capacity(combinations.len() * expanded.len());
                for prefix in combinations {
                    for alternative in &expanded {
                        let mut combined = prefix.clone();
                        combined.push(alternative.clone());
                        next.push(combined);
                    }
                }
                combinations = next;
            }
            let mut out = Vec::with_capacity(combinations.len());
            for items in combinations {
                let new_id = dst.add_array(items);
                out.push(ImageAbsValue::Static(StaticImageValue::Array(new_id)));
            }
            Ok(out)
        }
        ImageAbsValue::Static(StaticImageValue::Dict(id)) => {
            let entries = src
                .dicts
                .get(*id)
                .ok_or_else(|| image_non_static_error("dictionary handle is invalid"))?;
            let mut combinations: Vec<Vec<(u32, ImageAbsValue)>> = vec![Vec::new()];
            for (key, item) in entries {
                let expanded = expand_image_value_for_bake(src, dst, item, depth + 1)?;
                if expanded.is_empty() {
                    return Err(image_non_static_error(
                        "dictionary contains an empty alternative set",
                    ));
                }
                if combinations.len() > MAX_IMAGE_CHOICE_VARIANTS / expanded.len() {
                    return Err(format!(
                        "image dictionary bounded choice expansion exceeds the static limit of {MAX_IMAGE_CHOICE_VARIANTS} variants"
                    ));
                }
                let mut next = Vec::with_capacity(combinations.len() * expanded.len());
                for prefix in combinations {
                    for alternative in &expanded {
                        let mut combined = prefix.clone();
                        combined.push((*key, alternative.clone()));
                        next.push(combined);
                    }
                }
                combinations = next;
            }
            let mut out = Vec::with_capacity(combinations.len());
            for entries in combinations {
                let new_id = dst.add_dict(entries);
                out.push(ImageAbsValue::Static(StaticImageValue::Dict(new_id)));
            }
            Ok(out)
        }
        ImageAbsValue::Choice(values) => {
            let mut out: Vec<ImageAbsValue> = Vec::new();
            for alternative in values {
                let expanded = expand_image_value_for_bake(src, dst, alternative, depth + 1)?;
                for item in expanded {
                    if out.len() >= MAX_IMAGE_CHOICE_VARIANTS {
                        return Err(format!(
                            "image dictionary bounded choice expansion exceeds the static limit of {MAX_IMAGE_CHOICE_VARIANTS} variants"
                        ));
                    }
                    if !out
                        .iter()
                        .any(|existing| image_abs_value_same(existing, &item))
                    {
                        out.push(item);
                    }
                }
            }
            if out.is_empty() {
                return Err(image_non_static_error("empty alternative set"));
            }
            Ok(out)
        }
        ImageAbsValue::Static(StaticImageValue::RuntimeBool) => Ok(vec![
            ImageAbsValue::Static(StaticImageValue::Bool(false)),
            ImageAbsValue::Static(StaticImageValue::Bool(true)),
        ]),
        ImageAbsValue::Static(StaticImageValue::RuntimeInteger) => Err(image_non_static_error(
            "unbounded runtime value (integer) cannot be statically baked",
        )),
        ImageAbsValue::Static(StaticImageValue::Unknown)
        | ImageAbsValue::Static(StaticImageValue::RuntimeNumber) => Err(image_non_static_error(
            "unbounded runtime value cannot be statically baked",
        )),
        ImageAbsValue::Mark => Err(image_non_static_error(
            "runtime mark value cannot be statically baked",
        )),
        ImageAbsValue::Proc(_) => Err(image_non_static_error(
            "runtime procedure value cannot be statically baked",
        )),
        ImageAbsValue::Save(_) => Err(image_non_static_error(
            "runtime save value cannot be statically baked",
        )),
    }
}

fn expand_image_dict_alternatives(
    program: &PsProgram,
    arena: &ImageArena,
    dict_id: usize,
    decoder: Option<&dyn Fn(&PsDict) -> Option<ImageSpec>>,
) -> Result<Vec<(u32, ImageSpec, Option<[f32; 6]>)>, String> {
    let mut expanded_arena = ImageArena::default();
    let expanded = expand_image_value_for_bake(
        arena,
        &mut expanded_arena,
        &ImageAbsValue::Static(StaticImageValue::Dict(dict_id)),
        0,
    )?;
    let mut out = Vec::with_capacity(expanded.len());
    for value in expanded {
        let ImageAbsValue::Static(StaticImageValue::Dict(new_id)) = value else {
            return Err(image_non_static_error(
                "expanded dictionary alternative has an invalid type",
            ));
        };
        let (spec, matrix) =
            decode_static_image_dictionary(program, &expanded_arena, new_id, decoder)?;
        let hash = image_abs_value_hash(
            &expanded_arena,
            &ImageAbsValue::Static(StaticImageValue::Dict(new_id)),
        )
        .ok_or_else(|| image_non_static_error("image dictionary is not statically hashable"))?;
        let variant = (hash, spec, matrix);
        if !out.contains(&variant) {
            out.push(variant);
        }
    }
    Ok(out)
}

fn for_loop_active(current: f32, step: f32, limit: f32) -> bool {
    if step == 0.0 {
        return false;
    }
    if step >= 0.0 {
        current <= limit
    } else {
        current >= limit
    }
}

fn for_loop_iteration_count(current: f32, step: f32, limit: f32) -> Option<u64> {
    if step == 0.0 {
        return Some(0);
    }
    let mut current = current;
    let mut count = 0u64;
    while for_loop_active(current, step, limit) {
        count += 1;
        if count > 10_000 {
            return None;
        }
        current += step;
    }
    Some(count)
}

fn baked_site_compatible(left: &BakedImageSite, right: &BakedImageSite) -> bool {
    match (left, right) {
        (BakedImageSite::Spec { matrix: left }, BakedImageSite::Spec { matrix: right }) => {
            image_matrices_equal(*left, *right)
        }
        (BakedImageSite::NonDictionary, BakedImageSite::NonDictionary) => true,
        (BakedImageSite::EmptyStack, BakedImageSite::EmptyStack) => true,
        (BakedImageSite::HostDecode, BakedImageSite::HostDecode) => true,
        _ => false,
    }
}

#[derive(Clone)]
struct ImageScanState<'a> {
    program: &'a PsProgram,
    mode: VmMode,
    baked: BakedImages,
    arena: ImageArena,
    dict_stack: Vec<usize>,
    stack: Vec<ImageAbsValue>,
    alt_stacks: Vec<Vec<ImageAbsValue>>,
    pending_shape_error: Option<String>,
    ordered: bool,
    next_image_id: u32,
    executing: Vec<u32>,
    steps: usize,
    loop_scan_depth: u32,
    exit_requested: bool,
    stop_at_image_capacity: bool,
    dynamic_image_boundary: bool,
    saves: Vec<ScanSaveFrame>,
    host_image_decode: bool,
    host_decoder: Option<Arc<dyn Fn(&PsDict) -> Option<ImageSpec>>>,
}

#[derive(Clone, Debug, PartialEq)]
struct ScanSaveFrame {
    arena: ImageArena,
    dict_stack: Vec<usize>,
}

const MAX_IMAGE_SCAN_STEPS: usize = 200_000;
const MAX_IMAGE_SCAN_LOOP: usize = 10_000;
const MAX_IMAGE_SCAN_RECURSION: usize = 64;
const MAX_IMAGE_SCAN_SIMULATED_LOOPS: usize = 256;
const MAX_SCAN_STACK_SHAPES: usize = 32;
const MAX_SCAN_STACK_DEPTH: usize = 2048;

impl<'a> ImageScanState<'a> {
    fn new(
        program: &'a PsProgram,
        mode: VmMode,
        inputs: usize,
        host_image_decode: bool,
        host_decoder: Option<Arc<dyn Fn(&PsDict) -> Option<ImageSpec>>>,
    ) -> Self {
        let mut arena = ImageArena::default();
        let user_dict = arena.add_dict(Vec::new());
        Self {
            program,
            mode,
            baked: BakedImages::default(),
            arena,
            dict_stack: vec![user_dict],
            stack: vec![ImageAbsValue::Static(StaticImageValue::RuntimeNumber); inputs],
            alt_stacks: Vec::new(),
            pending_shape_error: None,
            ordered: true,
            next_image_id: 1,
            executing: Vec::new(),
            steps: 0,
            loop_scan_depth: 0,
            exit_requested: false,
            stop_at_image_capacity: false,
            dynamic_image_boundary: false,
            saves: Vec::new(),
            host_image_decode,
            host_decoder,
        }
    }

    fn finish_baked(mut self) -> Result<BakedImages, Error> {
        if self.host_image_decode {
            for proc in 0..self.program.proc_count() as u32 {
                for (pc, inst) in self.program.instructions(proc).enumerate() {
                    if let InstKind::Name(id) = inst.decode() {
                        if self.program.name(id) != Some("image") {
                            continue;
                        }
                        let site = (proc, pc as u32);
                        if !self.baked.sites.contains_key(&site) {
                            self.baked.sites.insert(site, BakedImageSite::HostDecode);
                            self.baked.host_fallback_sites.insert(site);
                            self.baked.fixed_mode = true;
                        }
                    }
                }
            }
        }
        if self.baked.fixed_mode {
            self.baked.normalize_fixed_sites()?;
        }
        Ok(self.baked)
    }

    fn record_observation(
        &mut self,
        site: (u32, u32),
        hash: u32,
        spec: &ImageSpec,
        matrix: Option<[f32; 6]>,
    ) {
        let observations = self.baked.observations.entry(site).or_default();
        let observation = ImageSiteObservation {
            hash,
            spec: spec.clone(),
            matrix,
        };
        if !observations.contains(&observation) {
            observations.push(observation);
        }
    }

    fn push_static(&mut self, value: StaticImageValue) {
        self.push_value(ImageAbsValue::Static(value));
    }

    fn push_value(&mut self, value: ImageAbsValue) {
        let mut overflow = false;
        for shape in std::iter::once(&mut self.stack).chain(self.alt_stacks.iter_mut()) {
            if shape.len() >= MAX_SCAN_STACK_DEPTH {
                overflow = true;
            } else {
                shape.push(value.clone());
            }
        }
        if overflow && self.pending_shape_error.is_none() {
            self.pending_shape_error = Some(format!(
                "operator \"image\": stack-polymorphic operand depth exceeds the bounded stack-shape depth limit of {MAX_SCAN_STACK_DEPTH}"
            ));
        }
    }

    fn take_all_shapes(&mut self) -> Vec<Vec<ImageAbsValue>> {
        let mut shapes = Vec::with_capacity(1 + self.alt_stacks.len());
        shapes.push(std::mem::take(&mut self.stack));
        shapes.append(&mut self.alt_stacks);
        if shapes.is_empty() {
            shapes.push(Vec::new());
        }
        shapes
    }

    fn all_shapes_equal(left: &Self, right: &Self) -> bool {
        left.stack == right.stack && left.alt_stacks == right.alt_stacks
    }

    fn check_pending_shape_error(&mut self) -> Result<(), Error> {
        if let Some(message) = self.pending_shape_error.take() {
            return Err(Error::Unsupported(message));
        }
        Ok(())
    }

    fn pop_value(&mut self) -> ImageAbsValue {
        self.stack
            .pop()
            .unwrap_or(ImageAbsValue::Static(StaticImageValue::Unknown))
    }

    fn pop_number(&mut self) -> Option<f32> {
        match self.pop_value() {
            ImageAbsValue::Static(StaticImageValue::Number(value)) => Some(value),
            ImageAbsValue::Static(StaticImageValue::Bool(value)) => {
                Some(if value { 1.0 } else { 0.0 })
            }
            ImageAbsValue::Static(StaticImageValue::Unknown)
            | ImageAbsValue::Static(StaticImageValue::RuntimeNumber)
            | ImageAbsValue::Static(StaticImageValue::RuntimeInteger)
            | ImageAbsValue::Static(StaticImageValue::RuntimeBool) => None,
            ImageAbsValue::Choice(_) => None,
            _ if self.mode == VmMode::Type4 => Some(0.0),
            _ => None,
        }
    }

    fn number_alternatives(value: &ImageAbsValue, mode: VmMode) -> Option<Vec<f32>> {
        fn collect(value: &ImageAbsValue, mode: VmMode, out: &mut Vec<f32>) -> bool {
            fn push_unique(out: &mut Vec<f32>, value: f32) {
                let bits = value.to_bits();
                if !out.iter().any(|existing| existing.to_bits() == bits) {
                    out.push(value);
                }
            }
            match value {
                ImageAbsValue::Static(StaticImageValue::Number(value)) => {
                    push_unique(out, *value);
                    true
                }
                ImageAbsValue::Static(StaticImageValue::Bool(value)) => {
                    push_unique(out, if *value { 1.0 } else { 0.0 });
                    true
                }
                ImageAbsValue::Static(StaticImageValue::RuntimeBool) => {
                    push_unique(out, 0.0);
                    push_unique(out, 1.0);
                    true
                }
                ImageAbsValue::Static(StaticImageValue::Unknown)
                | ImageAbsValue::Static(StaticImageValue::RuntimeNumber)
                | ImageAbsValue::Static(StaticImageValue::RuntimeInteger) => false,
                ImageAbsValue::Choice(values) => {
                    if values.is_empty() {
                        return false;
                    }
                    for inner in values {
                        if !collect(inner, mode, out) {
                            return false;
                        }
                    }
                    true
                }
                _ if mode == VmMode::Type4 => {
                    push_unique(out, 0.0);
                    true
                }
                _ => false,
            }
        }
        let mut out = Vec::new();
        if collect(value, mode, &mut out) {
            Some(out)
        } else {
            None
        }
    }

    fn push_numeric_alternatives(&mut self, values: &[f32]) {
        if values.len() == 1 {
            self.push_static(StaticImageValue::Number(values[0]));
            return;
        }
        let choice = values
            .iter()
            .map(|value| ImageAbsValue::Static(StaticImageValue::Number(*value)))
            .collect();
        self.stack.push(ImageAbsValue::Choice(choice));
    }

    fn push_bool_alternatives(&mut self, values: &[bool]) {
        let mut unique = Vec::new();
        for value in values {
            if !unique.contains(value) {
                unique.push(*value);
            }
        }
        if unique.len() == 1 {
            self.push_static(StaticImageValue::Bool(unique[0]));
            return;
        }
        let choice = unique
            .into_iter()
            .map(|value| ImageAbsValue::Static(StaticImageValue::Bool(value)))
            .collect();
        self.stack.push(ImageAbsValue::Choice(choice));
    }

    fn is_runtime_numeric_value(value: &ImageAbsValue) -> bool {
        match value {
            ImageAbsValue::Static(StaticImageValue::RuntimeNumber)
            | ImageAbsValue::Static(StaticImageValue::RuntimeInteger)
            | ImageAbsValue::Static(StaticImageValue::RuntimeBool) => true,
            ImageAbsValue::Choice(values) => values.iter().any(Self::is_runtime_numeric_value),
            _ => false,
        }
    }

    fn is_integer_like(value: &ImageAbsValue) -> bool {
        match value {
            ImageAbsValue::Static(StaticImageValue::Number(number)) => {
                number.is_finite() && number.fract() == 0.0
            }
            ImageAbsValue::Static(StaticImageValue::Bool(_))
            | ImageAbsValue::Static(StaticImageValue::RuntimeInteger)
            | ImageAbsValue::Static(StaticImageValue::RuntimeBool) => true,
            ImageAbsValue::Choice(values) => {
                !values.is_empty() && values.iter().all(Self::is_integer_like)
            }
            _ => false,
        }
    }

    fn push_runtime_unknown_numeric(&mut self, runtime_bool: bool) {
        if runtime_bool {
            self.push_static(StaticImageValue::RuntimeBool);
        } else {
            self.push_static(StaticImageValue::RuntimeNumber);
        }
    }

    fn push_runtime_unknown_integer(&mut self, prefer_integer: bool) {
        if prefer_integer {
            self.push_static(StaticImageValue::RuntimeInteger);
        } else {
            self.push_static(StaticImageValue::RuntimeNumber);
        }
    }

    fn bounded_mask_alternatives(mask: f32) -> Option<Vec<f32>> {
        if !mask.is_finite() || mask < 0.0 || mask.fract() != 0.0 || mask > i32::MAX as f32 {
            return None;
        }
        let mask = mask as i32;
        let count = 1usize.checked_shl(mask.count_ones())?;
        if count > 64 {
            return None;
        }
        if mask == 0 {
            return Some(vec![0.0]);
        }
        let mut values = Vec::with_capacity(count);
        let mut sub = mask;
        loop {
            values.push(sub as f32);
            if sub == 0 {
                break;
            }
            sub = (sub - 1) & mask;
        }
        values.sort_by(f32::total_cmp);
        Some(values)
    }

    fn bounded_mod_alternatives(divisor: f32, mode: VmMode) -> Option<Vec<f32>> {
        if !divisor.is_finite() || divisor == 0.0 || divisor.fract() != 0.0 {
            return None;
        }
        let magnitude = divisor.abs();
        // The image-dictionary choice expander caps a field at 256 variants;
        // PostScript `mod` can take both signs (2*n-1 values, so n <= 128)
        // while Type 4's rem_euclid is always non-negative (n+1 values, so
        // n <= 255).
        let limit = if mode == VmMode::Type4 { 255.0 } else { 128.0 };
        if magnitude > limit {
            return None;
        }
        let steps = magnitude as u32;
        if steps == 0 {
            return None;
        }
        let mut values = Vec::new();
        if mode == VmMode::Type4 {
            values.push(0.0);
            values.push(-0.0);
            for value in 1..steps {
                values.push(value as f32);
            }
        } else {
            for value in -(steps as i32 - 1)..=(steps as i32 - 1) {
                values.push(value as f32);
            }
        }
        Some(values)
    }

    fn pop_name(&mut self) -> Option<u32> {
        match self.pop_value() {
            ImageAbsValue::Static(StaticImageValue::Name(id)) => Some(id),
            ImageAbsValue::Choice(_) => None,
            _ => None,
        }
    }

    fn put_value(
        &mut self,
        container: &ImageAbsValue,
        key: &ImageAbsValue,
        value: &ImageAbsValue,
        depth: usize,
    ) -> bool {
        if depth > 64 {
            return false;
        }
        if let ImageAbsValue::Choice(alternatives) = container {
            if alternatives.is_empty() {
                return false;
            }
            let mut all = true;
            for alternative in alternatives {
                all &= self.put_value(alternative, key, value, depth + 1);
            }
            return all;
        }
        if let ImageAbsValue::Choice(alternatives) = key {
            if alternatives.is_empty() {
                return false;
            }
            if alternatives
                .iter()
                .all(|alternative| alternative == &alternatives[0])
            {
                return self.put_value(container, &alternatives[0], value, depth + 1);
            }
            return false;
        }
        match (container, key) {
            (
                ImageAbsValue::Static(StaticImageValue::Dict(dict)),
                ImageAbsValue::Static(StaticImageValue::Name(name)),
            ) => {
                self.arena.dict_insert(*dict, *name, value.clone());
                true
            }
            (
                ImageAbsValue::Static(StaticImageValue::Array(array)),
                ImageAbsValue::Static(StaticImageValue::Number(index)),
            ) => {
                let index = index.max(0.0).trunc() as usize;
                if let Some(item) = self
                    .arena
                    .arrays
                    .get_mut(*array)
                    .and_then(|items| items.get_mut(index))
                {
                    *item = value.clone();
                    true
                } else {
                    self.mode == VmMode::Type4
                }
            }
            (
                ImageAbsValue::Static(StaticImageValue::String(string)),
                ImageAbsValue::Static(StaticImageValue::Number(index)),
            ) => {
                let index = index.max(0.0).trunc() as usize;
                let byte = match value {
                    ImageAbsValue::Static(StaticImageValue::Number(value)) => {
                        Some(value.clamp(0.0, 255.0) as u8)
                    }
                    _ => None,
                };
                if let (Some(byte), Some(slot)) = (
                    byte,
                    self.arena
                        .strings
                        .get_mut(*string)
                        .and_then(|bytes| bytes.get_mut(index)),
                ) {
                    *slot = byte;
                    true
                } else {
                    self.mode == VmMode::Type4
                }
            }
            _ => self.mode == VmMode::Type4,
        }
    }

    fn get_value(
        &self,
        container: &ImageAbsValue,
        key: &ImageAbsValue,
        depth: usize,
    ) -> ImageAbsValue {
        if depth > 64 {
            return ImageAbsValue::Static(StaticImageValue::Unknown);
        }
        if let ImageAbsValue::Choice(alternatives) = container {
            let mut merged: Option<ImageAbsValue> = None;
            for alternative in alternatives {
                let value = self.get_value(alternative, key, depth + 1);
                merged = Some(match merged {
                    Some(existing) => Self::merge_choice_value(&existing, &value),
                    None => value,
                });
            }
            return merged.unwrap_or(ImageAbsValue::Static(StaticImageValue::Unknown));
        }
        if let ImageAbsValue::Choice(alternatives) = key {
            let mut merged: Option<ImageAbsValue> = None;
            for alternative in alternatives {
                let value = self.get_value(container, alternative, depth + 1);
                merged = Some(match merged {
                    Some(existing) => Self::merge_choice_value(&existing, &value),
                    None => value,
                });
            }
            return merged.unwrap_or(ImageAbsValue::Static(StaticImageValue::Unknown));
        }
        let unknown_key = matches!(
            key,
            ImageAbsValue::Static(StaticImageValue::Unknown)
                | ImageAbsValue::Static(StaticImageValue::RuntimeNumber)
                | ImageAbsValue::Static(StaticImageValue::RuntimeInteger)
                | ImageAbsValue::Static(StaticImageValue::RuntimeBool)
                | ImageAbsValue::Mark
        );
        match (container, key) {
            (
                ImageAbsValue::Static(StaticImageValue::Dict(dict)),
                ImageAbsValue::Static(StaticImageValue::Name(name)),
            ) => {
                let selected = self.arena.dict_get(*dict, *name).cloned();
                let values = self.dict_choice_values(*dict);
                if selected
                    .as_ref()
                    .is_some_and(|value| matches!(value, ImageAbsValue::Proc(_)))
                    && values.len() > 1
                    && Self::all_proc_like(&values)
                {
                    ImageAbsValue::Choice(values)
                } else {
                    match selected {
                        Some(value) => value,
                        None if self.mode == VmMode::Type4 => {
                            ImageAbsValue::Static(StaticImageValue::Number(0.0))
                        }
                        None => ImageAbsValue::Static(StaticImageValue::Unknown),
                    }
                }
            }
            (ImageAbsValue::Static(StaticImageValue::Dict(dict)), _) if unknown_key => {
                let values = self.dict_choice_values(*dict);
                let all_static_known = !values.is_empty()
                    && values.iter().all(|value| {
                        matches!(
                            value,
                            ImageAbsValue::Static(inner)
                                if static_image_value_known(&self.arena, inner, 0)
                        )
                    });
                if all_static_known {
                    ImageAbsValue::Choice(values)
                } else if Self::all_proc_like(&values) {
                    ImageAbsValue::Choice(values)
                } else if let Some(choice) = Self::choice_of(
                    values
                        .into_iter()
                        .filter(|value| {
                            matches!(
                                value,
                                ImageAbsValue::Proc(_)
                                    | ImageAbsValue::Static(StaticImageValue::Name(_))
                            )
                        })
                        .collect(),
                ) {
                    choice
                } else if self.mode == VmMode::Type4 {
                    ImageAbsValue::Static(StaticImageValue::Number(0.0))
                } else {
                    ImageAbsValue::Static(StaticImageValue::Unknown)
                }
            }
            (
                ImageAbsValue::Static(StaticImageValue::Array(array)),
                ImageAbsValue::Static(StaticImageValue::Number(index)),
            ) => {
                let index = index.max(0.0).trunc() as usize;
                let elements = self.arena.arrays.get(*array).cloned().unwrap_or_default();
                let selected = elements.get(index).cloned();
                if selected
                    .as_ref()
                    .is_some_and(|value| matches!(value, ImageAbsValue::Proc(_)))
                    && elements.len() > 1
                    && Self::all_proc_like(&elements)
                {
                    ImageAbsValue::Choice(elements)
                } else {
                    match selected {
                        Some(value) => value,
                        None if self.mode == VmMode::Type4 => {
                            ImageAbsValue::Static(StaticImageValue::Number(0.0))
                        }
                        None => ImageAbsValue::Static(StaticImageValue::Unknown),
                    }
                }
            }
            (ImageAbsValue::Static(StaticImageValue::Array(array)), _) if unknown_key => {
                let elements = self.arena.arrays.get(*array).cloned().unwrap_or_default();
                let all_static_known = !elements.is_empty()
                    && elements.iter().all(|value| {
                        matches!(
                            value,
                            ImageAbsValue::Static(inner)
                                if static_image_value_known(&self.arena, inner, 0)
                        )
                    });
                if all_static_known {
                    ImageAbsValue::Choice(elements)
                } else {
                    let proc_values: Vec<ImageAbsValue> = elements
                        .into_iter()
                        .filter(|value| {
                            matches!(
                                value,
                                ImageAbsValue::Proc(_)
                                    | ImageAbsValue::Static(StaticImageValue::Name(_))
                            )
                        })
                        .collect();
                    if let Some(choice) = Self::choice_of(proc_values) {
                        choice
                    } else if self.mode == VmMode::Type4 {
                        ImageAbsValue::Static(StaticImageValue::Number(0.0))
                    } else {
                        ImageAbsValue::Static(StaticImageValue::Unknown)
                    }
                }
            }
            (
                ImageAbsValue::Static(StaticImageValue::String(string)),
                ImageAbsValue::Static(StaticImageValue::Number(index)),
            ) => {
                let index = index.max(0.0).trunc() as usize;
                match self
                    .arena
                    .strings
                    .get(*string)
                    .and_then(|s| s.get(index))
                    .copied()
                {
                    Some(byte) => ImageAbsValue::Static(StaticImageValue::Number(f32::from(byte))),
                    None if self.mode == VmMode::Type4 => {
                        ImageAbsValue::Static(StaticImageValue::Number(0.0))
                    }
                    None => ImageAbsValue::Static(StaticImageValue::Unknown),
                }
            }
            (ImageAbsValue::Static(StaticImageValue::String(string)), _) if unknown_key => {
                let Some(bytes) = self.arena.strings.get(*string) else {
                    return ImageAbsValue::Static(StaticImageValue::Unknown);
                };
                let mut values: Vec<f32> = Vec::with_capacity(bytes.len() + 1);
                for byte in bytes {
                    values.push(f32::from(*byte));
                }
                if self.mode == VmMode::Type4 {
                    values.push(0.0);
                    let mut choice = Vec::with_capacity(values.len());
                    for value in values {
                        let item = ImageAbsValue::Static(StaticImageValue::Number(value));
                        if !choice.contains(&item) {
                            choice.push(item);
                        }
                    }
                    match choice.len() {
                        0 => ImageAbsValue::Static(StaticImageValue::Number(0.0)),
                        1 => choice.pop().expect("checked non-empty"),
                        _ => ImageAbsValue::Choice(choice),
                    }
                } else {
                    ImageAbsValue::Static(StaticImageValue::Unknown)
                }
            }
            _ if self.mode == VmMode::Type4 => ImageAbsValue::Static(StaticImageValue::Number(0.0)),
            _ => ImageAbsValue::Static(StaticImageValue::Unknown),
        }
    }

    fn pop_bool(&mut self) -> Option<bool> {
        match self.pop_value() {
            ImageAbsValue::Static(StaticImageValue::Bool(value)) => Some(value),
            ImageAbsValue::Static(StaticImageValue::Number(value)) => Some(value != 0.0),
            ImageAbsValue::Static(StaticImageValue::Unknown)
            | ImageAbsValue::Static(StaticImageValue::RuntimeNumber)
            | ImageAbsValue::Static(StaticImageValue::RuntimeInteger)
            | ImageAbsValue::Static(StaticImageValue::RuntimeBool) => None,
            ImageAbsValue::Choice(_) => None,
            _ if self.mode == VmMode::Type4 => Some(false),
            _ => None,
        }
    }

    fn pop_proc(&mut self) -> Option<Option<u32>> {
        match self.pop_value() {
            ImageAbsValue::Proc(proc) => Some(Some(proc)),
            ImageAbsValue::Static(StaticImageValue::Unknown)
            | ImageAbsValue::Static(StaticImageValue::RuntimeNumber)
            | ImageAbsValue::Static(StaticImageValue::RuntimeInteger)
            | ImageAbsValue::Static(StaticImageValue::RuntimeBool) => None,
            ImageAbsValue::Choice(_) => None,
            _ if self.mode == VmMode::Type4 => Some(None),
            _ => None,
        }
    }

    fn invalidate(&mut self) {
        self.ordered = false;
        self.stack.clear();
        self.alt_stacks.clear();
        self.exit_requested = false;
    }

    fn lookup_dict(&self, key: u32) -> Option<ImageAbsValue> {
        self.dict_stack
            .iter()
            .rev()
            .find_map(|dict| self.arena.dict_get(*dict, key).cloned())
    }

    fn store_dict_key(&mut self, key: u32, value: ImageAbsValue) {
        if let Some(dict) = self.dict_stack.last().copied() {
            self.arena.dict_insert(dict, key, value);
        }
    }

    fn choice_of(values: Vec<ImageAbsValue>) -> Option<ImageAbsValue> {
        let mut choices = Vec::with_capacity(values.len());
        for value in values {
            if matches!(
                value,
                ImageAbsValue::Proc(_)
                    | ImageAbsValue::Static(StaticImageValue::Name(_))
                    | ImageAbsValue::Static(StaticImageValue::Unknown)
                    | ImageAbsValue::Choice(_)
            ) {
                choices.push(value);
            }
        }
        match choices.len() {
            0 => None,
            1 => choices.pop(),
            _ => Some(ImageAbsValue::Choice(choices)),
        }
    }

    fn dict_choice_values(&self, dict: usize) -> Vec<ImageAbsValue> {
        self.arena
            .dicts
            .get(dict)
            .map(|entries| entries.iter().map(|(_, value)| value.clone()).collect())
            .unwrap_or_default()
    }

    fn all_proc_like(values: &[ImageAbsValue]) -> bool {
        !values.is_empty()
            && values.iter().all(|value| {
                matches!(
                    value,
                    ImageAbsValue::Proc(_) | ImageAbsValue::Static(StaticImageValue::Name(_))
                )
            })
    }

    fn dict_stack_proc_choices(&self) -> Vec<ImageAbsValue> {
        let mut values = Vec::new();
        for dict in self.dict_stack.iter().rev() {
            let Some(entries) = self.arena.dicts.get(*dict) else {
                continue;
            };
            for (_, value) in entries.iter().rev() {
                if matches!(
                    value,
                    ImageAbsValue::Proc(_) | ImageAbsValue::Static(StaticImageValue::Name(_))
                ) && !values.contains(value)
                {
                    values.push(value.clone());
                }
            }
        }
        values
    }

    fn exec_alternatives(&mut self, alternatives: Vec<ImageAbsValue>) -> Result<(), Error> {
        if !self.ordered {
            self.invalidate();
            return Ok(());
        }
        let base_next = self.next_image_id;
        let base_images = self.baked.images.len();
        let base = self.clone();
        let mut branches = Vec::with_capacity(alternatives.len());
        for alternative in alternatives {
            let mut branch = base.clone();
            match alternative {
                ImageAbsValue::Proc(proc) => {
                    branch.execute_proc(proc)?;
                }
                ImageAbsValue::Static(StaticImageValue::Name(name_id)) => {
                    if let Some(value) = branch.lookup_dict(name_id) {
                        match value {
                            ImageAbsValue::Proc(proc) => branch.execute_proc(proc)?,
                            other => branch.stack.push(other),
                        }
                    } else if branch.mode != VmMode::Type4 {
                        branch.invalidate();
                    }
                }
                _ if branch.mode == VmMode::Type4 => {}
                _ => branch.invalidate(),
            }
            branches.push(branch);
        }
        if branches.is_empty() {
            self.invalidate();
            return Ok(());
        }
        self.merge_dynamic_branches(base_next, base_images, &branches)?;
        self.invalidate();
        Ok(())
    }

    fn merge_dynamic_branches(
        &mut self,
        base_next: u32,
        base_images: usize,
        branches: &[Self],
    ) -> Result<(), Error> {
        let mut count = 0usize;
        for branch in branches {
            let len = branch.baked.images.len().saturating_sub(base_images);
            count = count.max(len);
        }
        if self.baked.images.len().saturating_add(count) > JIT_HOST_COMMAND_CAPACITY as usize {
            return Err(Error::Unsupported(
                "operator \"image\": dynamic procedure dispatch exceeds the JIT host-command queue capacity"
                    .to_string(),
            ));
        }
        let mut merged = Vec::with_capacity(count);
        for index in 0..count {
            let mut spec: Option<ImageSpec> = None;
            for branch in branches {
                let Some((_, branch_spec)) = branch.baked.images.get(base_images + index) else {
                    continue;
                };
                if let Some(existing) = &spec {
                    if existing != branch_spec {
                        self.baked.fixed_mode = true;
                    }
                } else {
                    spec = Some(branch_spec.clone());
                }
            }
            let Some(spec) = spec else {
                continue;
            };
            let id = base_next.checked_add(index as u32).ok_or_else(|| {
                Error::Unsupported("too many baked image dictionaries".to_string())
            })?;
            merged.push((id, spec));
        }
        self.baked.images.truncate(base_images);
        self.baked.images.extend(merged);
        self.next_image_id = base_next
            .checked_add(count as u32)
            .ok_or_else(|| Error::Unsupported("too many baked image dictionaries".to_string()))?;
        for branch in branches {
            self.merge_branch_sites(branch)?;
        }
        Ok(())
    }

    fn merge_branch_sites(&mut self, branch: &Self) -> Result<(), Error> {
        for site in &branch.baked.host_fallback_sites {
            self.baked.host_fallback_sites.insert(*site);
        }
        for site in &branch.baked.non_dict_sites {
            self.baked.non_dict_sites.insert(*site);
        }
        for (site, entry) in &branch.baked.sites {
            if let Some(existing) = self.baked.sites.get(site) {
                if !baked_site_compatible(existing, entry) {
                    if matches!(existing, BakedImageSite::EmptyStack)
                        && !matches!(entry, BakedImageSite::EmptyStack)
                    {
                        self.baked.sites.insert(*site, entry.clone());
                    } else if matches!(entry, BakedImageSite::EmptyStack) {
                        continue;
                    } else if matches!(existing, BakedImageSite::Spec { .. })
                        && matches!(entry, BakedImageSite::Spec { .. })
                    {
                        self.baked.fixed_mode = true;
                    } else if (matches!(existing, BakedImageSite::Spec { .. })
                        || matches!(existing, BakedImageSite::NonDictionary))
                        && (matches!(entry, BakedImageSite::Spec { .. })
                            || matches!(entry, BakedImageSite::NonDictionary))
                    {
                        if matches!(entry, BakedImageSite::Spec { .. }) {
                            self.baked.sites.insert(*site, entry.clone());
                        }
                        self.baked.non_dict_sites.insert(*site);
                        self.baked.fixed_mode = true;
                    } else if matches!(existing, BakedImageSite::HostDecode)
                        || matches!(entry, BakedImageSite::HostDecode)
                    {
                        self.baked.sites.insert(*site, BakedImageSite::HostDecode);
                        self.baked.host_fallback_sites.insert(*site);
                        self.baked.fixed_mode = true;
                    } else {
                        return Err(Error::Unsupported(
                            "operator \"image\": dynamic procedure dispatch branches disagree on one image site"
                                .to_string(),
                        ));
                    }
                }
            } else {
                self.baked.sites.insert(*site, entry.clone());
            }
        }
        for (site, observations) in &branch.baked.observations {
            let target = self.baked.observations.entry(*site).or_default();
            for observation in observations {
                if !target.contains(observation) {
                    target.push(observation.clone());
                }
            }
        }
        Ok(())
    }

    fn existing_arena_unchanged(&self, start: &Self) -> bool {
        Self::all_shapes_equal(self, start)
            && self.dict_stack == start.dict_stack
            && self.arena.strings.len() >= start.arena.strings.len()
            && self.arena.arrays.len() >= start.arena.arrays.len()
            && self.arena.dicts.len() >= start.arena.dicts.len()
            && self.arena.strings[..start.arena.strings.len()] == start.arena.strings
            && self.arena.arrays[..start.arena.arrays.len()] == start.arena.arrays
            && self.arena.dicts[..start.arena.dicts.len()] == start.arena.dicts
    }

    fn value_references_changed_objects(
        value: &ImageAbsValue,
        strings: &[bool],
        arrays: &[bool],
        dicts: &[bool],
    ) -> bool {
        match value {
            ImageAbsValue::Static(StaticImageValue::String(id)) => {
                strings.get(*id).copied().unwrap_or(true)
            }
            ImageAbsValue::Static(StaticImageValue::Array(id)) => {
                arrays.get(*id).copied().unwrap_or(true)
            }
            ImageAbsValue::Static(StaticImageValue::Dict(id)) => {
                dicts.get(*id).copied().unwrap_or(true)
            }
            ImageAbsValue::Choice(values) => values
                .iter()
                .any(|inner| Self::value_references_changed_objects(inner, strings, arrays, dicts)),
            _ => false,
        }
    }

    fn poison_changed_state(&mut self, start: &Self) {
        let mut changed_strings = vec![false; start.arena.strings.len()];
        let mut changed_arrays = vec![false; start.arena.arrays.len()];
        let mut changed_dicts = vec![false; start.arena.dicts.len()];
        for index in 0..start.arena.strings.len() {
            if self.arena.strings.get(index) != Some(&start.arena.strings[index]) {
                changed_strings[index] = true;
            }
        }
        for index in 0..start.arena.arrays.len() {
            if self.arena.arrays.get(index) != Some(&start.arena.arrays[index]) {
                changed_arrays[index] = true;
            }
        }
        for index in 0..start.arena.dicts.len() {
            if self.arena.dicts.get(index) != Some(&start.arena.dicts[index]) {
                changed_dicts[index] = true;
            }
        }
        loop {
            let mut changed = false;
            for index in 0..start.arena.arrays.len() {
                if !changed_arrays[index]
                    && start.arena.arrays.get(index).is_some_and(|items| {
                        items.iter().any(|item| {
                            Self::value_references_changed_objects(
                                item,
                                &changed_strings,
                                &changed_arrays,
                                &changed_dicts,
                            )
                        })
                    })
                {
                    changed_arrays[index] = true;
                    changed = true;
                }
            }
            for index in 0..start.arena.dicts.len() {
                if !changed_dicts[index]
                    && start.arena.dicts.get(index).is_some_and(|entries| {
                        entries.iter().any(|(_, value)| {
                            Self::value_references_changed_objects(
                                value,
                                &changed_strings,
                                &changed_arrays,
                                &changed_dicts,
                            )
                        })
                    })
                {
                    changed_dicts[index] = true;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        if self.stack.len() == start.stack.len()
            && self.alt_stacks.len() == start.alt_stacks.len()
            && self
                .alt_stacks
                .iter()
                .zip(start.alt_stacks.iter())
                .all(|(shape, start_shape)| shape.len() == start_shape.len())
        {
            for (value, start_value) in self.stack.iter_mut().zip(start.stack.iter()) {
                if value != start_value
                    || Self::value_references_changed_objects(
                        value,
                        &changed_strings,
                        &changed_arrays,
                        &changed_dicts,
                    )
                {
                    *value = ImageAbsValue::Static(StaticImageValue::Unknown);
                }
            }
            for (shape, start_shape) in self.alt_stacks.iter_mut().zip(start.alt_stacks.iter()) {
                for (value, start_value) in shape.iter_mut().zip(start_shape.iter()) {
                    if value != start_value
                        || Self::value_references_changed_objects(
                            value,
                            &changed_strings,
                            &changed_arrays,
                            &changed_dicts,
                        )
                    {
                        *value = ImageAbsValue::Static(StaticImageValue::Unknown);
                    }
                }
            }
        }
        for dict_id in &self.dict_stack {
            let start_entries = start.arena.dicts.get(*dict_id).cloned().unwrap_or_default();
            let Some(entries) = self.arena.dicts.get_mut(*dict_id) else {
                continue;
            };
            for (key, value) in entries.iter_mut() {
                let start_value = start_entries
                    .iter()
                    .find(|(candidate, _)| candidate == key)
                    .map(|(_, value)| value);
                if start_value != Some(&*value)
                    || Self::value_references_changed_objects(
                        value,
                        &changed_strings,
                        &changed_arrays,
                        &changed_dicts,
                    )
                {
                    *value = ImageAbsValue::Static(StaticImageValue::Unknown);
                }
            }
        }
    }

    fn forall_collection_items(&self, collection: &ImageAbsValue) -> Option<Vec<ImageAbsValue>> {
        match collection {
            ImageAbsValue::Static(StaticImageValue::Array(id)) => {
                self.arena.arrays.get(*id).cloned()
            }
            ImageAbsValue::Static(StaticImageValue::String(id)) => {
                self.arena.strings.get(*id).map(|bytes| {
                    bytes
                        .iter()
                        .map(|byte| {
                            ImageAbsValue::Static(StaticImageValue::Number(f32::from(*byte)))
                        })
                        .collect()
                })
            }
            ImageAbsValue::Static(StaticImageValue::Dict(id)) => {
                self.arena.dicts.get(*id).map(|entries| {
                    let mut sorted: Vec<_> = entries
                        .iter()
                        .filter_map(|(key, value)| {
                            self.program
                                .name(*key)
                                .map(|name| (name.to_string(), *key, value.clone()))
                        })
                        .collect();
                    sorted.sort_by(|left, right| left.0.cmp(&right.0));
                    let mut items = Vec::with_capacity(sorted.len() * 2);
                    for (_, key, value) in sorted {
                        items.push(ImageAbsValue::Static(StaticImageValue::Name(key)));
                        items.push(value);
                    }
                    items
                })
            }
            _ => None,
        }
    }

    fn continue_after_dynamic_loop(&mut self, start: &Self, emitted_images: bool) -> bool {
        if !self.ordered {
            self.invalidate();
            return false;
        }
        if !Self::all_shapes_equal(self, start)
            || self.dict_stack != start.dict_stack
            || self.saves != start.saves
        {
            self.invalidate();
            return false;
        }
        self.poison_changed_state(start);
        if emitted_images {
            self.dynamic_image_boundary = true;
        }
        true
    }

    fn merge_choice_value(left: &ImageAbsValue, right: &ImageAbsValue) -> ImageAbsValue {
        if left == right {
            return left.clone();
        }
        let mut values = Vec::new();
        let mut push = |value: &ImageAbsValue| match value {
            ImageAbsValue::Choice(inner) => {
                for item in inner {
                    if !values.contains(item) {
                        values.push(item.clone());
                    }
                }
            }
            other => {
                if !values.contains(other) {
                    values.push(other.clone());
                }
            }
        };
        push(left);
        push(right);
        if values.len() == 1 {
            values.pop().expect("checked non-empty")
        } else {
            ImageAbsValue::Choice(values)
        }
    }

    fn merge_branch_state(&mut self, base: &Self, branches: &[&Self]) -> Result<bool, Error> {
        if branches.is_empty() {
            return Ok(false);
        }
        let target_dict_stack = &branches[0].dict_stack;
        let target_saves = &branches[0].saves;
        let mut remaps = Vec::with_capacity(branches.len());
        let mut branch_shapes: Vec<Vec<Vec<ImageAbsValue>>> = Vec::with_capacity(branches.len());
        for branch in branches {
            if !branch.ordered
                || branch.exit_requested
                || branch.dict_stack != *target_dict_stack
                || branch.saves != *target_saves
            {
                return Ok(false);
            }
            let remap = self.arena.import_branch_general(&base.arena, &branch.arena);
            let mut shapes = Vec::with_capacity(1 + branch.alt_stacks.len());
            shapes.push(
                branch
                    .stack
                    .iter()
                    .map(|value| remap.remap_value(value))
                    .collect::<Vec<_>>(),
            );
            for shape in &branch.alt_stacks {
                shapes.push(
                    shape
                        .iter()
                        .map(|value| remap.remap_value(value))
                        .collect::<Vec<_>>(),
                );
            }
            branch_shapes.push(shapes);
            remaps.push(remap);
        }
        let mut stacks: Vec<Vec<ImageAbsValue>> = Vec::new();
        for shapes in branch_shapes {
            for shape in shapes {
                if !stacks.contains(&shape) {
                    if shape.len() > MAX_SCAN_STACK_DEPTH {
                        return Err(Error::Unsupported(format!(
                            "operator \"image\": stack-polymorphic branch depth {} exceeds the bounded stack-shape depth limit of {MAX_SCAN_STACK_DEPTH}",
                            shape.len()
                        )));
                    }
                    stacks.push(shape);
                }
            }
        }
        if stacks.is_empty() {
            return Ok(false);
        }
        let uniform_len = stacks.first().map(Vec::len);
        let same_len = uniform_len.is_some_and(|len| stacks.iter().all(|stack| stack.len() == len));
        if same_len {
            let length = uniform_len.unwrap_or(0);
            let mut merged = Vec::with_capacity(length);
            for index in 0..length {
                let mut value = stacks[0][index].clone();
                for stack in &stacks[1..] {
                    value = Self::merge_choice_value(&value, &stack[index]);
                }
                merged.push(value);
            }
            self.stack = merged;
            self.alt_stacks.clear();
        } else {
            if stacks.len() > MAX_SCAN_STACK_SHAPES {
                return Err(Error::Unsupported(format!(
                    "operator \"image\": stack-polymorphic branches exceed the bounded stack-shape width of {MAX_SCAN_STACK_SHAPES}"
                )));
            }
            let mut iter = stacks.into_iter();
            self.stack = iter.next().unwrap_or_default();
            self.alt_stacks = iter.collect();
        }
        let mut merged_dict_ids: Vec<usize> = base.dict_stack.clone();
        for dict_id in target_dict_stack {
            if !merged_dict_ids.contains(dict_id) {
                merged_dict_ids.push(*dict_id);
            }
        }
        for dict_id in merged_dict_ids {
            if dict_id >= base.arena.dicts.len() {
                return Ok(false);
            }
            let mut keys: Vec<u32> = Vec::new();
            for branch in branches {
                if let Some(entries) = branch.arena.dicts.get(dict_id) {
                    for (key, _) in entries {
                        if !keys.contains(key) {
                            keys.push(*key);
                        }
                    }
                }
            }
            let mut merged_entries: Vec<(u32, ImageAbsValue)> = Vec::with_capacity(keys.len());
            for key in keys {
                let mut combined: Option<ImageAbsValue> = None;
                for (branch, remap) in branches.iter().zip(remaps.iter()) {
                    let value = branch
                        .arena
                        .dicts
                        .get(dict_id)
                        .and_then(|entries| {
                            entries
                                .iter()
                                .find(|(candidate, _)| *candidate == key)
                                .map(|(_, value)| value)
                        })
                        .map(|value| remap.remap_value(value))
                        .unwrap_or(ImageAbsValue::Static(StaticImageValue::Unknown));
                    combined = Some(match combined {
                        None => value,
                        Some(existing) => Self::merge_choice_value(&existing, &value),
                    });
                }
                if let Some(value) = combined {
                    merged_entries.push((key, value));
                }
            }
            let Some(target) = self.arena.dicts.get_mut(dict_id) else {
                return Ok(false);
            };
            *target = merged_entries;
        }
        self.dict_stack = target_dict_stack.clone();
        self.saves = target_saves.clone();
        Ok(true)
    }

    fn apply_to_shapes<F>(&mut self, mut f: F) -> Result<(), Error>
    where
        F: FnMut(&mut Self) -> Result<(), Error>,
    {
        self.check_pending_shape_error()?;
        if self.alt_stacks.is_empty() {
            let result = f(self);
            self.check_pending_shape_error()?;
            return result;
        }
        let shapes = self.take_all_shapes();
        let shape_count = shapes.len();
        let base_next = self.next_image_id;
        let base_images = self.baked.images.len();
        let base = self.clone();
        let mut branches = Vec::with_capacity(shape_count);
        for shape in shapes {
            let mut branch = base.clone();
            branch.stack = shape;
            branch.alt_stacks.clear();
            f(&mut branch)?;
            branch.check_pending_shape_error()?;
            branches.push(branch);
        }
        self.steps = branches
            .iter()
            .map(|branch| branch.steps)
            .max()
            .unwrap_or(self.steps);
        let counts: Vec<usize> = branches
            .iter()
            .map(|branch| branch.baked.images.len().saturating_sub(base_images))
            .collect();
        let differing_counts = counts.iter().any(|count| *count != counts[0]);
        self.merge_dynamic_branches(base_next, base_images, &branches)?;
        if differing_counts {
            self.baked.fixed_mode = true;
        }
        for branch in &branches {
            self.baked.fixed_mode |= branch.baked.fixed_mode;
            self.dynamic_image_boundary |= branch.dynamic_image_boundary;
            self.stop_at_image_capacity |= branch.stop_at_image_capacity;
        }
        let branch_refs: Vec<&Self> = branches.iter().collect();
        if !self.merge_branch_state(&base, &branch_refs)? {
            self.invalidate();
        }
        self.check_pending_shape_error()?;
        Ok(())
    }

    fn bake_pattern_to_capacity(
        &mut self,
        base_next: u32,
        base_images: usize,
        pattern: &[(u32, ImageSpec)],
    ) -> Result<(), Error> {
        if pattern.is_empty() {
            return Ok(());
        }
        if base_images >= JIT_HOST_COMMAND_CAPACITY as usize {
            return Err(Error::Unsupported(
                "operator \"image\": more than the JIT host-command queue capacity of image executions"
                    .to_string(),
            ));
        }
        let total = JIT_HOST_COMMAND_CAPACITY as usize;
        let mut next = base_next;
        self.baked.images.truncate(base_images);
        for offset in 0..(total - base_images) {
            let (_, spec) = &pattern[offset % pattern.len()];
            self.baked.images.push((next, spec.clone()));
            next = next.checked_add(1).ok_or_else(|| {
                Error::Unsupported("too many baked image dictionaries".to_string())
            })?;
        }
        self.next_image_id = next;
        Ok(())
    }

    fn scan_image_op(&mut self, op: OpCode) -> Result<(), Error> {
        if !self.alt_stacks.is_empty() {
            return self.apply_to_shapes(|state| state.scan_image_op(op));
        }
        self.check_pending_shape_error()?;
        match op {
            OpCode::True => self.push_static(StaticImageValue::Bool(true)),
            OpCode::False => self.push_static(StaticImageValue::Bool(false)),
            OpCode::LeftDict | OpCode::LeftArray | OpCode::Mark => {
                self.stack.push(ImageAbsValue::Mark);
            }
            OpCode::RightArray => {
                let Some(position) = self
                    .stack
                    .iter()
                    .rposition(|value| matches!(value, ImageAbsValue::Mark))
                else {
                    if self.mode != VmMode::Type4 {
                        self.invalidate();
                    }
                    self.stack.clear();
                    self.push_static(StaticImageValue::Unknown);
                    return Ok(());
                };
                let entries = self.stack.split_off(position + 1);
                self.stack.pop();
                let id = self.arena.add_array(entries);
                self.push_static(StaticImageValue::Array(id));
            }
            OpCode::RightDict => {
                let Some(position) = self
                    .stack
                    .iter()
                    .rposition(|value| matches!(value, ImageAbsValue::Mark))
                else {
                    if self.mode != VmMode::Type4 {
                        self.invalidate();
                    }
                    self.stack.clear();
                    self.push_static(StaticImageValue::Unknown);
                    return Ok(());
                };
                let entries = self.stack.split_off(position + 1);
                self.stack.pop();
                let mut valid = true;
                let mut iter = entries.into_iter();
                let mut dict_entries = Vec::new();
                while let Some(key) = iter.next() {
                    let Some(value) = iter.next() else {
                        valid = false;
                        break;
                    };
                    let ImageAbsValue::Static(StaticImageValue::Name(name_id)) = key else {
                        valid = false;
                        break;
                    };
                    if let Some(existing) = dict_entries
                        .iter_mut()
                        .find(|(candidate, _)| *candidate == name_id)
                    {
                        existing.1 = value;
                    } else {
                        dict_entries.push((name_id, value));
                    }
                }
                if valid {
                    let id = self.arena.add_dict(dict_entries);
                    self.push_static(StaticImageValue::Dict(id));
                } else {
                    if self.mode != VmMode::Type4 {
                        self.invalidate();
                    }
                    self.push_static(StaticImageValue::Unknown);
                }
            }
            OpCode::Def => {
                let value = self.pop_value();
                let key = self.pop_name();
                if let Some(key) = key {
                    self.store_dict_key(key, value);
                } else if self.mode != VmMode::Type4 {
                    self.invalidate();
                }
            }
            OpCode::Store => {
                let value = self.pop_value();
                let key = self.pop_name();
                if let Some(key) = key {
                    let target = self
                        .dict_stack
                        .iter()
                        .rev()
                        .copied()
                        .find(|dict| self.arena.dict_get(*dict, key).is_some());
                    let Some(dict) = target else {
                        if self.mode != VmMode::Type4 {
                            self.invalidate();
                        }
                        return Ok(());
                    };
                    self.arena.dict_insert(dict, key, value);
                } else if self.mode != VmMode::Type4 {
                    self.invalidate();
                }
            }
            OpCode::Load => {
                let key = self.pop_name();
                match key.and_then(|key| self.lookup_dict(key)) {
                    Some(value) => self.stack.push(value),
                    None if key.is_none() => {
                        if let Some(choice) = Self::choice_of(self.dict_stack_proc_choices()) {
                            self.stack.push(choice);
                        } else if self.mode == VmMode::Type4 {
                            self.push_static(StaticImageValue::Number(0.0));
                        } else {
                            self.push_static(StaticImageValue::Unknown);
                        }
                    }
                    None if self.mode == VmMode::Type4 => {
                        self.push_static(StaticImageValue::Number(0.0));
                    }
                    None => self.push_static(StaticImageValue::Unknown),
                }
            }
            OpCode::Undef => {
                let key = self.pop_name();
                let dict = self.pop_value();
                if let (Some(key), ImageAbsValue::Static(StaticImageValue::Dict(dict_id))) =
                    (key, dict)
                {
                    self.arena.dict_remove(dict_id, key);
                } else if self.mode != VmMode::Type4 {
                    self.invalidate();
                }
            }
            OpCode::Exec => {
                let value = self.pop_value();
                match value {
                    ImageAbsValue::Choice(mut alternatives) => {
                        let mut flattened = Vec::new();
                        while let Some(alternative) = alternatives.pop() {
                            match alternative {
                                ImageAbsValue::Choice(inner) => alternatives.extend(inner),
                                other => flattened.push(other),
                            }
                        }
                        flattened.reverse();
                        self.exec_alternatives(flattened)?;
                    }
                    ImageAbsValue::Proc(proc) => {
                        if self.ordered {
                            self.execute_proc(proc)?;
                        } else {
                            self.invalidate();
                        }
                    }
                    ImageAbsValue::Static(StaticImageValue::Name(name_id)) => {
                        if self.mode == VmMode::Type4 {
                            if let Some(value) = self.lookup_dict(name_id) {
                                match value {
                                    ImageAbsValue::Proc(proc) => {
                                        if self.ordered {
                                            self.execute_proc(proc)?;
                                        } else {
                                            self.invalidate();
                                        }
                                    }
                                    other => self.stack.push(other),
                                }
                            }
                        } else if let Some(value) = self.lookup_dict(name_id) {
                            match value {
                                ImageAbsValue::Proc(proc) => {
                                    if self.ordered {
                                        self.execute_proc(proc)?;
                                    } else {
                                        self.invalidate();
                                    }
                                }
                                other => self.stack.push(other),
                            }
                        } else {
                            self.invalidate();
                        }
                    }
                    ImageAbsValue::Static(StaticImageValue::Unknown) if self.ordered => {
                        let choices = self.dict_stack_proc_choices();
                        if choices.is_empty() {
                            if self.mode != VmMode::Type4 {
                                self.invalidate();
                            }
                        } else {
                            self.exec_alternatives(choices)?;
                        }
                    }
                    _ if self.mode == VmMode::Type4 => {}
                    _ => self.invalidate(),
                }
            }
            OpCode::Put => {
                let value = self.pop_value();
                let key = self.pop_value();
                let container = self.pop_value();
                if !self.put_value(&container, &key, &value, 0) && self.mode != VmMode::Type4 {
                    self.invalidate();
                }
            }
            OpCode::Get => {
                let key = self.pop_value();
                let container = self.pop_value();
                let value = self.get_value(&container, &key, 0);
                self.stack.push(value);
            }
            OpCode::Known => {
                let name = self.pop_name();
                let dict = self.pop_value();
                let value = match (dict, name) {
                    (ImageAbsValue::Static(StaticImageValue::Dict(dict)), Some(name)) => {
                        self.arena.dict_get(dict, name).is_some()
                    }
                    _ => false,
                };
                self.push_static(StaticImageValue::Bool(value));
            }
            OpCode::Where => {
                let key = self.pop_name();
                let found = key.and_then(|key| {
                    self.dict_stack.iter().rev().find_map(|dict| {
                        self.arena
                            .dict_get(*dict, key)
                            .map(|_| ImageAbsValue::Static(StaticImageValue::Dict(*dict)))
                    })
                });
                match found {
                    Some(dict) => {
                        self.stack.push(dict);
                        self.push_static(StaticImageValue::Bool(true));
                    }
                    None => self.push_static(StaticImageValue::Bool(false)),
                }
            }
            OpCode::Begin => {
                let dict = self.pop_value();
                match dict {
                    ImageAbsValue::Static(StaticImageValue::Dict(dict)) => {
                        self.dict_stack.push(dict);
                    }
                    _ if self.mode == VmMode::Type4 => {
                        let dict = self.arena.add_dict(Vec::new());
                        self.dict_stack.push(dict);
                    }
                    _ => self.invalidate(),
                }
            }
            OpCode::End => {
                if self.dict_stack.len() > 1 {
                    self.dict_stack.pop();
                } else if self.mode != VmMode::Type4 {
                    self.invalidate();
                }
            }
            OpCode::Currentdict => {
                if let Some(dict) = self.dict_stack.last().copied() {
                    self.push_static(StaticImageValue::Dict(dict));
                } else {
                    self.push_static(StaticImageValue::Unknown);
                }
            }
            OpCode::Countdictstack => {
                self.push_static(StaticImageValue::Number((self.dict_stack.len() + 1) as f32));
            }
            OpCode::Cleardictstack => {
                let dict = self.arena.add_dict(Vec::new());
                self.dict_stack.clear();
                self.dict_stack.push(dict);
            }
            OpCode::Dict => {
                let count = self.pop_number();
                match count {
                    Some(_) => {
                        let dict = self.arena.add_dict(Vec::new());
                        self.push_static(StaticImageValue::Dict(dict));
                    }
                    None => self.push_static(StaticImageValue::Unknown),
                }
            }
            OpCode::Array => {
                let count = self.pop_number();
                match count {
                    Some(count) => {
                        let count = (count.max(0.0) as usize).min(65_536);
                        let values = vec![ImageAbsValue::Static(StaticImageValue::Null); count];
                        let array = self.arena.add_array(values);
                        self.push_static(StaticImageValue::Array(array));
                    }
                    None => self.push_static(StaticImageValue::Unknown),
                }
            }
            OpCode::Length => {
                let value = self.pop_value();
                let length = match value {
                    ImageAbsValue::Static(StaticImageValue::String(id)) => {
                        self.arena.strings.get(id).map(Vec::len)
                    }
                    ImageAbsValue::Static(StaticImageValue::Array(id)) => {
                        self.arena.arrays.get(id).map(Vec::len)
                    }
                    ImageAbsValue::Static(StaticImageValue::Dict(id)) => {
                        self.arena.dicts.get(id).map(Vec::len)
                    }
                    ImageAbsValue::Static(StaticImageValue::Name(id)) => {
                        self.program.name(id).map(|name| name.chars().count())
                    }
                    _ if self.mode == VmMode::Type4 => Some(0),
                    _ => None,
                };
                match length {
                    Some(length) => self.push_static(StaticImageValue::Number(length as f32)),
                    None => self.push_static(StaticImageValue::Unknown),
                }
            }
            OpCode::Maxlength => {
                let _ = self.pop_value();
                if self.mode == VmMode::Type4 {
                    self.push_static(StaticImageValue::Number(0.0));
                } else {
                    self.push_static(StaticImageValue::Unknown);
                }
            }
            OpCode::Cvr => {
                let value = self.pop_value();
                match Self::number_alternatives(&value, self.mode) {
                    Some(values) => self.push_numeric_alternatives(&values),
                    None if Self::is_runtime_numeric_value(&value) => {
                        self.push_runtime_unknown_integer(Self::is_integer_like(&value));
                    }
                    None => self.push_static(StaticImageValue::Unknown),
                }
            }
            OpCode::Cvi => {
                let value = self.pop_value();
                match Self::number_alternatives(&value, self.mode) {
                    Some(values) => {
                        let mapped: Vec<f32> = values
                            .into_iter()
                            .map(|value| (value as i32) as f32)
                            .collect();
                        self.push_numeric_alternatives(&mapped);
                    }
                    None if Self::is_runtime_numeric_value(&value) => {
                        self.push_static(StaticImageValue::RuntimeInteger);
                    }
                    None => self.push_static(StaticImageValue::Unknown),
                }
            }
            OpCode::Add
            | OpCode::Sub
            | OpCode::Mul
            | OpCode::Div
            | OpCode::Idiv
            | OpCode::Mod
            | OpCode::Exp => {
                let b = self.pop_value();
                let a = self.pop_value();
                match (
                    Self::number_alternatives(&a, self.mode),
                    Self::number_alternatives(&b, self.mode),
                ) {
                    (Some(a_values), Some(b_values)) => {
                        let mut out: Vec<f32> = Vec::new();
                        for a in &a_values {
                            for b in &b_values {
                                let a = *a;
                                let b = *b;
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
                                            a - (a / b).trunc() * b
                                        }
                                    }
                                    _ => a.powf(b),
                                };
                                let bits = value.to_bits();
                                if !out.iter().any(|existing| existing.to_bits() == bits) {
                                    out.push(value);
                                }
                            }
                        }
                        self.push_numeric_alternatives(&out);
                    }
                    _ if Self::is_runtime_numeric_value(&a)
                        || Self::is_runtime_numeric_value(&b) =>
                    {
                        if op == OpCode::Mod {
                            let divisor = match b {
                                ImageAbsValue::Static(StaticImageValue::Number(value)) => {
                                    Some(value)
                                }
                                ImageAbsValue::Static(StaticImageValue::Bool(value)) => {
                                    Some(if value { 1.0 } else { 0.0 })
                                }
                                _ => None,
                            };
                            if Self::is_integer_like(&a) {
                                if let Some(values) = divisor.and_then(|value| {
                                    Self::bounded_mod_alternatives(value, self.mode)
                                }) {
                                    self.push_numeric_alternatives(&values);
                                } else {
                                    self.push_runtime_unknown_numeric(false);
                                }
                            } else {
                                self.push_runtime_unknown_numeric(false);
                            }
                            return Ok(());
                        }
                        let integer_result = match op {
                            OpCode::Idiv => true,
                            OpCode::Add | OpCode::Sub | OpCode::Mul => {
                                Self::is_integer_like(&a) && Self::is_integer_like(&b)
                            }
                            _ => false,
                        };
                        self.push_runtime_unknown_integer(integer_result);
                    }
                    _ => self.push_static(StaticImageValue::Unknown),
                }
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
                let value = self.pop_value();
                match Self::number_alternatives(&value, self.mode) {
                    Some(values) => {
                        let mut out: Vec<f32> = Vec::new();
                        for value in values {
                            let mapped = match op {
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
                            let bits = mapped.to_bits();
                            if !out.iter().any(|existing| existing.to_bits() == bits) {
                                out.push(mapped);
                            }
                        }
                        self.push_numeric_alternatives(&out);
                    }
                    None if Self::is_runtime_numeric_value(&value) => {
                        let integer_result = match op {
                            OpCode::Neg | OpCode::Abs => Self::is_integer_like(&value),
                            OpCode::Floor | OpCode::Ceiling | OpCode::Round | OpCode::Truncate => {
                                true
                            }
                            _ => false,
                        };
                        self.push_runtime_unknown_integer(integer_result);
                    }
                    None => self.push_static(StaticImageValue::Unknown),
                }
            }
            OpCode::Atan => {
                let x = self.pop_value();
                let y = self.pop_value();
                match (
                    Self::number_alternatives(&y, self.mode),
                    Self::number_alternatives(&x, self.mode),
                ) {
                    (Some(y_values), Some(x_values)) => {
                        let mut out: Vec<f32> = Vec::new();
                        for y in &y_values {
                            for x in &x_values {
                                let mut degrees = y.atan2(*x).to_degrees();
                                if degrees < 0.0 {
                                    degrees += 360.0;
                                }
                                let bits = degrees.to_bits();
                                if !out.iter().any(|existing| existing.to_bits() == bits) {
                                    out.push(degrees);
                                }
                            }
                        }
                        self.push_numeric_alternatives(&out);
                    }
                    _ if Self::is_runtime_numeric_value(&y)
                        || Self::is_runtime_numeric_value(&x) =>
                    {
                        self.push_runtime_unknown_numeric(false);
                    }
                    _ => self.push_static(StaticImageValue::Unknown),
                }
            }
            OpCode::Dup => {
                if let Some(value) = self.stack.last().cloned() {
                    self.stack.push(value);
                } else if self.mode != VmMode::Type4 {
                    self.invalidate();
                }
            }
            OpCode::Exch => {
                let length = self.stack.len();
                if length >= 2 {
                    self.stack.swap(length - 1, length - 2);
                } else if self.mode != VmMode::Type4 {
                    self.invalidate();
                }
            }
            OpCode::Pop => {
                if self.stack.pop().is_none() && self.mode != VmMode::Type4 {
                    self.invalidate();
                }
            }
            OpCode::Copy => {
                let count = self.pop_number();
                if let Some(count) = count {
                    let count = count.max(0.0) as usize;
                    let length = self.stack.len();
                    if count <= length {
                        let tail = self.stack[length - count..].to_vec();
                        self.stack.extend(tail);
                    } else if self.mode != VmMode::Type4 {
                        self.invalidate();
                    }
                } else {
                    self.invalidate();
                }
            }
            OpCode::Index => {
                let index = self.pop_number();
                if let Some(index) = index {
                    let index = index.max(0.0) as usize;
                    let length = self.stack.len();
                    if index < length {
                        let value = self.stack[length - 1 - index].clone();
                        self.stack.push(value);
                    } else if self.mode != VmMode::Type4 {
                        self.invalidate();
                    }
                } else {
                    self.invalidate();
                }
            }
            OpCode::Roll => {
                let shift = self.pop_number();
                let count = self.pop_number();
                match (count, shift) {
                    (Some(count), Some(shift)) => {
                        let count = count.max(0.0) as usize;
                        let length = self.stack.len();
                        if count <= length && count > 0 {
                            let start = length - count;
                            let shift = (shift as i32).rem_euclid(count as i32) as usize;
                            self.stack[start..].rotate_right(shift);
                        } else if self.mode != VmMode::Type4 {
                            self.invalidate();
                        }
                    }
                    _ => self.invalidate(),
                }
            }
            OpCode::Clear => self.stack.clear(),
            OpCode::Count => {
                let depth = self.stack.len() as f32;
                self.push_static(StaticImageValue::Number(depth));
            }
            OpCode::Eq | OpCode::Ne | OpCode::Gt | OpCode::Ge | OpCode::Lt | OpCode::Le => {
                let b = self.pop_value();
                let a = self.pop_value();
                match (
                    Self::number_alternatives(&a, self.mode),
                    Self::number_alternatives(&b, self.mode),
                ) {
                    (Some(a_values), Some(b_values)) => {
                        let mut out = Vec::new();
                        for a in &a_values {
                            for b in &b_values {
                                let value = match op {
                                    OpCode::Eq => *a == *b,
                                    OpCode::Ne => *a != *b,
                                    OpCode::Gt => *a > *b,
                                    OpCode::Ge => *a >= *b,
                                    OpCode::Lt => *a < *b,
                                    _ => *a <= *b,
                                };
                                if !out.contains(&value) {
                                    out.push(value);
                                }
                            }
                        }
                        self.push_bool_alternatives(&out);
                    }
                    _ if Self::is_runtime_numeric_value(&a)
                        || Self::is_runtime_numeric_value(&b) =>
                    {
                        self.push_runtime_unknown_numeric(true);
                    }
                    _ => self.push_static(StaticImageValue::Unknown),
                }
            }
            OpCode::And | OpCode::Or | OpCode::Bitshift => {
                let b = self.pop_value();
                let a = self.pop_value();
                match (
                    Self::number_alternatives(&a, self.mode),
                    Self::number_alternatives(&b, self.mode),
                ) {
                    (Some(a_values), Some(b_values)) => {
                        let mut out: Vec<i32> = Vec::new();
                        for a in &a_values {
                            for b in &b_values {
                                let a = *a as i32;
                                let b = *b as i32;
                                let result = match op {
                                    OpCode::And => a & b,
                                    OpCode::Or => a | b,
                                    _ => {
                                        if b >= 0 {
                                            a.wrapping_shl(b as u32) as i32
                                        } else {
                                            a.wrapping_shr(b.unsigned_abs()) as i32
                                        }
                                    }
                                };
                                if !out.contains(&result) {
                                    out.push(result);
                                }
                            }
                        }
                        if self.mode == VmMode::Type4 {
                            let bools: Vec<bool> =
                                out.into_iter().map(|value| value != 0).collect();
                            self.push_bool_alternatives(&bools);
                        } else {
                            let numbers: Vec<f32> =
                                out.into_iter().map(|value| value as f32).collect();
                            self.push_numeric_alternatives(&numbers);
                        }
                    }
                    _ if Self::is_runtime_numeric_value(&a)
                        || Self::is_runtime_numeric_value(&b) =>
                    {
                        if op == OpCode::And && self.mode == VmMode::PostScript {
                            let number = |value: &ImageAbsValue| match value {
                                ImageAbsValue::Static(StaticImageValue::Number(value)) => {
                                    Some(*value)
                                }
                                ImageAbsValue::Static(StaticImageValue::Bool(value)) => {
                                    Some(if *value { 1.0 } else { 0.0 })
                                }
                                _ => None,
                            };
                            let mask = match (number(&a), number(&b)) {
                                (Some(mask), None) if Self::is_runtime_numeric_value(&b) => {
                                    Some(mask)
                                }
                                (None, Some(mask)) if Self::is_runtime_numeric_value(&a) => {
                                    Some(mask)
                                }
                                _ => None,
                            };
                            if let Some(values) = mask.and_then(Self::bounded_mask_alternatives) {
                                self.push_numeric_alternatives(&values);
                                return Ok(());
                            }
                        }
                        if self.mode == VmMode::Type4 {
                            self.push_static(StaticImageValue::RuntimeBool);
                        } else {
                            self.push_static(StaticImageValue::RuntimeInteger);
                        }
                    }
                    _ => self.push_static(StaticImageValue::Unknown),
                }
            }
            OpCode::Not => {
                let value = self.pop_value();
                match Self::number_alternatives(&value, self.mode) {
                    Some(values) => {
                        if self.mode == VmMode::Type4 {
                            let bools: Vec<bool> = values
                                .into_iter()
                                .map(|value| (value as i32) == 0)
                                .collect();
                            self.push_bool_alternatives(&bools);
                        } else {
                            let numbers: Vec<f32> = values
                                .into_iter()
                                .map(|value| (!(value as i32)) as f32)
                                .collect();
                            self.push_numeric_alternatives(&numbers);
                        }
                    }
                    None if Self::is_runtime_numeric_value(&value) => {
                        if self.mode == VmMode::Type4 {
                            self.push_static(StaticImageValue::RuntimeBool);
                        } else {
                            self.push_static(StaticImageValue::RuntimeInteger);
                        }
                    }
                    None => self.push_static(StaticImageValue::Unknown),
                }
            }
            OpCode::If => {
                let proc = self.pop_proc();
                let condition = self.pop_bool();
                match (condition, proc) {
                    (Some(true), Some(Some(proc))) => {
                        if self.ordered {
                            self.execute_proc(proc)?;
                        } else {
                            self.invalidate();
                        }
                    }
                    (Some(false), Some(Some(_))) => {}
                    (Some(_), Some(None)) if self.mode == VmMode::Type4 => {}
                    (None, Some(Some(proc))) if self.ordered => {
                        let base_next = self.next_image_id;
                        let base_images = self.baked.images.len();
                        let branch = self.scan_branch(Some(proc))?;
                        let branch_exited = branch.exit_requested;
                        let branch_new_images = branch.baked.images.len() > base_images;
                        let base = self.clone();
                        self.merge_conditional_branches(base_next, base_images, &branch, &base)?;
                        if self.loop_scan_depth > 0 && branch_exited && !branch_new_images {
                            // An optional runtime exit: continue simulating the
                            // non-exit path so the remaining image sequence can
                            // be baked for the bounded runtime loop.
                        } else if branch_exited {
                            self.invalidate();
                        } else if self.merge_branch_state(&base, &[&branch, &base])? {
                            if branch_new_images {
                                self.baked.fixed_mode = true;
                            }
                        } else {
                            self.invalidate();
                        }
                    }
                    (None, Some(None)) if self.mode == VmMode::Type4 => {}
                    _ => self.invalidate(),
                }
            }
            OpCode::Ifelse => {
                let alternate = self.pop_proc();
                let consequent = self.pop_proc();
                let condition = self.pop_bool();
                match (condition, consequent, alternate) {
                    (Some(condition), Some(consequent), Some(alternate)) => {
                        let selected = if condition { consequent } else { alternate };
                        if let Some(proc) = selected {
                            if self.ordered {
                                self.execute_proc(proc)?;
                            } else {
                                self.invalidate();
                            }
                        }
                    }
                    (None, Some(consequent), Some(alternate)) if self.ordered => {
                        let consequent = match consequent {
                            Some(proc) => Some(proc),
                            None if self.mode == VmMode::Type4 => None,
                            None => {
                                self.invalidate();
                                return Ok(());
                            }
                        };
                        let alternate = match alternate {
                            Some(proc) => Some(proc),
                            None if self.mode == VmMode::Type4 => None,
                            None => {
                                self.invalidate();
                                return Ok(());
                            }
                        };
                        let base_next = self.next_image_id;
                        let base_images = self.baked.images.len();
                        let base = self.clone();
                        let consequent_branch = self.scan_branch(consequent)?;
                        let alternate_branch = self.scan_branch(alternate)?;
                        let consequent_exit = consequent_branch.exit_requested;
                        let alternate_exit = alternate_branch.exit_requested;
                        let consequent_new = consequent_branch.baked.images.len() > base_images;
                        let alternate_new = alternate_branch.baked.images.len() > base_images;
                        let consequent_count = consequent_branch.baked.images.len() - base_images;
                        let alternate_count = alternate_branch.baked.images.len() - base_images;
                        self.merge_conditional_branches(
                            base_next,
                            base_images,
                            &consequent_branch,
                            &alternate_branch,
                        )?;
                        if self.loop_scan_depth > 0
                            && (consequent_exit != alternate_exit)
                            && !consequent_new
                            && !alternate_new
                        {
                            let continuing = if consequent_exit {
                                alternate_branch
                            } else {
                                consequent_branch
                            };
                            if continuing.ordered && !continuing.exit_requested {
                                let baked = self.baked.clone();
                                let next_image_id = self.next_image_id;
                                *self = continuing;
                                self.baked = baked;
                                self.next_image_id = next_image_id;
                                self.exit_requested = false;
                            } else {
                                self.invalidate();
                            }
                        } else if !consequent_exit
                            && !alternate_exit
                            && self.merge_branch_state(
                                &base,
                                &[&consequent_branch, &alternate_branch],
                            )?
                        {
                            if consequent_count != alternate_count {
                                self.baked.fixed_mode = true;
                            }
                        } else {
                            self.invalidate();
                        }
                    }
                    _ => self.invalidate(),
                }
            }
            OpCode::Repeat => {
                let proc = self.pop_proc();
                let count = self.pop_number();
                match (proc, count) {
                    (Some(proc_opt), Some(count)) => {
                        let count = (count.max(0.0) as usize).min(MAX_IMAGE_SCAN_LOOP);
                        if let Some(proc) = proc_opt {
                            for _ in 0..count {
                                if !self.ordered || self.exit_requested {
                                    break;
                                }
                                self.execute_proc(proc)?;
                            }
                            self.exit_requested = false;
                        }
                    }
                    (Some(Some(proc)), None) if self.ordered => {
                        let start = self.clone();
                        let base_next = self.next_image_id;
                        let base_images = self.baked.images.len();
                        self.execute_proc(proc)?;
                        let ordered = self.ordered;
                        let exited = self.exit_requested;
                        self.exit_requested = false;
                        let delta: Vec<(u32, ImageSpec)> =
                            self.baked.images[base_images..].to_vec();
                        let unchanged = self.existing_arena_unchanged(&start);
                        if !ordered {
                            if !delta.is_empty() {
                                return Err(Error::Unsupported(
                                    "operator \"image\": repeat body image control flow is not statically baked"
                                        .to_string(),
                                ));
                            }
                            self.invalidate();
                        } else if exited {
                            let emitted = !delta.is_empty();
                            self.continue_after_dynamic_loop(&start, emitted);
                        } else if unchanged {
                            if !delta.is_empty() {
                                self.bake_pattern_to_capacity(base_next, base_images, &delta)?;
                                self.dynamic_image_boundary = true;
                            }
                        } else {
                            let previous_stop = self.stop_at_image_capacity;
                            self.stop_at_image_capacity = true;
                            let mut iterations = 1usize;
                            while self.ordered
                                && !self.exit_requested
                                && self.baked.images.len() < JIT_HOST_COMMAND_CAPACITY as usize
                            {
                                self.execute_proc(proc)?;
                                iterations += 1;
                                if self.exit_requested {
                                    self.exit_requested = false;
                                    break;
                                }
                                if iterations >= MAX_IMAGE_SCAN_SIMULATED_LOOPS {
                                    break;
                                }
                            }
                            self.stop_at_image_capacity = previous_stop;
                            self.exit_requested = false;
                            let emitted = self.baked.images.len() > base_images;
                            self.continue_after_dynamic_loop(&start, emitted);
                        }
                    }
                    _ => self.invalidate(),
                }
            }
            OpCode::For => {
                let proc_value = self.pop_value();
                let limit_value = self.pop_value();
                let step_value = self.pop_value();
                let current_value = self.pop_value();
                let proc_opt = match proc_value {
                    ImageAbsValue::Proc(proc) => Some(Some(proc)),
                    ImageAbsValue::Static(StaticImageValue::Unknown) => None,
                    ImageAbsValue::Choice(_) => None,
                    _ if self.mode == VmMode::Type4 => Some(None),
                    _ => None,
                };
                let Some(proc_opt) = proc_opt else {
                    self.invalidate();
                    return Ok(());
                };
                let fixed_number = |value: &ImageAbsValue| -> Option<f32> {
                    match value {
                        ImageAbsValue::Static(StaticImageValue::Number(value)) => Some(*value),
                        ImageAbsValue::Static(StaticImageValue::Bool(value)) => {
                            Some(if *value { 1.0 } else { 0.0 })
                        }
                        ImageAbsValue::Static(StaticImageValue::Unknown)
                        | ImageAbsValue::Static(StaticImageValue::RuntimeNumber)
                        | ImageAbsValue::Static(StaticImageValue::RuntimeInteger)
                        | ImageAbsValue::Static(StaticImageValue::RuntimeBool) => None,
                        ImageAbsValue::Choice(_) => None,
                        _ if self.mode == VmMode::Type4 => Some(0.0),
                        _ => None,
                    }
                };
                let current_fixed = fixed_number(&current_value);
                let step_fixed = fixed_number(&step_value);
                let limit_fixed = fixed_number(&limit_value);
                if let (Some(mut current), Some(step), Some(limit)) =
                    (current_fixed, step_fixed, limit_fixed)
                {
                    let mut iterations = 0usize;
                    self.loop_scan_depth += 1;
                    while for_loop_active(current, step, limit) {
                        if iterations >= MAX_IMAGE_SCAN_LOOP {
                            self.loop_scan_depth = self.loop_scan_depth.saturating_sub(1);
                            return Err(Error::Unsupported(
                                "operator \"image\": for loop exceeds the static scan budget"
                                    .to_string(),
                            ));
                        }
                        self.push_static(StaticImageValue::Number(current));
                        current += step;
                        if let Some(proc) = proc_opt {
                            if self.ordered {
                                self.execute_proc(proc)?;
                            } else {
                                break;
                            }
                            if self.exit_requested {
                                self.exit_requested = false;
                                break;
                            }
                        } else {
                            self.stack.pop();
                        }
                        iterations += 1;
                    }
                    self.loop_scan_depth = self.loop_scan_depth.saturating_sub(1);
                    return Ok(());
                }
                let Some(proc) = proc_opt else {
                    self.invalidate();
                    return Ok(());
                };
                let start = self.clone();
                let base_images = self.baked.images.len();
                let mut iterations = 0usize;
                let mut current = current_fixed;
                self.loop_scan_depth += 1;
                loop {
                    if step_fixed == Some(0.0) {
                        break;
                    }
                    if let (Some(cur), Some(step)) = (current, step_fixed) {
                        if let Some(limit) = limit_fixed {
                            if !for_loop_active(cur, step, limit) {
                                break;
                            }
                        }
                    }
                    if iterations >= MAX_IMAGE_SCAN_SIMULATED_LOOPS {
                        break;
                    }
                    match current {
                        Some(cur) => self.push_static(StaticImageValue::Number(cur)),
                        None => self.push_static(StaticImageValue::RuntimeNumber),
                    }
                    self.execute_proc(proc)?;
                    if !self.ordered {
                        break;
                    }
                    if self.exit_requested {
                        self.exit_requested = false;
                        break;
                    }
                    if let Some(cur) = current {
                        current = step_fixed.map(|step| cur + step);
                    }
                    iterations += 1;
                    if self.baked.images.len() >= JIT_HOST_COMMAND_CAPACITY as usize {
                        break;
                    }
                }
                self.loop_scan_depth = self.loop_scan_depth.saturating_sub(1);
                let emitted_images = self.baked.images.len() > base_images;
                self.continue_after_dynamic_loop(&start, emitted_images);
            }
            OpCode::Forall => {
                let proc = self.pop_proc();
                let collection = self.pop_value();
                match proc {
                    Some(proc) => {
                        if let ImageAbsValue::Choice(alternatives) = collection {
                            let mut flattened = Vec::new();
                            let mut pending = alternatives;
                            while let Some(alternative) = pending.pop() {
                                match alternative {
                                    ImageAbsValue::Choice(inner) => pending.extend(inner),
                                    other => flattened.push(other),
                                }
                            }
                            flattened.reverse();
                            if !self.ordered || flattened.is_empty() {
                                self.invalidate();
                                return Ok(());
                            }
                            let Some(proc) = proc else {
                                if self.mode == VmMode::Type4 {
                                    return Ok(());
                                }
                                self.invalidate();
                                return Ok(());
                            };
                            let base_next = self.next_image_id;
                            let base_images = self.baked.images.len();
                            let base = self.clone();
                            let mut branches = Vec::with_capacity(flattened.len());
                            let mut all_collections = true;
                            for alternative in flattened {
                                let Some(items) = base.forall_collection_items(&alternative) else {
                                    all_collections = false;
                                    break;
                                };
                                let mut branch = base.clone();
                                branch.loop_scan_depth += 1;
                                for item in items {
                                    if !branch.ordered || branch.exit_requested {
                                        break;
                                    }
                                    branch.stack.push(item);
                                    let result = branch.execute_proc(proc);
                                    if let Err(error) = result {
                                        branch.loop_scan_depth =
                                            branch.loop_scan_depth.saturating_sub(1);
                                        return Err(error);
                                    }
                                }
                                branch.loop_scan_depth = branch.loop_scan_depth.saturating_sub(1);
                                branch.exit_requested = false;
                                branches.push(branch);
                            }
                            if !all_collections || branches.is_empty() {
                                self.invalidate();
                                return Ok(());
                            }
                            let counts: Vec<usize> = branches
                                .iter()
                                .map(|branch| branch.baked.images.len().saturating_sub(base_images))
                                .collect();
                            let differing_counts = counts.iter().any(|count| *count != counts[0]);
                            self.merge_dynamic_branches(base_next, base_images, &branches)?;
                            if differing_counts {
                                self.baked.fixed_mode = true;
                            }
                            let branch_refs: Vec<&Self> = branches.iter().collect();
                            if self.merge_branch_state(&base, &branch_refs)? {
                                if self.baked.images.len() > base_images {
                                    self.baked.fixed_mode = true;
                                }
                            } else {
                                self.invalidate();
                            }
                            return Ok(());
                        }
                        let items = self.forall_collection_items(&collection);
                        match items {
                            Some(items) => {
                                if let Some(proc) = proc {
                                    self.loop_scan_depth += 1;
                                    for item in items {
                                        if !self.ordered || self.exit_requested {
                                            break;
                                        }
                                        self.stack.push(item);
                                        let result = self.execute_proc(proc);
                                        if let Err(error) = result {
                                            self.loop_scan_depth =
                                                self.loop_scan_depth.saturating_sub(1);
                                            return Err(error);
                                        }
                                    }
                                    if self.exit_requested {
                                        self.exit_requested = false;
                                    }
                                    self.loop_scan_depth = self.loop_scan_depth.saturating_sub(1);
                                }
                            }
                            None => self.invalidate(),
                        }
                    }
                    None => self.invalidate(),
                }
            }
            OpCode::Loop => {
                let proc = self.pop_proc();
                match proc {
                    Some(Some(proc)) if self.ordered => {
                        let outer_start = self.clone();
                        let base_images_total = self.baked.images.len();
                        let mut iterations = 0usize;
                        let previous_stop = self.stop_at_image_capacity;
                        self.stop_at_image_capacity = true;
                        loop {
                            let start = self.clone();
                            let base_next = self.next_image_id;
                            let base_images = self.baked.images.len();
                            self.loop_scan_depth += 1;
                            self.exit_requested = false;
                            let result = self.execute_proc(proc);
                            self.loop_scan_depth = self.loop_scan_depth.saturating_sub(1);
                            if let Err(error) = result {
                                self.stop_at_image_capacity = previous_stop;
                                return Err(error);
                            }
                            let exited = self.exit_requested;
                            self.exit_requested = false;
                            let delta: Vec<(u32, ImageSpec)> =
                                self.baked.images[base_images..].to_vec();
                            if !self.ordered {
                                self.stop_at_image_capacity = previous_stop;
                                if !delta.is_empty() {
                                    return Err(Error::Unsupported(
                                        "operator \"image\": loop body image control flow is not statically baked"
                                            .to_string(),
                                    ));
                                }
                                self.invalidate();
                                return Ok(());
                            }
                            if exited {
                                self.stop_at_image_capacity = previous_stop;
                                return Ok(());
                            }
                            if self.existing_arena_unchanged(&start) {
                                self.stop_at_image_capacity = previous_stop;
                                if delta.is_empty() {
                                    self.invalidate();
                                    return Ok(());
                                }
                                self.bake_pattern_to_capacity(base_next, base_images, &delta)?;
                                self.dynamic_image_boundary = true;
                                return Ok(());
                            }
                            if self.baked.images.len() >= JIT_HOST_COMMAND_CAPACITY as usize {
                                self.stop_at_image_capacity = previous_stop;
                                let emitted_images = self.baked.images.len() > base_images_total;
                                self.continue_after_dynamic_loop(&outer_start, emitted_images);
                                return Ok(());
                            }
                            iterations += 1;
                            if iterations >= MAX_IMAGE_SCAN_SIMULATED_LOOPS {
                                self.stop_at_image_capacity = previous_stop;
                                if delta.is_empty() {
                                    let emitted_images =
                                        self.baked.images.len() > base_images_total;
                                    self.continue_after_dynamic_loop(&outer_start, emitted_images);
                                    return Ok(());
                                }
                                return Err(Error::Unsupported(
                                    "operator \"image\": loop exceeds the static scan budget"
                                        .to_string(),
                                ));
                            }
                        }
                    }
                    _ => {
                        self.invalidate();
                    }
                }
            }
            OpCode::Exit => {
                if self.loop_scan_depth > 0 {
                    self.exit_requested = true;
                } else {
                    self.invalidate();
                }
            }
            OpCode::Stopped => {
                let proc = self.pop_proc();
                match proc {
                    Some(Some(proc)) => {
                        if self.ordered {
                            self.execute_proc(proc)?;
                        } else {
                            self.invalidate();
                        }
                        self.push_static(StaticImageValue::Bool(false));
                    }
                    Some(None) => self.push_static(StaticImageValue::Bool(false)),
                    None => self.invalidate(),
                }
            }
            OpCode::Bind => {
                let value = self.pop_value();
                if matches!(value, ImageAbsValue::Proc(_)) {
                    self.stack.push(value);
                } else if self.mode != VmMode::Type4 {
                    self.invalidate();
                }
            }
            OpCode::Save => {
                let save_id = self.saves.len();
                self.saves.push(ScanSaveFrame {
                    arena: self.arena.clone(),
                    dict_stack: self.dict_stack.clone(),
                });
                self.stack.push(ImageAbsValue::Save(save_id));
            }
            OpCode::Restore => {
                let save = self.pop_value();
                match save {
                    ImageAbsValue::Save(save_id) if save_id < self.saves.len() => {
                        let frame = self.saves[save_id].clone();
                        self.arena = frame.arena;
                        self.dict_stack = frame.dict_stack;
                        self.saves.truncate(save_id + 1);
                    }
                    _ if self.mode == VmMode::Type4 => {}
                    _ => self.invalidate(),
                }
            }
            OpCode::Showpage => {
                self.invalidate();
            }
            _ => self.stack.clear(),
        }
        Ok(())
    }

    fn push_baked_image_entry(&mut self, spec: ImageSpec) -> Result<(), Error> {
        if self.baked.images.len() >= JIT_HOST_COMMAND_CAPACITY as usize {
            if self.stop_at_image_capacity || self.baked.fixed_mode {
                return Ok(());
            }
            return Err(Error::Unsupported(
                "operator \"image\": more than the JIT host-command queue capacity of image executions"
                    .to_string(),
            ));
        }
        let image_id = self.next_image_id;
        self.next_image_id = self
            .next_image_id
            .checked_add(1)
            .ok_or_else(|| Error::Unsupported("too many baked image dictionaries".to_string()))?;
        self.baked.images.push((image_id, spec));
        Ok(())
    }

    fn decode_error(&self, detail: String) -> Error {
        Error::Unsupported(format!(
            "operator \"image\": {detail} (the wasm JIT bakes image specs at compile time and has no host image decoder/rasterizer import; the VM set_image_decoder hook is not available to compiled modules)"
        ))
    }

    fn decode_image_dict_variants(
        &self,
        dict_id: usize,
    ) -> Result<Vec<(u32, ImageSpec, Option<[f32; 6]>)>, Error> {
        expand_image_dict_alternatives(
            self.program,
            &self.arena,
            dict_id,
            self.host_decoder.as_deref(),
        )
        .map_err(|detail| self.decode_error(detail))
    }

    fn mark_host_decode_site(&mut self, site: (u32, u32)) -> Result<(), Error> {
        match self.baked.sites.get(&site) {
            None | Some(BakedImageSite::NonDictionary) | Some(BakedImageSite::HostDecode) => {
                self.baked.sites.insert(site, BakedImageSite::HostDecode);
                self.baked.host_fallback_sites.insert(site);
                self.baked.fixed_mode = true;
                Ok(())
            }
            Some(BakedImageSite::EmptyStack) => {
                self.baked.sites.insert(site, BakedImageSite::HostDecode);
                self.baked.host_fallback_sites.insert(site);
                self.baked.fixed_mode = true;
                Ok(())
            }
            Some(_) => {
                self.baked.host_fallback_sites.insert(site);
                self.baked.fixed_mode = true;
                Ok(())
            }
        }
    }

    fn mark_non_dict_site(&mut self, site: (u32, u32)) -> Result<(), Error> {
        match self.baked.sites.get(&site) {
            None => {
                self.baked.sites.insert(site, BakedImageSite::NonDictionary);
                Ok(())
            }
            Some(BakedImageSite::NonDictionary) | Some(BakedImageSite::HostDecode) => Ok(()),
            Some(BakedImageSite::Spec { .. })
            | Some(BakedImageSite::Dynamic { .. })
            | Some(BakedImageSite::Fixed { .. }) => {
                if self.host_image_decode {
                    self.mark_host_decode_site(site)
                } else {
                    self.baked.non_dict_sites.insert(site);
                    self.baked.fixed_mode = true;
                    Ok(())
                }
            }
            Some(BakedImageSite::EmptyStack) => {
                self.baked.sites.insert(site, BakedImageSite::NonDictionary);
                self.baked.fixed_mode = true;
                Ok(())
            }
        }
    }

    fn record_image_site(
        &mut self,
        site: (u32, u32),
        hash: u32,
        spec: &ImageSpec,
        matrix: Option<[f32; 6]>,
    ) -> Result<(), Error> {
        self.record_observation(site, hash, spec, matrix);
        match self.baked.sites.get(&site).cloned() {
            None => {
                self.baked
                    .sites
                    .insert(site, BakedImageSite::Spec { matrix });
            }
            Some(BakedImageSite::Spec {
                matrix: existing_matrix,
            }) => {
                if !image_matrices_equal(existing_matrix, matrix) {
                    self.baked.fixed_mode = true;
                }
            }
            Some(BakedImageSite::NonDictionary) => {
                self.baked
                    .sites
                    .insert(site, BakedImageSite::Spec { matrix });
                self.baked.non_dict_sites.insert(site);
                self.baked.fixed_mode = true;
            }
            Some(BakedImageSite::HostDecode) => {}
            Some(BakedImageSite::EmptyStack) => {
                self.baked
                    .sites
                    .insert(site, BakedImageSite::Spec { matrix });
                self.baked.fixed_mode = true;
            }
            Some(BakedImageSite::Dynamic { .. }) | Some(BakedImageSite::Fixed { .. }) => {}
        }
        Ok(())
    }

    fn handle_decoded_image_variants(
        &mut self,
        site: (u32, u32),
        decoded: Vec<(u32, ImageSpec, Option<[f32; 6]>)>,
        has_non_dict: bool,
        has_host_fallback: bool,
    ) -> Result<(), Error> {
        if decoded.is_empty() {
            if has_host_fallback || self.host_image_decode {
                return self.mark_host_decode_site(site);
            }
            if has_non_dict {
                return self.mark_non_dict_site(site);
            }
            return Err(Error::Unsupported(
                "operator \"image\" requires a statically known dictionary".to_string(),
            ));
        }
        let mut deduped: Vec<(u32, ImageSpec, Option<[f32; 6]>)> =
            Vec::with_capacity(decoded.len());
        for variant in decoded {
            if !deduped.contains(&variant) {
                deduped.push(variant);
            }
        }
        let first_spec = deduped[0].1.clone();
        let first_matrix = deduped[0].2;
        let all_same = deduped.iter().all(|(_, spec, matrix)| {
            *spec == first_spec && image_matrices_equal(*matrix, first_matrix)
        });
        for (hash, spec, matrix) in &deduped {
            self.record_image_site(site, *hash, spec, *matrix)?;
        }
        if has_non_dict {
            self.baked.non_dict_sites.insert(site);
            self.baked.fixed_mode = true;
        }
        if has_host_fallback {
            self.baked.host_fallback_sites.insert(site);
            self.baked.fixed_mode = true;
        }
        if all_same && !has_host_fallback && !has_non_dict {
            self.push_baked_image_entry(first_spec)?;
        } else {
            self.baked.fixed_mode = true;
            let mut pushed_specs: Vec<ImageSpec> = Vec::new();
            for (_, spec, _) in deduped {
                if !pushed_specs.contains(&spec) {
                    pushed_specs.push(spec.clone());
                    self.push_baked_image_entry(spec)?;
                }
            }
        }
        Ok(())
    }

    fn handle_image_choice(
        &mut self,
        site: (u32, u32),
        alternatives: Vec<ImageAbsValue>,
    ) -> Result<(), Error> {
        let mut flattened = Vec::new();
        let mut pending = alternatives;
        while let Some(alternative) = pending.pop() {
            match alternative {
                ImageAbsValue::Choice(inner) => pending.extend(inner),
                other => flattened.push(other),
            }
        }
        flattened.reverse();
        if flattened.is_empty() {
            return Err(Error::Unsupported(
                "operator \"image\" requires a statically known dictionary".to_string(),
            ));
        }
        if self.host_image_decode
            && matches!(
                self.baked.sites.get(&site),
                Some(BakedImageSite::HostDecode)
            )
        {
            return Ok(());
        }
        let mut decoded: Vec<(u32, ImageSpec, Option<[f32; 6]>)> = Vec::new();
        let mut has_host_fallback = false;
        let mut has_non_dict = false;
        for alternative in flattened {
            match alternative {
                ImageAbsValue::Static(StaticImageValue::Dict(dict_id)) => {
                    match self.decode_image_dict_variants(dict_id) {
                        Ok(variants) => decoded.extend(variants),
                        Err(_) if self.host_image_decode => has_host_fallback = true,
                        Err(error) => return Err(error),
                    }
                }
                ImageAbsValue::Static(StaticImageValue::Unknown) => {
                    if self.host_image_decode {
                        has_host_fallback = true;
                    } else {
                        return Err(Error::Unsupported(
                            "operator \"image\" requires a statically known dictionary (unbounded runtime operand cannot be baked at compile time)".to_string(),
                        ));
                    }
                }
                ImageAbsValue::Choice(_) => unreachable!("choices are flattened above"),
                _ => {
                    if self.host_image_decode {
                        has_host_fallback = true;
                    } else {
                        has_non_dict = true;
                    }
                }
            }
        }
        self.handle_decoded_image_variants(site, decoded, has_non_dict, has_host_fallback)
    }

    fn handle_image(&mut self, proc: u32, pc: u32) -> Result<(), Error> {
        if !self.alt_stacks.is_empty() {
            return self.apply_to_shapes(|state| state.handle_image(proc, pc));
        }
        self.check_pending_shape_error()?;
        let site = (proc, pc);
        if !self.ordered {
            if self.host_image_decode {
                return self.mark_host_decode_site(site);
            }
            return Err(Error::Unsupported(
                "operator \"image\" after dynamic control flow is not statically baked".to_string(),
            ));
        }
        if self.dynamic_image_boundary {
            self.baked.fixed_mode = true;
        }
        if self.stack.is_empty() {
            if let Some(existing) = self.baked.sites.get(&site) {
                if matches!(existing, BakedImageSite::EmptyStack) {
                    return Ok(());
                }
                self.dynamic_image_boundary = true;
                return Ok(());
            }
            self.baked.sites.insert(site, BakedImageSite::EmptyStack);
            return Ok(());
        }
        let value = self.pop_value();
        match value {
            ImageAbsValue::Static(StaticImageValue::Dict(dict_id)) => {
                if self.host_image_decode
                    && matches!(
                        self.baked.sites.get(&site),
                        Some(BakedImageSite::HostDecode)
                    )
                {
                    return Ok(());
                }
                if self.host_image_decode
                    && matches!(
                        self.baked.sites.get(&site),
                        Some(BakedImageSite::NonDictionary)
                    )
                {
                    return self.mark_host_decode_site(site);
                }
                match self.decode_image_dict_variants(dict_id) {
                    Ok(variants) => {
                        self.handle_decoded_image_variants(site, variants, false, false)?;
                    }
                    Err(_error) if self.host_image_decode => {
                        self.mark_host_decode_site(site)?;
                    }
                    Err(error) => return Err(error),
                }
            }
            ImageAbsValue::Choice(alternatives) => {
                return self.handle_image_choice(site, alternatives);
            }
            ImageAbsValue::Static(StaticImageValue::Unknown) => {
                if self.host_image_decode {
                    return self.mark_host_decode_site(site);
                }
                return Err(Error::Unsupported(
                    "operator \"image\" requires a statically known dictionary (unbounded runtime operand cannot be baked at compile time)".to_string(),
                ));
            }
            _ => {
                self.mark_non_dict_site(site)?;
            }
        }
        Ok(())
    }

    fn scan_branch(&self, proc: Option<u32>) -> Result<Self, Error> {
        let mut branch = self.clone();
        if let Some(proc) = proc {
            branch.execute_proc(proc)?;
        }
        Ok(branch)
    }

    fn merge_conditional_branches(
        &mut self,
        base_next: u32,
        base_images: usize,
        first: &Self,
        second: &Self,
    ) -> Result<(), Error> {
        let first_images = first.baked.images.get(base_images..).unwrap_or(&[]);
        let second_images = second.baked.images.get(base_images..).unwrap_or(&[]);
        let count = first_images.len().max(second_images.len());
        if self.baked.images.len().saturating_add(count) > JIT_HOST_COMMAND_CAPACITY as usize {
            return Err(Error::Unsupported(
                "operator \"image\": conditional branches exceed the JIT host-command queue capacity"
                    .to_string(),
            ));
        }
        let mut merged = Vec::with_capacity(count);
        for index in 0..count {
            let spec = match (first_images.get(index), second_images.get(index)) {
                (Some(left), Some(right)) => {
                    if left.1 != right.1 {
                        self.baked.fixed_mode = true;
                    }
                    left.1.clone()
                }
                (Some(entry), None) | (None, Some(entry)) => entry.1.clone(),
                (None, None) => unreachable!(),
            };
            let id = base_next.checked_add(index as u32).ok_or_else(|| {
                Error::Unsupported("too many baked image dictionaries".to_string())
            })?;
            merged.push((id, spec));
        }
        self.baked.images.truncate(base_images);
        self.baked.images.extend(merged);
        self.next_image_id = base_next
            .checked_add(count as u32)
            .ok_or_else(|| Error::Unsupported("too many baked image dictionaries".to_string()))?;
        for branch in [first, second] {
            self.merge_branch_sites(branch)?;
        }
        Ok(())
    }

    fn execute_proc(&mut self, proc: u32) -> Result<(), Error> {
        if self.executing.len() >= MAX_IMAGE_SCAN_RECURSION {
            return Err(Error::Unsupported(
                "operator \"image\": recursive procedure execution exceeds the static scan depth"
                    .to_string(),
            ));
        }
        self.scan_proc(proc)
    }

    fn scan_proc(&mut self, proc: u32) -> Result<(), Error> {
        if self.executing.len() >= MAX_IMAGE_SCAN_RECURSION {
            return Err(Error::Unsupported(
                "operator \"image\": recursive procedure execution exceeds the static scan depth"
                    .to_string(),
            ));
        }
        self.executing.push(proc);
        let result = self.scan_proc_body(proc);
        self.executing.pop();
        result
    }

    fn scan_proc_body(&mut self, proc: u32) -> Result<(), Error> {
        let program = self.program;
        for (pc, inst) in program.instructions(proc).enumerate() {
            if self.exit_requested {
                break;
            }
            self.steps += 1;
            if self.steps > MAX_IMAGE_SCAN_STEPS {
                return Err(Error::Unsupported(
                    "operator \"image\": static scan exceeds the instruction budget".to_string(),
                ));
            }
            match inst.decode() {
                InstKind::Number(id) => {
                    let value = program
                        .number(id)
                        .map(StaticImageValue::Number)
                        .unwrap_or(StaticImageValue::Unknown);
                    self.push_static(value);
                }
                InstKind::String(id) => {
                    let value = program
                        .string(id)
                        .map(|bytes| {
                            let string = self.arena.add_string(bytes.to_vec());
                            StaticImageValue::String(string)
                        })
                        .unwrap_or(StaticImageValue::Unknown);
                    self.push_static(value);
                }
                InstKind::LiteralName(id) => {
                    self.push_static(StaticImageValue::Name(id));
                }
                InstKind::Proc(id) => {
                    self.push_value(ImageAbsValue::Proc(id));
                }
                InstKind::Op(op) => self.scan_image_op(op)?,
                InstKind::Name(id) => self.scan_named(proc, pc as u32, id)?,
            }
            self.check_pending_shape_error()?;
        }
        Ok(())
    }

    fn scan_named(&mut self, proc: u32, pc: u32, id: u32) -> Result<(), Error> {
        if !self.alt_stacks.is_empty() {
            return self.apply_to_shapes(|state| state.scan_named(proc, pc, id));
        }
        self.check_pending_shape_error()?;
        let program = self.program;
        let Some(name) = program.name(id) else {
            self.invalidate();
            return Ok(());
        };
        if let Some(value) = self.lookup_dict(id) {
            match value {
                ImageAbsValue::Static(value) => {
                    self.push_static(value);
                }
                ImageAbsValue::Proc(proc) => {
                    if self.ordered {
                        self.execute_proc(proc)?;
                    } else {
                        self.invalidate();
                    }
                }
                ImageAbsValue::Mark => {
                    self.push_value(ImageAbsValue::Mark);
                }
                ImageAbsValue::Save(save) => {
                    self.push_value(ImageAbsValue::Save(save));
                }
                ImageAbsValue::Choice(alternatives) => {
                    let all_callable = !alternatives.is_empty()
                        && alternatives.iter().all(|alternative| {
                            matches!(
                                alternative,
                                ImageAbsValue::Proc(_)
                                    | ImageAbsValue::Static(StaticImageValue::Name(_))
                                    | ImageAbsValue::Choice(_)
                            )
                        });
                    if all_callable && self.ordered {
                        self.exec_alternatives(alternatives)?;
                    } else {
                        self.push_value(ImageAbsValue::Choice(alternatives));
                    }
                }
            }
        } else if name == "image" {
            self.handle_image(proc, pc)?;
        } else if name == "showimageid" {
            let _ = self.pop_value();
        } else if let Some(op) = OpCode::from_name(name) {
            self.scan_image_op(op)?;
        } else {
            self.invalidate();
        }
        Ok(())
    }
}

fn bake_image_sites(
    program: &PsProgram,
    mode: VmMode,
    inputs: usize,
    host_image_decode: bool,
    host_decoder: Option<Arc<dyn Fn(&PsDict) -> Option<ImageSpec>>>,
) -> Result<BakedImages, Error> {
    if !program_uses_image_operator(program) {
        return Ok(BakedImages::default());
    }
    let mut scanner = ImageScanState::new(program, mode, inputs, host_image_decode, host_decoder);
    scanner.scan_proc(program.entry())?;
    scanner.finish_baked()
}

fn is_postscript_file_operator(name: &str) -> bool {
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

fn postscript_file_operator(program: &PsProgram) -> Option<&str> {
    for proc in 0..program.proc_count() as u32 {
        for inst in program.instructions(proc) {
            if let InstKind::Name(id) = inst.decode() {
                if let Some(name) = program.name(id) {
                    if is_postscript_file_operator(name) {
                        return Some(name);
                    }
                }
            }
        }
    }
    None
}

fn program_uses_showimageid(program: &PsProgram) -> bool {
    for proc in 0..program.proc_count() as u32 {
        for inst in program.instructions(proc) {
            match inst.decode() {
                InstKind::Name(id) | InstKind::LiteralName(id)
                    if program.name(id) == Some("showimageid") =>
                {
                    return true;
                }
                _ => {}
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
                    | OpCode::Show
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
                    | OpCode::FillStroke
                    | OpCode::EofillStroke
                    | OpCode::BeginGroup
                    | OpCode::EndGroup
                    | OpCode::SetSoftMask
                    | OpCode::ClearSoftMask
                    | OpCode::SetFillPattern
                    | OpCode::SetStrokePattern
                    | OpCode::SetFillShading
                    | OpCode::SetStrokeShading
                    | OpCode::ShowShading
                    | OpCode::EndText
                    | OpCode::SetFillProfile
                    | OpCode::SetStrokeProfile
                    | OpCode::SetRenderIntent
                    | OpCode::SetBlackPoint
                    | OpCode::BeginGroupMeta => return true,
                    _ => {}
                }
            }
        }
    }
    program_uses_showimageid(program)
        || program_uses_image_operator(program)
        || program_names_any(program, op_uses_page_state_op)
}

fn op_uses_page_state_op(op: OpCode) -> bool {
    matches!(
        op,
        OpCode::Showpage
            | OpCode::Show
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
            | OpCode::FillStroke
            | OpCode::EofillStroke
            | OpCode::BeginGroup
            | OpCode::EndGroup
            | OpCode::SetSoftMask
            | OpCode::ClearSoftMask
            | OpCode::SetFillPattern
            | OpCode::SetStrokePattern
            | OpCode::SetFillShading
            | OpCode::SetStrokeShading
            | OpCode::ShowShading
            | OpCode::EndText
            | OpCode::SetFillProfile
            | OpCode::SetStrokeProfile
            | OpCode::SetRenderIntent
            | OpCode::SetBlackPoint
            | OpCode::BeginGroupMeta
    )
}

fn host_text_bit(register: HostRegister) -> u32 {
    debug_assert!(register.index() < 32);
    1u32 << register.index()
}

fn text_matrix_presence_mask() -> u32 {
    [
        HostRegister::TextMatrixA,
        HostRegister::TextMatrixB,
        HostRegister::TextMatrixC,
        HostRegister::TextMatrixD,
        HostRegister::TextMatrixE,
        HostRegister::TextMatrixF,
    ]
    .into_iter()
    .fold(0, |mask, register| mask | host_text_bit(register))
}

fn op_emits_state_command(op: OpCode) -> bool {
    matches!(
        op,
        OpCode::Gsave
            | OpCode::Grestore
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
            | OpCode::SetDash
    )
}

fn program_uses_state_commands(program: &PsProgram) -> bool {
    for proc in 0..program.proc_count() as u32 {
        for inst in program.instructions(proc) {
            if let InstKind::Op(op) = inst.decode() {
                if op_emits_state_command(op) {
                    return true;
                }
            }
        }
    }
    false
}

#[derive(Clone, Copy, Debug)]
enum CommandArg {
    Const(f32),
    Local(u32),
}

struct ProcHelper {
    proc: u32,
    locals: Vec<(u32, ValType)>,
    body: Vec<Instruction<'static>>,
}

struct OpHelper {
    name_id: u32,
    locals: Vec<(u32, ValType)>,
    body: Vec<Instruction<'static>>,
}

fn referenced_proc_ids(program: &PsProgram) -> Vec<u32> {
    let mut ids = Vec::new();
    for proc in 0..program.proc_count() as u32 {
        for inst in program.instructions(proc) {
            if let InstKind::Proc(id) = inst.decode() {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
    }
    ids
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum DictField {
    KnownNumber(f32),
    Other,
    Dynamic,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct StaticDict {
    font_id: Option<DictField>,
    code_bytes: Option<DictField>,
    code_length: Option<DictField>,
}

#[derive(Clone, Debug, PartialEq)]
enum Slot {
    Number(Option<f32>),
    Bool(Option<bool>),
    Proc(u32),
    Mark,
    Name(u32),
    String(u32),
    Array,
    Dict(Option<StaticDict>),
    Save,
}

impl Slot {
    fn number_value(&self) -> Option<f32> {
        match self {
            Self::Number(value) => *value,
            Self::Bool(value) => value.map(|flag| if flag { 1.0 } else { 0.0 }),
            _ => None,
        }
    }

    fn is_number_like(&self) -> bool {
        matches!(self, Self::Number(_) | Self::Bool(_))
    }
}

fn parse_static_dict(program: &PsProgram, entries: &[Slot]) -> Option<StaticDict> {
    let mut spec = StaticDict::default();
    for pair in entries.chunks_exact(2) {
        let Slot::Name(key_id) = &pair[0] else {
            continue;
        };
        let field = match &pair[1] {
            Slot::Number(Some(value)) => DictField::KnownNumber(*value),
            Slot::Bool(Some(value)) => DictField::KnownNumber(if *value { 1.0 } else { 0.0 }),
            Slot::Number(None) | Slot::Bool(None) => DictField::Dynamic,
            _ => DictField::Other,
        };
        match program.name(*key_id) {
            Some("FontId") => spec.font_id = Some(field),
            Some("CodeBytes") => spec.code_bytes = Some(field),
            Some("CodeLength") => spec.code_length = Some(field),
            _ => {}
        }
    }
    Some(spec)
}

struct Compiler<'a> {
    program: &'a PsProgram,
    fonts: &'a BakedFonts,
    baked_images: &'a BakedImages,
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
    /// Runtime loop-depth locals aligned with `loop_targets`.
    loop_depths: Vec<u32>,
    /// Nesting level of the per-sample block (`showpage` jumps to its end).
    sample_target: Option<usize>,
    /// True when the program touches `showpage` or host-command operators, so
    /// per-sample page/command state must be reset.  Pure numeric Type 4
    /// programs skip those stores.
    page_state: bool,
    /// True when the program uses tagged names/strings/containers or the
    /// dictionary/save operators, so the heap and dict stack reset per sample.
    heap_state: bool,
    /// Operand-stack ceiling.  Programs that touch numeric host state reserve
    /// the top of the scratch region for it; pure numeric programs can use the
    /// whole scratch region as stack.
    stack_limit: u32,
    /// Emit per-instruction sampling counters/ring.
    instrument: bool,
    /// Host-command protocol selected at compile time.
    mode: VmMode,
    /// Statically emitted host-command sites; bounded by the queue capacity.
    command_sites: u32,
    /// True when the compiled body can dispatch to a runtime procedure value.
    dynamic_dispatch: bool,
    /// True while emitting an internal procedure helper function.
    is_proc_helper: bool,
    /// Number of optional host imports before `eval` (shifts helper indices).
    extra_imports: u32,
    /// Absolute function index of the optional image-decoder import.
    host_image_import: Option<u32>,
    /// Absolute function index of the optional file-table import.
    host_file_import: Option<u32>,
    /// True when the host file-table import is available to compiled modules.
    has_host_file_table: bool,
    pc_map: Vec<PcMapEntry>,
}

impl<'a> Compiler<'a> {
    fn new(
        program: &'a PsProgram,
        inputs: usize,
        outputs: usize,
        options: CompileOptions,
        fonts: &'a BakedFonts,
        baked_images: &'a BakedImages,
        host_imports: (u32, Option<u32>, Option<u32>),
    ) -> Self {
        let memory = options.memory;
        let mode = options.mode;
        let page_protocol = mode != VmMode::Type4;
        let uses_file_ops = mode == VmMode::PostScript
            && options.host_file_table
            && program_has_file_operator_name(program);
        let locals = vec![
            ValType::I32, // IP
            ValType::I32, // OP
            ValType::I32, // SP
            ValType::I32, // SAMPLE
            ValType::F32, // TMP_F32
            ValType::I32, // AVAIL
            ValType::I32, // START
            ValType::I32, // reserved (historical IDX slot)
            ValType::F32, // TMP2_F32
            ValType::I32, // SAMPLE_TMP
            ValType::I32, // SAMPLE_SLOT
        ];
        Self {
            program,
            fonts,
            baked_images,
            inputs,
            outputs,
            memory,
            body: Vec::new(),
            locals,
            max_depth: inputs,
            dynamic_stack: false,
            nesting: 0,
            loop_targets: Vec::new(),
            loop_depths: Vec::new(),
            sample_target: None,
            page_state: program_uses_page_state(program)
                || (page_protocol && program_uses_state_commands(program)),
            heap_state: program_uses_heap(program)
                || uses_file_ops
                || baked_images.needs_host_image_import(),
            stack_limit: if program_uses_host_state(program) {
                STACK_LIMIT_BYTES
            } else {
                STACK_BYTES
            },
            instrument: options.instrument,
            mode,
            command_sites: 0,
            dynamic_dispatch: false,
            is_proc_helper: false,
            extra_imports: host_imports.0,
            host_image_import: host_imports.1,
            host_file_import: host_imports.2,
            has_host_file_table: options.host_file_table,
            pc_map: Vec::new(),
        }
    }

    fn page_protocol(&self) -> bool {
        self.mode != VmMode::Type4
    }

    fn alloc_local(&mut self, ty: ValType) -> u32 {
        let index = 4 + self.locals.len() as u32;
        self.locals.push(ty);
        index
    }

    fn child_compiler(&self) -> Compiler<'a> {
        let mut child = Compiler::new(
            self.program,
            0,
            0,
            CompileOptions {
                memory: self.memory,
                instrument: false,
                mode: self.mode,
                host_image_decode: self.host_image_import.is_some(),
                host_file_table: self.has_host_file_table,
            },
            self.fonts,
            self.baked_images,
            (
                self.extra_imports,
                self.host_image_import,
                self.host_file_import,
            ),
        );
        child.has_host_file_table = self.has_host_file_table;
        child
    }

    fn compile_proc_helper(&self, proc_id: u32) -> Option<ProcHelper> {
        let mut child = self.child_compiler();
        child.dynamic_stack = true;
        child.is_proc_helper = true;
        let mut state = Vec::new();
        if child.compile_proc(proc_id, &mut state).is_err() {
            return None;
        }
        let mut body = Vec::with_capacity(child.body.len() + 3);
        body.push(Instruction::LocalGet(1));
        body.push(Instruction::LocalSet(SP));
        body.extend(child.body);
        body.push(Instruction::LocalGet(SP));
        body.push(Instruction::End);
        let locals = child.locals.into_iter().map(|ty| (1u32, ty)).collect();
        Some(ProcHelper {
            proc: proc_id,
            locals,
            body,
        })
    }

    fn compile_op_helper(&self, name_id: u32, name: &str) -> Option<OpHelper> {
        let op = OpCode::from_name(name)?;
        let mut child = self.child_compiler();
        child.dynamic_stack = true;
        child.is_proc_helper = true;
        let mut state = Vec::new();
        if child.compile_op(op.name(), &mut state).is_err() {
            return None;
        }
        let mut body = Vec::with_capacity(child.body.len() + 3);
        body.push(Instruction::LocalGet(1));
        body.push(Instruction::LocalSet(SP));
        body.extend(child.body);
        body.push(Instruction::LocalGet(SP));
        body.push(Instruction::End);
        let locals = child.locals.into_iter().map(|ty| (1u32, ty)).collect();
        Some(OpHelper {
            name_id,
            locals,
            body,
        })
    }

    fn compile_file_op_helper(&self, name_id: u32, name: &str) -> Option<OpHelper> {
        if self.mode != VmMode::PostScript
            || !self.has_host_file_table
            || !is_postscript_file_operator(name)
        {
            return None;
        }
        let mut child = self.child_compiler();
        child.dynamic_stack = true;
        child.is_proc_helper = true;
        let mut state = Vec::new();
        if child.compile_file_operator(name, &mut state).is_err() {
            return None;
        }
        let mut body = Vec::with_capacity(child.body.len() + 3);
        body.push(Instruction::LocalGet(1));
        body.push(Instruction::LocalSet(SP));
        body.extend(child.body);
        body.push(Instruction::LocalGet(SP));
        body.push(Instruction::End);
        let locals = child.locals.into_iter().map(|ty| (1u32, ty)).collect();
        Some(OpHelper {
            name_id,
            locals,
            body,
        })
    }

    fn finish(mut self) -> Result<Vec<u8>, Error> {
        self.body.push(Instruction::GlobalGet(RUNTIME_ERROR_GLOBAL));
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
        // 3: i32 -> i32
        types.ty().function([ValType::I32], [ValType::I32]);
        // 4: () -> i32
        types.ty().function([], [ValType::I32]);
        // 5: i32, i32 -> i32
        types
            .ty()
            .function([ValType::I32, ValType::I32], [ValType::I32]);
        // 6: i32, i32, i32 -> i32
        types
            .ty()
            .function([ValType::I32, ValType::I32, ValType::I32], [ValType::I32]);
        // 7: five i32 -> ()
        types.ty().function(
            [
                ValType::I32,
                ValType::I32,
                ValType::I32,
                ValType::I32,
                ValType::I32,
            ],
            [],
        );
        // 8: i32 -> ()
        types.ty().function([ValType::I32], []);
        // 9: three i32 -> ()
        types
            .ty()
            .function([ValType::I32, ValType::I32, ValType::I32], []);
        // 10: () -> ()
        types.ty().function([], []);
        // 11: four i32 -> ()
        types
            .ty()
            .function([ValType::I32, ValType::I32, ValType::I32, ValType::I32], []);
        // 12: i32, i32 -> f32 (baked font width lookup)
        types
            .ty()
            .function([ValType::I32, ValType::I32], [ValType::F32]);
        if self.host_file_import.is_some() {
            // 13: optional host file op (scratch, op, a, b, out_ptr, out_cap) -> i32
            types.ty().function(
                [
                    ValType::I32,
                    ValType::I32,
                    ValType::I32,
                    ValType::I32,
                    ValType::I32,
                    ValType::I32,
                ],
                [ValType::I32],
            );
        }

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
        if self.host_image_import.is_some() {
            debug_assert_eq!(self.host_image_import, Some(7));
            imports.import(
                "env",
                HOST_IMAGE_DECODE_IMPORT,
                wasm_encoder::EntityType::Function(6),
            );
        }
        if self.host_file_import.is_some() {
            debug_assert_eq!(
                self.host_file_import,
                Some(7 + u32::from(self.host_image_import.is_some()))
            );
            imports.import(
                "env",
                HOST_FILE_OP_IMPORT,
                wasm_encoder::EntityType::Function(13),
            );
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

        let mut proc_helpers = Vec::new();
        let mut missing_procs = Vec::new();
        for proc_id in referenced_proc_ids(self.program) {
            if let Some(helper) = self.compile_proc_helper(proc_id) {
                proc_helpers.push(helper);
            } else {
                missing_procs.push(proc_id);
            }
        }
        if self.dynamic_dispatch && !missing_procs.is_empty() {
            return Err(Error::Unsupported(format!(
                "runtime procedure dispatch needs helper(s) for procedure id(s) {missing_procs:?}"
            )));
        }
        let proc_targets: Vec<u32> = proc_helpers.iter().map(|helper| helper.proc).collect();
        let first_proc_func = Helper::CallProc.index() + 1 + self.extra_imports;
        let mut op_helpers = Vec::new();
        let mut name_id = 0u32;
        while let Some(name) = self.program.name(name_id) {
            if let Some(op) = OpCode::from_name(name) {
                if let Some(helper) = self.compile_op_helper(name_id, name) {
                    op_helpers.push(helper);
                } else if op == OpCode::SetFont {
                    return Err(Error::Unsupported(
                        "operator \"setfont\" (dynamic font definitions cannot be baked)"
                            .to_string(),
                    ));
                }
            } else if self.mode == VmMode::PostScript
                && self.has_host_file_table
                && is_postscript_file_operator(name)
            {
                if let Some(helper) = self.compile_file_op_helper(name_id, name) {
                    op_helpers.push(helper);
                }
            }
            name_id += 1;
        }
        let first_op_func = first_proc_func + proc_helpers.len() as u32;
        let op_targets: Vec<(u32, u32)> = op_helpers
            .iter()
            .enumerate()
            .map(|(ordinal, helper)| (helper.name_id, first_op_func + ordinal as u32))
            .collect();
        let helpers = build_helpers(
            self.program,
            &proc_targets,
            &op_targets,
            self.page_protocol(),
            self.fonts,
            self.extra_imports,
        );
        let mut functions = FunctionSection::new();
        functions.function(0);
        for (helper, _) in &helpers {
            functions.function(helper.ty());
        }
        for _ in &proc_helpers {
            functions.function(0);
        }
        for _ in &op_helpers {
            functions.function(0);
        }

        let mut memories = MemorySection::new();
        if self.memory == MemoryMode::Owned {
            let required_bytes = FONT_DATA_OFFSET + self.fonts.data.len() as u32;
            let pages = if self.fonts.data.is_empty() {
                12
            } else {
                ((required_bytes + 65_535) / 65_536).max(12)
            };
            memories.memory(MemoryType {
                minimum: pages as u64,
                maximum: Some(pages as u64),
                memory64: false,
                shared: false,
                page_size_log2: None,
            });
        }

        let mut globals = GlobalSection::new();
        for _ in 0..FONT_CODE_GLOBAL_BASE {
            globals.global(
                GlobalType {
                    val_type: ValType::I32,
                    mutable: true,
                    shared: false,
                },
                &ConstExpr::i32_const(0),
            );
        }
        for font in &self.fonts.fonts {
            globals.global(
                GlobalType {
                    val_type: ValType::I32,
                    mutable: true,
                    shared: false,
                },
                &ConstExpr::i32_const(i32::from(font.code_bytes)),
            );
        }

        let mut exports = ExportSection::new();
        exports.export("memory", ExportKind::Memory, 0);
        exports.export("eval", ExportKind::Func, EVAL_FUNC + self.extra_imports);

        let locals = self.locals.iter().map(|ty| (1u32, *ty)).collect::<Vec<_>>();
        let mut function = Function::new(locals);
        for instruction in &self.body {
            function.instruction(instruction);
        }

        let mut code = CodeSection::new();
        code.function(&function);
        for (helper, hb) in helpers {
            let returns_value = helper.returns_i32();
            let (locals, body) = hb.finish(returns_value);
            let mut helper_fn = Function::new(locals);
            for instruction in &body {
                helper_fn.instruction(instruction);
            }
            code.function(&helper_fn);
        }
        for proc_helper in proc_helpers {
            let mut proc_fn = Function::new(proc_helper.locals);
            for instruction in &proc_helper.body {
                proc_fn.instruction(instruction);
            }
            code.function(&proc_fn);
        }
        for op_helper in op_helpers {
            let mut op_fn = Function::new(op_helper.locals);
            for instruction in &op_helper.body {
                op_fn.instruction(instruction);
            }
            code.function(&op_fn);
        }

        let pc_map = self.pc_map.clone();
        let has_font_data = !self.fonts.data.is_empty();
        let mut module = Module::new();
        module.section(&types);
        module.section(&imports);
        module.section(&functions);
        if self.memory == MemoryMode::Owned {
            module.section(&memories);
        }
        module.section(&globals);
        module.section(&exports);
        if has_font_data {
            module.section(&DataCountSection { count: 1 });
        }
        module.section(&code);
        if has_font_data {
            let mut sections = DataSection::new();
            sections.passive(self.fonts.data.iter().copied());
            module.section(&sections);
        }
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

        // Heap addresses are relative to the caller-supplied scratch pointer.
        // In Owned mode scratch is normally 0, keeping the historical layout;
        // imported-memory hosts can supply any aligned scratch buffer of
        // SCRATCH_BYTES without colliding with the main module's heap.
        self.local_get(SCRATCH);
        self.i32_const(HEAP_OFFSET as i32);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::GlobalSet(HEAP_GLOBAL));
        self.local_get(SCRATCH);
        self.i32_const(FONT_DATA_OFFSET as i32);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::GlobalSet(FONT_DATA_GLOBAL));
        let font_data_len = self.fonts.data.len();
        if font_data_len > 0 {
            self.local_get(SCRATCH);
            self.i32_const(FONT_DATA_OFFSET as i32);
            self.body.push(Instruction::I32Add);
            self.i32_const(0);
            self.i32_const(font_data_len as i32);
            self.body.push(Instruction::MemoryInit {
                mem: 0,
                data_index: 0,
            });
        }
        self.i32_const(0);
        self.body.push(Instruction::GlobalSet(EXEC_DEPTH_GLOBAL));
        self.i32_const(0);
        self.body.push(Instruction::GlobalSet(STOP_SAMPLE_GLOBAL));
        self.i32_const(0);
        self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
        self.i32_const(0);
        self.body.push(Instruction::GlobalSet(LOOP_DEPTH_GLOBAL));
        self.i32_const(0);
        self.body.push(Instruction::GlobalSet(EXIT_TARGET_GLOBAL));
        self.i32_const(0);
        self.body
            .push(Instruction::GlobalSet(SNAPSHOT_DEPTH_GLOBAL));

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
        self.i32_const(0);
        self.body.push(Instruction::GlobalSet(STOP_SAMPLE_GLOBAL));
        self.i32_const(0);
        self.body.push(Instruction::GlobalSet(EXIT_TARGET_GLOBAL));
        if self.page_state {
            // Type 4 resets the page counter and drains host commands per sample.
            self.emit_state_addr(STATE_PAGE_COUNT_OFFSET);
            self.i32_const(0);
            self.body.push(Instruction::I32Store(mem_arg()));
            self.emit_state_addr(STATE_COMMAND_COUNT_OFFSET);
            self.i32_const(0);
            self.body.push(Instruction::I32Store(mem_arg()));
            self.i32_const(1);
            self.body.push(Instruction::GlobalSet(IMAGE_COUNTER_GLOBAL));
        }
        if self.heap_state {
            // Type 4 evaluates every sample with a fresh heap and one empty
            // user dictionary; reset the bump allocator and dict stack.
            self.emit_call_helper(Helper::Reset);
        }

        // The caller compiles the token body after this prologue.
    }

    fn emit_loop_tail(&mut self) {
        debug_assert_eq!(self.nesting, 1, "per-sample block not closed");
        self.body.push(Instruction::End);
        self.nesting -= 1;

        self.local_get(SCRATCH);
        self.local_get(SP);
        self.local_get(OP);
        self.i32_const(self.outputs as i32);
        self.body.push(Instruction::Call(
            Helper::SelectOutputs.index() + self.extra_imports,
        ));
        self.local_get(OP);
        self.i32_const(self.outputs as i32 * 4);
        self.body.push(Instruction::I32Add);
        self.local_set(OP);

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
                    if proc > PAYLOAD_MASK {
                        return Err(Error::Unsupported(
                            "procedure id exceeds the tagged payload".to_string(),
                        ));
                    }
                    self.push_word((TAG_PROC_BASE | (proc & PAYLOAD_MASK)) as i32);
                    if !self.dynamic_stack {
                        state.push(Slot::Proc(proc));
                    }
                }
                InstKind::Op(op) => self.compile_op(op.name(), state)?,
                InstKind::LiteralName(id) => {
                    if id > PAYLOAD_MASK {
                        return Err(Error::Unsupported(
                            "literal name id exceeds the tagged payload".to_string(),
                        ));
                    }
                    self.push_word((TAG_NAME_BASE | (id & PAYLOAD_MASK)) as i32);
                    if !self.dynamic_stack {
                        state.push(Slot::Name(id));
                    }
                }
                InstKind::String(id) => {
                    let bytes = program
                        .string(id)
                        .ok_or_else(|| {
                            Error::Unsupported(format!("string literal {id} out of range"))
                        })?
                        .to_vec();
                    if bytes.len() > 4096 {
                        return Err(Error::Unsupported(
                            "string literal too large for the Type 4 JIT".to_string(),
                        ));
                    }
                    self.emit_string_literal(&bytes);
                    if !self.dynamic_stack {
                        state.push(Slot::String(id));
                    }
                }
                InstKind::Name(id) => {
                    if id > PAYLOAD_MASK {
                        return Err(Error::Unsupported(
                            "executable name id exceeds the tagged payload".to_string(),
                        ));
                    }
                    if self.program.name(id) == Some("image") {
                        self.compile_baked_image(proc, pc as u32, state)?;
                    } else if let Some(name) = self.program.name(id) {
                        if self.mode == VmMode::PostScript
                            && self.has_host_file_table
                            && is_postscript_file_operator(name)
                        {
                            self.compile_file_operator(name, state)?;
                            self.dynamic_stack = true;
                            state.clear();
                        } else {
                            self.emit_dynamic_name_id(id);
                            state.clear();
                        }
                    } else {
                        self.emit_dynamic_name_id(id);
                        state.clear();
                    }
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
            "cvr" => {
                if !self.dynamic_stack {
                    if let Some(slot) = state.last_mut() {
                        match slot {
                            Slot::Bool(Some(value)) => {
                                *slot = Slot::Number(Some(if *value { 1.0 } else { 0.0 }));
                            }
                            Slot::Bool(None) => *slot = Slot::Number(None),
                            _ => {}
                        }
                    }
                }
                self.local_get(SP);
                self.i32_const(4);
                self.body.push(Instruction::I32GeU);
                self.body.push(Instruction::If(BlockType::Empty));
                self.load_number_at_sp(4);
                self.store_at_sp(4);
                self.body.push(Instruction::End);
            }
            "cvi" => {
                let value = self.pop_number_slot(state, operator)?;
                self.load_number_at_sp(4);
                self.body.push(Instruction::I32TruncSatF32S);
                self.body.push(Instruction::F32ConvertI32S);
                self.store_at_sp(4);
                state.push(Slot::Number(value.map(|value| (value as i32) as f32)));
            }
            "add" | "sub" | "mul" | "div" => {
                let b = self.pop_number_slot(state, operator)?;
                let a = self.pop_number_slot(state, operator)?;
                if operator == "div" {
                    self.emit_postscript_divisor_check();
                }
                self.binary_f32(match operator {
                    "add" => Binary::Add,
                    "sub" => Binary::Sub,
                    "mul" => Binary::Mul,
                    _ => Binary::Div,
                });
                let known = match (a, b) {
                    (Some(a), Some(b)) => Some(match operator {
                        "add" => a + b,
                        "sub" => a - b,
                        "mul" => a * b,
                        _ => a / b,
                    }),
                    _ => None,
                };
                state.push(Slot::Number(known));
            }
            "idiv" => {
                let b = self.pop_number_slot(state, operator)?;
                let a = self.pop_number_slot(state, operator)?;
                self.emit_postscript_divisor_check();
                self.emit_postscript_integer_operand_check();
                self.binary_f32(Binary::Div);
                self.unary_f32(Unary::Trunc);
                state.push(Slot::Number(match (a, b) {
                    (Some(a), Some(b)) => Some((a / b).trunc()),
                    _ => None,
                }));
            }
            "mod" => {
                let b = self.pop_number_slot(state, operator)?;
                let a = self.pop_number_slot(state, operator)?;
                self.emit_postscript_divisor_check();
                self.emit_postscript_integer_operand_check();
                // Match the VM/legacy Type 4 `rem_euclid`: first the truncated
                // remainder a - b * trunc(a / b), then add |b| when negative.
                let dividend = self.alloc_local(ValType::F32);
                self.load_number_at_sp(8);
                self.local_set(dividend);
                self.load_number_at_sp(8);
                self.load_number_at_sp(4);
                self.body.push(Instruction::F32Div);
                self.body.push(Instruction::F32Trunc);
                self.local_set(TMP_F32);
                self.load_number_at_sp(4);
                self.local_get(TMP_F32);
                self.body.push(Instruction::F32Mul);
                self.local_set(TMP2_F32);
                self.load_number_at_sp(8);
                self.local_get(TMP2_F32);
                self.body.push(Instruction::F32Sub);
                self.store_at_sp(8);
                if self.mode == VmMode::Type4 {
                    self.load_number_at_sp(8);
                    self.f32_const(0.0);
                    self.body.push(Instruction::F32Lt);
                    self.body.push(Instruction::If(BlockType::Empty));
                    self.load_number_at_sp(8);
                    self.load_number_at_sp(4);
                    self.body.push(Instruction::F32Abs);
                    self.body.push(Instruction::F32Add);
                    self.store_at_sp(8);
                    self.body.push(Instruction::End);
                    self.load_number_at_sp(8);
                    self.f32_const(0.0);
                    self.body.push(Instruction::F32Eq);
                    self.body.push(Instruction::If(BlockType::Empty));
                    self.load_number_at_sp(8);
                    self.local_get(dividend);
                    self.body.push(Instruction::F32Copysign);
                    self.store_at_sp(8);
                    self.body.push(Instruction::End);
                }
                self.pop_runtime();
                state.push(Slot::Number(match (a, b) {
                    (Some(a), Some(b)) => Some(if self.mode == VmMode::Type4 {
                        a.rem_euclid(b)
                    } else {
                        a - (a / b).trunc() * b
                    }),
                    _ => None,
                }));
            }
            "exp" => {
                let b = self.pop_number_slot(state, operator)?;
                let a = self.pop_number_slot(state, operator)?;
                let result = self.alloc_local(ValType::F32);
                self.load_number_at_sp(8);
                self.load_number_at_sp(4);
                self.body.push(Instruction::Call(MATH_POW));
                self.local_set(result);
                if self.page_protocol() {
                    self.local_get(result);
                    self.body.push(Instruction::F32Abs);
                    self.f32_const(f32::INFINITY);
                    self.body.push(Instruction::F32Lt);
                    self.body.push(Instruction::I32Eqz);
                    self.emit_abort_if(EVAL_ERROR_RANGE);
                }
                self.local_get(result);
                self.store_at_sp(8);
                self.pop_runtime();
                state.push(Slot::Number(match (a, b) {
                    (Some(a), Some(b)) => Some(a.powf(b)),
                    _ => None,
                }));
            }
            "neg" => {
                let value = self.pop_number_slot(state, operator)?;
                self.unary_f32(Unary::Neg);
                state.push(Slot::Number(value.map(|value| -value)));
            }
            "abs" => {
                let value = self.pop_number_slot(state, operator)?;
                self.unary_f32(Unary::Abs);
                state.push(Slot::Number(value.map(f32::abs)));
            }
            "sqrt" => {
                let value = self.pop_number_slot(state, operator)?;
                if self.page_protocol() {
                    self.load_number_at_sp(4);
                    self.f32_const(0.0);
                    self.body.push(Instruction::F32Lt);
                    self.emit_abort_if(EVAL_ERROR_RANGE);
                }
                self.unary_f32(Unary::Sqrt);
                state.push(Slot::Number(value.map(|value| value.max(0.0).sqrt())));
            }
            "sin" | "cos" | "ln" | "log" => {
                let value = self.pop_number_slot(state, operator)?;
                if self.page_protocol() && matches!(operator, "ln" | "log") {
                    self.load_number_at_sp(4);
                    self.f32_const(0.0);
                    self.body.push(Instruction::F32Le);
                    self.emit_abort_if(EVAL_ERROR_RANGE);
                }
                self.unary_math(operator);
                state.push(Slot::Number(value.map(|value| match operator {
                    "sin" => value.to_radians().sin(),
                    "cos" => value.to_radians().cos(),
                    "ln" => value.max(f32::MIN_POSITIVE).ln(),
                    _ => value.max(f32::MIN_POSITIVE).log10(),
                })));
            }
            "floor" => {
                let value = self.pop_number_slot(state, operator)?;
                self.unary_f32(Unary::Floor);
                state.push(Slot::Number(value.map(f32::floor)));
            }
            "ceiling" => {
                let value = self.pop_number_slot(state, operator)?;
                self.unary_f32(Unary::Ceil);
                state.push(Slot::Number(value.map(f32::ceil)));
            }
            "truncate" => {
                let value = self.pop_number_slot(state, operator)?;
                self.unary_f32(Unary::Trunc);
                state.push(Slot::Number(value.map(f32::trunc)));
            }
            "round" => {
                let value = self.pop_number_slot(state, operator)?;
                self.unary_round();
                state.push(Slot::Number(value.map(|value| {
                    if value.abs() >= 8_388_608.0 {
                        value
                    } else {
                        (value + 0.5).floor()
                    }
                })));
            }
            "atan" => {
                let x = self.pop_number_slot(state, operator)?;
                let y = self.pop_number_slot(state, operator)?;
                if self.page_protocol() {
                    self.load_number_at_sp(8);
                    self.f32_const(0.0);
                    self.body.push(Instruction::F32Eq);
                    self.load_number_at_sp(4);
                    self.f32_const(0.0);
                    self.body.push(Instruction::F32Eq);
                    self.body.push(Instruction::I32And);
                    self.emit_abort_if(EVAL_ERROR_RANGE);
                }
                self.atan();
                state.push(Slot::Number(match (y, x) {
                    (Some(y), Some(x)) => {
                        let mut degrees = y.atan2(x).to_degrees();
                        if degrees < 0.0 {
                            degrees += 360.0;
                        }
                        Some(degrees)
                    }
                    _ => None,
                }));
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
                self.push_bool_word(true);
                state.push(Slot::Bool(Some(true)));
            }
            "false" => {
                self.push_bool_word(false);
                state.push(Slot::Bool(Some(false)));
            }
            "eq" | "ne" | "gt" | "ge" | "lt" | "le" => {
                let b = self.pop_number_slot(state, operator)?;
                let a = self.pop_number_slot(state, operator)?;
                self.compare(operator);
                state.push(Slot::Bool(match (a, b) {
                    (Some(a), Some(b)) => Some(match operator {
                        "eq" => a == b,
                        "ne" => a != b,
                        "gt" => a > b,
                        "ge" => a >= b,
                        "lt" => a < b,
                        _ => a <= b,
                    }),
                    _ => None,
                }));
            }
            "and" | "or" | "bitshift" => {
                let b = self.pop_number_slot(state, operator)?;
                let a = self.pop_number_slot(state, operator)?;
                self.bitwise(operator);
                let known = match (a, b) {
                    (Some(a), Some(b)) => {
                        let a = a as i32;
                        let b = b as i32;
                        let result = match operator {
                            "and" => a & b,
                            "or" => a | b,
                            _ => {
                                if b >= 0 {
                                    a.wrapping_shl(b as u32)
                                } else {
                                    a.wrapping_shr(b.unsigned_abs())
                                }
                            }
                        };
                        Some(result)
                    }
                    _ => None,
                };
                if self.mode == VmMode::Type4 {
                    state.push(Slot::Bool(known.map(|result| result != 0)));
                } else {
                    state.push(Slot::Number(known.map(|result| result as f32)));
                }
            }
            "not" => {
                let value = self.pop_number_slot(state, operator)?;
                self.unary_f32(Unary::Trunc);
                self.i32_not();
                let known = value.map(|value| value as i32);
                if self.mode == VmMode::Type4 {
                    state.push(Slot::Bool(known.map(|value| value == 0)));
                } else {
                    state.push(Slot::Number(known.map(|value| (!value) as f32)));
                }
            }
            "if" => {
                if self.dynamic_stack {
                    self.emit_dynamic_if();
                    state.clear();
                } else {
                    let proc = state.pop().ok_or_else(|| self.underflow(operator))?;
                    let condition = state.pop().ok_or_else(|| self.underflow(operator))?;
                    if let Slot::Proc(then_proc) = proc {
                        if !condition.is_number_like() {
                            return Err(Error::Unsupported(
                                "if condition is not numeric".to_string(),
                            ));
                        }
                        let known_condition = match condition {
                            Slot::Number(Some(value)) => Some(value != 0.0),
                            Slot::Bool(Some(value)) => Some(value),
                            _ => None,
                        };
                        if let Some(truthy) = known_condition {
                            self.pop_runtime();
                            self.pop_runtime();
                            if truthy {
                                self.compile_proc(then_proc, state)?;
                            }
                        } else {
                            self.pop_runtime();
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
                            let combined =
                                saved_dynamic || then_dynamic || !same_shape(&base, &then_state);
                            self.dynamic_stack = combined;
                            if combined {
                                state.clear();
                            } else {
                                *state = merge_states(&then_state, &base)?;
                            }
                        }
                    } else {
                        state.clear();
                        self.dynamic_stack = true;
                        self.emit_dynamic_if();
                    }
                }
            }
            "ifelse" => {
                if self.dynamic_stack {
                    self.emit_dynamic_ifelse();
                    state.clear();
                } else {
                    let alternate = state.pop().ok_or_else(|| self.underflow(operator))?;
                    let consequent = state.pop().ok_or_else(|| self.underflow(operator))?;
                    let condition = state.pop().ok_or_else(|| self.underflow(operator))?;
                    match (alternate, consequent) {
                        (Slot::Proc(alternate_proc), Slot::Proc(consequent_proc)) => {
                            if !condition.is_number_like() {
                                return Err(Error::Unsupported(
                                    "ifelse condition is not numeric".to_string(),
                                ));
                            }
                            let known_condition = match condition {
                                Slot::Number(Some(value)) => Some(value != 0.0),
                                Slot::Bool(Some(value)) => Some(value),
                                _ => None,
                            };
                            if let Some(truthy) = known_condition {
                                self.pop_runtime();
                                self.pop_runtime();
                                self.pop_runtime();
                                self.compile_proc(
                                    if truthy {
                                        consequent_proc
                                    } else {
                                        alternate_proc
                                    },
                                    state,
                                )?;
                            } else {
                                self.pop_runtime();
                                self.pop_runtime();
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
                        }
                        _ => {
                            state.clear();
                            self.dynamic_stack = true;
                            self.emit_dynamic_ifelse();
                        }
                    }
                }
            }
            "exec" => {
                if self.dynamic_stack {
                    self.emit_runtime_exec();
                    state.clear();
                } else {
                    let proc = state.pop().ok_or_else(|| self.underflow(operator))?;
                    match proc {
                        Slot::Proc(body) => {
                            self.pop_runtime();
                            self.compile_proc(body, state)?;
                        }
                        Slot::Number(None) => {
                            state.clear();
                            self.dynamic_stack = true;
                            self.emit_runtime_exec();
                        }
                        Slot::Name(id) => {
                            self.pop_runtime();
                            state.clear();
                            self.emit_exec_name_id(id);
                        }
                        _ => {
                            return Err(Error::Unsupported(
                                "exec without a literal procedure".to_string(),
                            ));
                        }
                    }
                }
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
                    self.emit_runtime_bind();
                } else {
                    match state.last() {
                        Some(Slot::Proc(_)) => {}
                        Some(Slot::Number(None)) => {
                            self.emit_runtime_bind();
                            state.clear();
                            self.dynamic_stack = true;
                        }
                        Some(Slot::Number(Some(_)))
                        | Some(Slot::Bool(_))
                        | Some(Slot::Mark)
                        | Some(Slot::Name(_))
                        | Some(Slot::String(_))
                        | Some(Slot::Array)
                        | Some(Slot::Dict(_))
                        | Some(Slot::Save) => {
                            state.pop();
                            self.pop_runtime();
                        }
                        None => {}
                    }
                }
            }
            "repeat" => {
                if self.dynamic_stack {
                    self.emit_dynamic_repeat();
                    state.clear();
                    return Ok(());
                }
                let proc = state.pop().ok_or_else(|| self.underflow(operator))?;
                let count = state.pop().ok_or_else(|| self.underflow(operator))?;
                if !count.is_number_like() {
                    return Err(Error::Unsupported(
                        "repeat expects a numeric count".to_string(),
                    ));
                }
                let Slot::Proc(body) = proc else {
                    state.clear();
                    self.dynamic_stack = true;
                    self.emit_dynamic_repeat();
                    return Ok(());
                };
                let count_value = count.number_value();
                let base = state.clone();
                if self.page_protocol()
                    && count_value.is_some_and(|value| {
                        !value.is_finite() || value.fract() != 0.0 || value < 0.0
                    })
                {
                    // VM PostScript validates repeat counts; Type 4 clamps.
                    self.pop_runtime();
                    self.pop_runtime();
                    self.i32_const(EVAL_ERROR_RANGE);
                    self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
                    self.emit_abort_to_sample();
                    state.clear();
                    return Ok(());
                }
                if count_value.is_some_and(|value| (value.max(0.0) as usize).min(10_000) == 0) {
                    self.pop_runtime();
                    self.pop_runtime();
                    *state = base;
                    return Ok(());
                }
                let body_len = self.body.len();
                let locals_len = self.locals.len();
                let pc_map_len = self.pc_map.len();
                let command_sites_before = self.command_sites;
                let mut dry_state = base.clone();
                self.compile_proc(body, &mut dry_state)?;
                let same = same_shape(&base, &dry_state);
                self.body.truncate(body_len);
                self.locals.truncate(locals_len);
                self.pc_map.truncate(pc_map_len);
                self.command_sites = command_sites_before;
                // Runtime stack is [count, procedure]; drop the procedure.
                self.pop_runtime();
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
                        let loop_depth = self.emit_loop_depth_enter();
                        self.body.push(Instruction::Block(BlockType::Empty));
                        self.nesting += 1;
                        let target = self.nesting;
                        self.loop_targets.push(target);
                        self.loop_depths.push(loop_depth);
                        for _ in 0..count {
                            self.compile_proc(body, &mut unrolled)?;
                        }
                        self.loop_targets.pop();
                        self.loop_depths.pop();
                        self.body.push(Instruction::End);
                        self.nesting -= 1;
                        self.emit_loop_depth_decrement();
                        *state = unrolled;
                        return Ok(());
                    }
                    let counter = self.alloc_local(ValType::I32);
                    let raw = self.alloc_local(ValType::F32);
                    self.pop_runtime();
                    self.load_number_at_sp(0);
                    self.local_set(raw);
                    self.emit_repeat_count_validation(raw);
                    self.local_get(raw);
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
                    let loop_depth = self.emit_loop_depth_enter();
                    self.body.push(Instruction::Block(BlockType::Empty));
                    self.nesting += 1;
                    let target = self.nesting;
                    self.body.push(Instruction::Loop(BlockType::Empty));
                    self.nesting += 1;
                    self.loop_targets.push(target);
                    self.loop_depths.push(loop_depth);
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
                    self.nesting -= 2;
                    self.loop_targets.pop();
                    self.loop_depths.pop();
                    self.emit_loop_depth_decrement();
                    self.dynamic_stack = true;
                    state.clear();
                    return Ok(());
                }
                let counter = self.alloc_local(ValType::I32);
                let raw = self.alloc_local(ValType::F32);
                // Pop the count, then load it from the slot SP now points at.
                self.pop_runtime();
                self.load_number_at_sp(0);
                self.local_set(raw);
                self.emit_repeat_count_validation(raw);
                self.local_get(raw);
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
                let loop_depth = self.emit_loop_depth_enter();
                self.body.push(Instruction::Block(BlockType::Empty));
                self.nesting += 1;
                let target = self.nesting;
                self.body.push(Instruction::Loop(BlockType::Empty));
                self.nesting += 1;
                self.loop_targets.push(target);
                self.loop_depths.push(loop_depth);
                self.local_get(counter);
                self.i32_const(0);
                self.body.push(Instruction::I32LeS);
                self.body.push(Instruction::BrIf(1));
                let mut loop_state = base.clone();
                self.compile_proc(body, &mut loop_state)?;
                let body_commands = self.command_sites.saturating_sub(command_sites_before);
                if body_commands > 0 {
                    if let Some(value) = count_value {
                        let iterations = (value.max(0.0) as usize).min(10_000);
                        // The body was emitted once; account for its worst-case
                        // remaining iterations in the static queue budget.
                        let extra =
                            body_commands.saturating_mul(iterations.saturating_sub(1) as u32);
                        self.command_sites = self.command_sites.saturating_add(extra);
                    }
                }
                self.local_get(counter);
                self.i32_const(1);
                self.body.push(Instruction::I32Sub);
                self.local_set(counter);
                self.body.push(Instruction::Br(0));
                self.body.push(Instruction::End);
                self.body.push(Instruction::End);
                self.nesting -= 2;
                self.loop_targets.pop();
                self.loop_depths.pop();
                self.emit_loop_depth_decrement();
                *state = base;
            }
            "loop" => {
                if self.dynamic_stack {
                    self.emit_runtime_loop();
                    state.clear();
                    return Ok(());
                }
                let proc = state.pop().ok_or_else(|| self.underflow(operator))?;
                let Slot::Proc(body) = proc else {
                    state.clear();
                    self.emit_runtime_loop();
                    return Ok(());
                };
                let base = state.clone();
                self.pop_runtime();
                let loop_depth = self.emit_loop_depth_enter();
                self.body.push(Instruction::Block(BlockType::Empty));
                self.nesting += 1;
                let target = self.nesting;
                self.body.push(Instruction::Loop(BlockType::Empty));
                self.nesting += 1;
                self.loop_targets.push(target);
                self.loop_depths.push(loop_depth);
                let mut loop_state = base.clone();
                self.compile_proc(body, &mut loop_state)?;
                self.body.push(Instruction::Br(0));
                self.body.push(Instruction::End);
                self.body.push(Instruction::End);
                self.nesting -= 2;
                self.loop_targets.pop();
                self.loop_depths.pop();
                self.emit_loop_depth_decrement();
                self.dynamic_stack = true;
                state.clear();
            }
            "exit" => {
                if let Some(&target) = self.loop_targets.last() {
                    let depth = self.nesting.saturating_sub(target) as u32;
                    self.body.push(Instruction::Br(depth));
                } else if self.is_proc_helper {
                    self.body.push(Instruction::GlobalGet(LOOP_DEPTH_GLOBAL));
                    self.i32_const(0);
                    self.body.push(Instruction::I32Ne);
                    self.body.push(Instruction::If(BlockType::Empty));
                    self.body.push(Instruction::GlobalGet(LOOP_DEPTH_GLOBAL));
                    self.body.push(Instruction::GlobalSet(EXIT_TARGET_GLOBAL));
                    self.local_get(SP);
                    self.body.push(Instruction::Return);
                    self.body.push(Instruction::Else);
                    if self.page_protocol() {
                        self.i32_const(EVAL_ERROR_TYPE);
                        self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
                        self.local_get(SP);
                        self.body.push(Instruction::Return);
                    }
                    self.body.push(Instruction::End);
                } else if self.page_protocol() {
                    // PostScript exit outside a loop is an error; Type 4 is a
                    // no-op.
                    self.i32_const(EVAL_ERROR_TYPE);
                    self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
                    self.emit_abort_to_sample();
                }
            }
            "stopped" => {
                if self.dynamic_stack {
                    self.emit_runtime_stopped();
                    state.clear();
                    return Ok(());
                }
                let proc = state.pop().ok_or_else(|| self.underflow(operator))?;
                let Slot::Proc(body) = proc else {
                    state.clear();
                    self.emit_runtime_stopped();
                    return Ok(());
                };
                let saved_dynamic = self.dynamic_stack;
                self.pop_runtime();
                let mut body_state = state.clone();
                self.compile_proc(body, &mut body_state)?;
                let body_dynamic = self.dynamic_stack;
                let combined = saved_dynamic || body_dynamic || !same_shape(state, &body_state);
                self.dynamic_stack = saved_dynamic;
                self.push_bool_word(false);
                self.dynamic_stack = combined;
                if combined {
                    state.clear();
                } else {
                    state.push(Slot::Bool(Some(false)));
                }
            }
            "for" => {
                if self.dynamic_stack {
                    self.emit_runtime_for();
                    state.clear();
                    return Ok(());
                }
                let proc = state.pop().ok_or_else(|| self.underflow(operator))?;
                let limit_slot = state.pop().ok_or_else(|| self.underflow(operator))?;
                let step_slot = state.pop().ok_or_else(|| self.underflow(operator))?;
                let current_slot = state.pop().ok_or_else(|| self.underflow(operator))?;
                if !limit_slot.is_number_like()
                    || !step_slot.is_number_like()
                    || !current_slot.is_number_like()
                {
                    return Err(Error::Unsupported(
                        "for expects numeric current/step/limit".to_string(),
                    ));
                }
                let Slot::Proc(body) = proc else {
                    state.clear();
                    self.emit_runtime_for();
                    return Ok(());
                };
                let base = state.clone();
                let static_iterations = match (
                    current_slot.number_value(),
                    step_slot.number_value(),
                    limit_slot.number_value(),
                ) {
                    (Some(current), Some(step), Some(limit)) => {
                        for_loop_iteration_count(current, step, limit)
                    }
                    _ => None,
                };
                if step_slot.number_value() == Some(0.0) || static_iterations == Some(0) {
                    self.pop_runtime();
                    self.pop_runtime();
                    self.pop_runtime();
                    self.pop_runtime();
                    *state = base;
                    return Ok(());
                }
                self.pop_runtime();
                let current = self.alloc_local(ValType::F32);
                let step = self.alloc_local(ValType::F32);
                let limit = self.alloc_local(ValType::F32);
                self.load_number_at_sp(4);
                self.local_set(limit);
                self.load_number_at_sp(8);
                self.local_set(step);
                self.load_number_at_sp(12);
                self.local_set(current);
                self.pop_runtime();
                self.pop_runtime();
                self.pop_runtime();
                let loop_depth = self.emit_loop_depth_enter();
                self.body.push(Instruction::Block(BlockType::Empty));
                self.nesting += 1;
                let target = self.nesting;
                self.body.push(Instruction::Loop(BlockType::Empty));
                self.nesting += 1;
                self.loop_targets.push(target);
                self.loop_depths.push(loop_depth);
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
                let command_sites_before = self.command_sites;
                let mut loop_state = base.clone();
                loop_state.push(Slot::Number(None));
                self.compile_proc(body, &mut loop_state)?;
                let body_commands = self.command_sites.saturating_sub(command_sites_before);
                if body_commands > 0 {
                    match static_iterations {
                        Some(iterations) => {
                            let extra =
                                body_commands.saturating_mul(iterations.saturating_sub(1) as u32);
                            self.command_sites = self.command_sites.saturating_add(extra);
                        }
                        None if current_slot.number_value().is_some()
                            && step_slot.number_value().is_some()
                            && limit_slot.number_value().is_some() =>
                        {
                            return Err(Error::Unsupported(
                                "host commands inside for cannot be bounded for the JIT command queue"
                                    .to_string(),
                            ));
                        }
                        None => {}
                    }
                }
                self.body.push(Instruction::Br(0));
                self.body.push(Instruction::End);
                self.body.push(Instruction::End);
                self.nesting -= 2;
                self.loop_targets.pop();
                self.loop_depths.pop();
                self.emit_loop_depth_decrement();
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
                    self.emit_runtime_forall();
                    state.clear();
                    return Ok(());
                }
                let proc = state.pop().ok_or_else(|| self.underflow(operator))?;
                let collection = state.pop().ok_or_else(|| self.underflow(operator))?;
                let _ = (proc, collection);
                state.clear();
                self.emit_runtime_forall();
                return Ok(());
            }
            "setlinewidth" | "setmiterlimit" | "setlinecap" | "setlinejoin" | "setflat"
            | "setoverprint" => {
                self.pop_number(state, operator)?;
                self.load_number_at_sp(4);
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
                if self.page_protocol() {
                    let opcode = match operator {
                        "setlinewidth" => HostCommandOpcode::SetLineWidth,
                        "setmiterlimit" => HostCommandOpcode::SetMiterLimit,
                        "setlinecap" => HostCommandOpcode::SetLineCap,
                        "setlinejoin" => HostCommandOpcode::SetLineJoin,
                        "setflat" => HostCommandOpcode::SetFlat,
                        _ => HostCommandOpcode::SetOverprint,
                    };
                    self.emit_command(opcode, &[CommandArg::Local(TMP_F32)]);
                }
            }
            "setstrokeadjust" => {
                self.pop_number(state, operator)?;
                self.load_number_at_sp(4);
                self.local_set_f32(TMP_F32);
                self.pop_runtime();
                self.emit_bool_from_number();
                let offset = STATE_HOST_OFFSET + HostRegister::StrokeAdjust.index() as u32 * 4;
                self.emit_state_addr(offset);
                self.local_get(TMP_F32);
                self.body.push(Instruction::F32Store(mem_arg()));
                if self.page_protocol() {
                    self.emit_command(
                        HostCommandOpcode::SetStrokeAdjust,
                        &[CommandArg::Local(TMP_F32)],
                    );
                }
            }
            "setgray" => {
                self.pop_number(state, operator)?;
                self.load_number_at_sp(4);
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
                self.emit_store_host_const(HostRegister::FillColorSpace, COLOR_SPACE_GRAY);
                self.emit_store_host_const(HostRegister::StrokeColorSpace, COLOR_SPACE_GRAY);
                self.emit_paint_color_commands(true, COLOR_SPACE_GRAY, &[TMP_F32]);
                self.emit_paint_color_commands(false, COLOR_SPACE_GRAY, &[TMP_F32]);
            }
            "setrgbcolor" => {
                self.pop_number(state, operator)?;
                self.pop_number(state, operator)?;
                self.pop_number(state, operator)?;
                self.load_number_at_sp(4);
                self.clamp_unit_f32();
                let blue = self.alloc_local(ValType::F32);
                self.local_set(blue);
                self.pop_runtime();
                self.load_number_at_sp(4);
                self.clamp_unit_f32();
                let green = self.alloc_local(ValType::F32);
                self.local_set(green);
                self.pop_runtime();
                self.load_number_at_sp(4);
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
                self.emit_store_host_const(HostRegister::FillColorSpace, COLOR_SPACE_RGB);
                self.emit_store_host_const(HostRegister::StrokeColorSpace, COLOR_SPACE_RGB);
                self.emit_paint_color_commands(true, COLOR_SPACE_RGB, &[red, green, blue]);
                self.emit_paint_color_commands(false, COLOR_SPACE_RGB, &[red, green, blue]);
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
                self.load_number_at_sp(4);
                self.local_set(y);
                self.load_number_at_sp(8);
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
                self.load_number_at_sp(4);
                self.local_set(y);
                self.load_number_at_sp(8);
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
                    self.load_number_at_sp(((6 - index) * 4) as u32);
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
                    self.load_number_at_sp(((4 - index) * 4) as u32);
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
                self.load_number_at_sp(4);
                self.local_set_f32(TMP_F32);
                self.pop_runtime();
                let register = if operator == "setfontid" {
                    HostRegister::TextFont
                } else {
                    HostRegister::TextSize
                };
                self.emit_store_host_local(register, TMP_F32);
                self.emit_mark_text_present(host_text_bit(register));
            }
            "setcmykcolor" => {
                for _ in 0..4 {
                    self.pop_number(state, operator)?;
                }
                let mut locals = Vec::new();
                for index in 0..4 {
                    self.load_number_at_sp(((4 - index) * 4) as u32);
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
                self.emit_store_host_const(HostRegister::FillColorSpace, COLOR_SPACE_CMYK);
                self.emit_store_host_const(HostRegister::StrokeColorSpace, COLOR_SPACE_CMYK);
                self.emit_paint_color_commands(true, COLOR_SPACE_CMYK, &locals);
                self.emit_paint_color_commands(false, COLOR_SPACE_CMYK, &locals);
            }
            "setdash" => {
                self.pop_number(state, operator)?;
                let dashes = self.pop_any_op(state, operator)?;
                if self.page_protocol() {
                    if let Some(slot) = dashes {
                        if !matches!(slot, Slot::Array) {
                            return Err(Error::Unsupported(
                                "setdash expects an array in PostScript mode".to_string(),
                            ));
                        }
                    }
                }
                // Stack is [dashes, phase]; phase is the f32 top word.
                self.local_get(SCRATCH);
                self.load_bits_at_sp(8);
                self.load_bits_at_sp(4);
                self.i32_const(i32::from(self.page_protocol()));
                self.emit_call_helper(Helper::SetDash);
                self.pop_runtime();
                self.pop_runtime();
                if self.page_protocol() {
                    self.command_sites = self.command_sites.saturating_add(1);
                }
                if self.dynamic_stack {
                    state.clear();
                }
            }
            "setcharspacing" | "setwordspacing" | "sethorizontalscale" => {
                self.pop_number(state, operator)?;
                self.load_number_at_sp(4);
                self.local_set_f32(TMP_F32);
                self.pop_runtime();
                let register = match operator {
                    "setcharspacing" => HostRegister::TextCharSpacing,
                    "setwordspacing" => HostRegister::TextWordSpacing,
                    _ => HostRegister::TextHorizontalScale,
                };
                self.emit_store_host_local(register, TMP_F32);
                self.emit_mark_text_present(host_text_bit(register));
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
                    self.load_number_at_sp(((6 - index) * 4) as u32);
                    self.local_set(local);
                    locals.push(local);
                }
                for _ in 0..6 {
                    self.pop_runtime();
                }
                for (register, local) in registers.into_iter().zip(locals) {
                    self.emit_store_host_local(register, local);
                }
                self.emit_mark_text_present(text_matrix_presence_mask());
            }
            "show" => {
                if !self.dynamic_stack {
                    let _ = state.pop();
                }
                self.local_get(SCRATCH);
                self.local_get(SP);
                self.i32_const(i32::from(self.page_protocol()));
                self.emit_call_helper(Helper::Show);
                self.local_set(SP);
                self.emit_check_stop_and_error();
            }
            "endtext" => {
                self.emit_command_from_locals(HostCommandOpcode::EndText, &[]);
            }
            "setfont" => {
                self.compile_setfont(state)?;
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
            "currentfillalpha"
            | "currentstrokealpha"
            | "currentblendmode"
            | "currenttextrendermode" => {
                let offset = match operator {
                    "currentfillalpha" => {
                        STATE_CONTEXT_OFFSET + ContextRegister::FillAlpha.index() as u32 * 4
                    }
                    "currentstrokealpha" => {
                        STATE_CONTEXT_OFFSET + ContextRegister::StrokeAlpha.index() as u32 * 4
                    }
                    "currentblendmode" => {
                        STATE_HOST_OFFSET + HostRegister::BlendMode.index() as u32 * 4
                    }
                    _ => STATE_HOST_OFFSET + HostRegister::TextRenderMode.index() as u32 * 4,
                };
                self.emit_push_state_value(offset);
                if !self.dynamic_stack {
                    state.push(Slot::Number(None));
                }
            }
            "setfillalpha" | "setstrokealpha" => {
                self.pop_number(state, operator)?;
                self.load_number_at_sp(4);
                self.clamp_unit_f32();
                self.local_set_f32(TMP_F32);
                self.pop_runtime();
                let register = if operator == "setfillalpha" {
                    ContextRegister::FillAlpha
                } else {
                    ContextRegister::StrokeAlpha
                };
                self.emit_store_context_local(register, TMP_F32);
            }
            "settextrendermode" => {
                self.pop_number(state, operator)?;
                self.load_number_at_sp(4);
                self.f32_const(0.0);
                self.body.push(Instruction::F32Max);
                self.body.push(Instruction::F32Trunc);
                self.local_set_f32(TMP_F32);
                self.pop_runtime();
                self.emit_store_host_local(HostRegister::TextRenderMode, TMP_F32);
            }
            "setfillprofile" | "setstrokeprofile" => {
                self.pop_number(state, operator)?;
                self.load_number_at_sp(4);
                self.f32_const(0.0);
                self.body.push(Instruction::F32Max);
                self.body.push(Instruction::F32Trunc);
                self.local_set_f32(TMP_F32);
                self.pop_runtime();
                let register = if operator == "setfillprofile" {
                    HostRegister::FillProfile
                } else {
                    HostRegister::StrokeProfile
                };
                self.emit_store_host_local(register, TMP_F32);
            }
            "setrenderintent" | "setblackpoint" => {
                self.pop_number(state, operator)?;
                self.load_number_at_sp(4);
                self.f32_const(0.0);
                self.body.push(Instruction::F32Max);
                self.f32_const(if operator == "setrenderintent" {
                    3.0
                } else {
                    2.0
                });
                self.body.push(Instruction::F32Min);
                self.body.push(Instruction::F32Trunc);
                self.local_set_f32(TMP_F32);
                self.pop_runtime();
                let register = if operator == "setrenderintent" {
                    HostRegister::RenderIntent
                } else {
                    HostRegister::BlackPoint
                };
                self.emit_store_host_local(register, TMP_F32);
            }
            "setblendmode" => {
                if !self.dynamic_stack {
                    state.pop().ok_or_else(|| self.underflow(operator))?;
                }
                self.local_get(SCRATCH);
                self.local_get(SP);
                self.i32_const(i32::from(self.page_protocol()));
                self.emit_call_helper(Helper::BlendMode);
                self.local_set(SP);
                self.emit_check_stop_and_error();
            }
            "fillstroke" | "eofillstroke" => {
                let opcode = if operator == "fillstroke" {
                    HostCommandOpcode::FillStroke
                } else {
                    HostCommandOpcode::EofillStroke
                };
                self.emit_command_from_locals(opcode, &[]);
            }
            "begingroup" | "begingroupmeta" => {
                let has_profile = operator == "begingroupmeta";
                for _ in 0..if has_profile { 2 } else { 1 } {
                    self.pop_number(state, operator)?;
                }
                if has_profile {
                    self.load_number_at_sp(8);
                } else {
                    self.load_number_at_sp(4);
                }
                self.f32_const(0.0);
                self.body.push(Instruction::F32Max);
                self.body.push(Instruction::F32Trunc);
                self.body.push(Instruction::I32TruncSatF32U);
                self.i32_const(0xff);
                self.body.push(Instruction::I32And);
                self.body.push(Instruction::F32ConvertI32U);
                let flags = self.alloc_local(ValType::F32);
                self.local_set(flags);
                let profile = if has_profile {
                    self.load_number_at_sp(4);
                    self.f32_const(0.0);
                    self.body.push(Instruction::F32Max);
                    self.body.push(Instruction::F32Trunc);
                    let profile = self.alloc_local(ValType::F32);
                    self.local_set(profile);
                    profile
                } else {
                    let profile = self.alloc_local(ValType::F32);
                    self.f32_const(0.0);
                    self.local_set(profile);
                    profile
                };
                for _ in 0..if has_profile { 2 } else { 1 } {
                    self.pop_runtime();
                }
                let intent = self.emit_load_host_local(HostRegister::RenderIntent);
                let black_point = self.emit_load_host_local(HostRegister::BlackPoint);
                self.emit_command(
                    HostCommandOpcode::BeginGroup,
                    &[
                        CommandArg::Local(flags),
                        CommandArg::Local(profile),
                        CommandArg::Local(intent),
                        CommandArg::Local(black_point),
                    ],
                );
            }
            "endgroup" => {
                self.emit_command_from_locals(HostCommandOpcode::EndGroup, &[]);
            }
            "setsoftmask" => {
                self.pop_number(state, operator)?;
                self.load_number_at_sp(4);
                self.emit_nonnegative_id_f32();
                self.local_set_f32(TMP_F32);
                self.pop_runtime();
                self.emit_command(
                    HostCommandOpcode::SetSoftMask,
                    &[CommandArg::Local(TMP_F32)],
                );
            }
            "clearsoftmask" => {
                self.emit_command_from_locals(HostCommandOpcode::ClearSoftMask, &[]);
            }
            "setfillpattern" | "setstrokepattern" | "setfillshading" | "setstrokeshading" => {
                for _ in 0..7 {
                    self.pop_number(state, operator)?;
                }
                let mut locals = Vec::new();
                for index in 0..7 {
                    let local = self.alloc_local(ValType::F32);
                    self.load_number_at_sp(((7 - index) * 4) as u32);
                    self.local_set(local);
                    locals.push(local);
                }
                self.local_get(locals[0]);
                self.emit_nonnegative_id_f32();
                self.local_set_f32(locals[0]);
                for _ in 0..7 {
                    self.pop_runtime();
                }
                let opcode = match operator {
                    "setfillpattern" => HostCommandOpcode::SetFillPattern,
                    "setstrokepattern" => HostCommandOpcode::SetStrokePattern,
                    "setfillshading" => HostCommandOpcode::SetFillShading,
                    _ => HostCommandOpcode::SetStrokeShading,
                };
                let mut args: Vec<CommandArg> = locals.into_iter().map(CommandArg::Local).collect();
                args.push(CommandArg::Const(1.0));
                self.emit_command(opcode, &args);
            }
            "showshading" => {
                self.pop_number(state, operator)?;
                self.load_number_at_sp(4);
                self.emit_nonnegative_id_f32();
                let id = self.alloc_local(ValType::F32);
                self.local_set(id);
                self.pop_runtime();
                let mut args = vec![CommandArg::Local(id)];
                for register in [
                    ContextRegister::MatrixA,
                    ContextRegister::MatrixB,
                    ContextRegister::MatrixC,
                    ContextRegister::MatrixD,
                    ContextRegister::MatrixE,
                    ContextRegister::MatrixF,
                ] {
                    self.emit_state_addr(STATE_CONTEXT_OFFSET + register.index() as u32 * 4);
                    self.body.push(Instruction::F32Load(mem_arg()));
                    let local = self.alloc_local(ValType::F32);
                    self.local_set(local);
                    args.push(CommandArg::Local(local));
                }
                args.push(CommandArg::Const(0.0));
                self.emit_command(HostCommandOpcode::ShowShading, &args);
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
                    self.load_number_at_sp(((6 - index) * 4) as u32);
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
                let page = self.emit_page_count();
                self.emit_command(HostCommandOpcode::ShowPage, &[CommandArg::Local(page)]);
                if let Some(target) = self.sample_target {
                    let depth = self.nesting.saturating_sub(target) as u32;
                    self.body.push(Instruction::Br(depth));
                } else {
                    // Inside a runtime procedure helper: unwind to the caller
                    // (and ultimately to the eval sample tail).
                    self.i32_const(1);
                    self.body.push(Instruction::GlobalSet(STOP_SAMPLE_GLOBAL));
                    self.local_get(SP);
                    self.body.push(Instruction::Return);
                }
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
            "array" => {
                self.pop_number(state, operator)?;
                if self.dynamic_stack {
                    self.load_number_at_sp(4);
                    self.body.push(Instruction::I32TruncSatF32S);
                    let len = self.alloc_local(ValType::I32);
                    self.local_set(len);
                    self.emit_clear_negative_local(len);
                    self.pop_runtime();
                    self.local_get(len);
                } else {
                    self.load_number_at_sp(4);
                    self.body.push(Instruction::I32TruncSatF32S);
                    let len = self.alloc_local(ValType::I32);
                    self.local_set(len);
                    self.emit_clear_negative_local(len);
                    self.pop_runtime();
                    self.local_get(len);
                    state.push(Slot::Array);
                }
                self.emit_call_helper(Helper::NewArray);
                self.emit_push_result_tagged(TAG_ARRAY_BASE);
                if self.dynamic_stack {
                    state.clear();
                }
            }
            "dict" => {
                self.pop_number(state, operator)?;
                self.load_number_at_sp(4);
                self.f32_const(0.0);
                self.body.push(Instruction::F32Max);
                self.body.push(Instruction::F32Trunc);
                self.body.push(Instruction::I32TruncSatF32U);
                self.pop_runtime();
                self.emit_call_helper(Helper::NewDictCapacity);
                self.emit_push_result_tagged(TAG_DICT_BASE);
                if !self.dynamic_stack {
                    state.push(Slot::Dict(None));
                }
            }
            "[" => {
                self.push_word(MARK_BITS as i32);
                if !self.dynamic_stack {
                    state.push(Slot::Mark);
                }
            }
            "]" => {
                self.local_get(SCRATCH);
                self.local_get(SP);
                self.emit_call_helper(Helper::RightArray);
                self.local_set(SP);
                if !self.dynamic_stack {
                    if let Some(position) = state.iter().rposition(|s| matches!(s, Slot::Mark)) {
                        state.truncate(position);
                        state.push(Slot::Array);
                    } else {
                        state.push(Slot::Array);
                    }
                }
            }
            "<<" => {
                self.push_word(MARK_BITS as i32);
                if !self.dynamic_stack {
                    state.push(Slot::Mark);
                }
            }
            ">>" => {
                self.local_get(SCRATCH);
                self.local_get(SP);
                self.emit_call_helper(Helper::RightDict);
                self.local_set(SP);
                if !self.dynamic_stack {
                    if let Some(position) = state.iter().rposition(|s| matches!(s, Slot::Mark)) {
                        let spec = parse_static_dict(self.program, &state[position + 1..]);
                        state.truncate(position);
                        state.push(Slot::Dict(spec));
                    } else {
                        state.push(Slot::Dict(None));
                    }
                }
            }
            "begin" => {
                self.pop_any_op(state, operator)?;
                self.load_bits_at_sp(4);
                self.mask_payload();
                self.emit_call_helper(Helper::PushDict);
                self.pop_runtime();
                if self.dynamic_stack {
                    state.clear();
                }
            }
            "end" => {
                self.emit_call_helper(Helper::PopDict);
            }
            "def" => {
                self.pop_any_op(state, operator)?;
                self.pop_any_op(state, operator)?;
                self.load_bits_at_sp(8);
                self.mask_payload();
                self.load_bits_at_sp(4);
                self.emit_call_helper(Helper::Def);
                self.body.push(Instruction::Drop);
                self.pop_runtime();
                self.pop_runtime();
                if self.dynamic_stack {
                    state.clear();
                }
            }
            "load" => {
                self.pop_any_op(state, operator)?;
                let name_id = self.alloc_local(ValType::I32);
                let dict = self.alloc_local(ValType::I32);
                self.load_bits_at_sp(4);
                self.mask_payload();
                self.local_set(name_id);
                self.pop_runtime();
                self.local_get(name_id);
                self.emit_call_helper(Helper::Where);
                self.local_set(dict);
                self.local_get(dict);
                self.i32_const(0);
                self.body.push(Instruction::I32Ne);
                self.body.push(Instruction::If(BlockType::Empty));
                self.nesting += 1;
                self.local_get(dict);
                self.local_get(name_id);
                self.emit_call_helper(Helper::DictGet);
                self.emit_push_result_word();
                self.body.push(Instruction::Else);
                if self.page_protocol() {
                    self.i32_const(EVAL_ERROR_UNDEFINED);
                    self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
                    self.emit_abort_to_sample();
                } else {
                    self.push_number(0.0);
                }
                self.body.push(Instruction::End);
                self.nesting -= 1;
                self.dynamic_stack = true;
                state.clear();
            }
            "store" => {
                // `key value store` pops the value from the top and the key
                // below it, matching Ghostscript and PostScript.
                self.pop_any_op(state, operator)?;
                self.pop_any_op(state, operator)?;
                self.load_bits_at_sp(8);
                self.mask_payload();
                self.load_bits_at_sp(4);
                self.emit_call_helper(Helper::Store);
                self.body.push(Instruction::Drop);
                self.pop_runtime();
                self.pop_runtime();
                if self.dynamic_stack {
                    state.clear();
                }
            }
            "where" => {
                self.pop_any_op(state, operator)?;
                self.load_bits_at_sp(4);
                self.mask_payload();
                self.emit_call_helper(Helper::Where);
                let found = self.alloc_local(ValType::I32);
                self.local_set(found);
                self.pop_runtime();
                self.local_get(found);
                self.body.push(Instruction::I32Eqz);
                self.body.push(Instruction::If(BlockType::Empty));
                self.push_bool_word(false);
                self.body.push(Instruction::Else);
                self.local_get(found);
                self.i32_const(TAG_DICT_BASE as i32);
                self.body.push(Instruction::I32Or);
                self.emit_push_i32_word();
                self.push_bool_word(true);
                self.body.push(Instruction::End);
                self.dynamic_stack = true;
                state.clear();
            }
            "known" => {
                self.pop_any_op(state, operator)?;
                self.pop_any_op(state, operator)?;
                self.load_bits_at_sp(8);
                self.mask_payload();
                self.load_bits_at_sp(4);
                self.mask_payload();
                self.emit_call_helper(Helper::DictFind);
                self.i32_const(0);
                self.body.push(Instruction::I32Ne);
                self.i32_condition_to_bool_word();
                self.pop_runtime();
                self.pop_runtime();
                self.store_i32_word_at_sp(0);
                self.add_sp(4);
                if self.dynamic_stack {
                    state.clear();
                } else {
                    state.push(Slot::Bool(None));
                }
            }
            "get" => {
                self.pop_any_op(state, operator)?;
                self.pop_any_op(state, operator)?;
                self.load_bits_at_sp(8);
                self.load_bits_at_sp(4);
                self.emit_call_helper(Helper::Get);
                self.pop_runtime();
                self.pop_runtime();
                self.emit_push_result_word();
                if self.dynamic_stack {
                    state.clear();
                } else {
                    state.push(Slot::Number(None));
                }
            }
            "put" => {
                self.pop_any_op(state, operator)?;
                self.pop_any_op(state, operator)?;
                self.pop_any_op(state, operator)?;
                self.load_bits_at_sp(12);
                self.load_bits_at_sp(8);
                self.load_bits_at_sp(4);
                self.emit_call_helper(Helper::Put);
                self.pop_runtime();
                self.pop_runtime();
                self.pop_runtime();
                if self.dynamic_stack {
                    state.clear();
                }
            }
            "currentdict" => {
                self.emit_call_helper(Helper::CurrentDict);
                self.emit_push_result_tagged(TAG_DICT_BASE);
                if !self.dynamic_stack {
                    state.push(Slot::Dict(None));
                }
            }
            "countdictstack" => {
                self.emit_call_helper(Helper::CountDict);
                self.body.push(Instruction::F32ConvertI32S);
                self.store_at_sp(0);
                self.add_sp(4);
                if !self.dynamic_stack {
                    state.push(Slot::Number(None));
                }
            }
            "cleardictstack" => {
                self.emit_call_helper(Helper::ClearDict);
            }
            "save" => {
                self.emit_call_helper(Helper::Save);
                if self.host_file_import.is_some() {
                    let save_id = self.alloc_local(ValType::I32);
                    self.local_set(save_id);
                    let result =
                        self.emit_file_call(JitFileOp::SaveFileState, Some(save_id), None)?;
                    self.emit_file_error_check(result);
                    self.local_get(save_id);
                }
                self.emit_push_result_tagged(TAG_SAVE_BASE);
                if !self.dynamic_stack {
                    state.push(Slot::Save);
                }
            }
            "restore" => {
                self.pop_any_op(state, operator)?;
                let word = self.alloc_local(ValType::I32);
                let id = self.alloc_local(ValType::I32);
                self.load_bits_at_sp(4);
                self.local_set(word);
                self.local_get(word);
                self.i32_const(TAG_MASK as i32);
                self.body.push(Instruction::I32And);
                self.i32_const(TAG_BASE as i32);
                self.body.push(Instruction::I32Eq);
                self.local_get(word);
                self.i32_const(TAG_TYPE_SHIFT as i32);
                self.body.push(Instruction::I32ShrU);
                self.i32_const(TAG_TYPE_MASK as i32);
                self.body.push(Instruction::I32And);
                self.i32_const(TAG_SAVE as i32);
                self.body.push(Instruction::I32Eq);
                self.body.push(Instruction::I32And);
                self.body
                    .push(Instruction::If(BlockType::Result(ValType::I32)));
                self.local_get(word);
                self.i32_const(PAYLOAD_MASK as i32);
                self.body.push(Instruction::I32And);
                self.body.push(Instruction::Else);
                self.local_get(word);
                self.body.push(Instruction::F32ReinterpretI32);
                self.body.push(Instruction::I32TruncSatF32S);
                self.body.push(Instruction::End);
                self.local_set(id);
                self.pop_runtime();
                self.local_get(id);
                self.emit_call_helper(Helper::Restore);
                let restored = self.alloc_local(ValType::I32);
                self.local_set(restored);
                if self.host_file_import.is_some() {
                    self.local_get(restored);
                    self.i32_const(0);
                    self.body.push(Instruction::I32Eq);
                    self.body.push(Instruction::If(BlockType::Empty));
                    self.nesting += 1;
                    let result =
                        self.emit_file_call(JitFileOp::RestoreFileState, Some(id), None)?;
                    self.emit_file_error_check(result);
                    self.body.push(Instruction::End);
                    self.nesting -= 1;
                }
                if self.dynamic_stack {
                    state.clear();
                }
            }
            "undef" => {
                self.pop_any_op(state, operator)?;
                self.pop_any_op(state, operator)?;
                self.load_bits_at_sp(8);
                self.mask_payload();
                self.load_bits_at_sp(4);
                self.mask_payload();
                self.emit_call_helper(Helper::DictRemove);
                self.body.push(Instruction::Drop);
                self.pop_runtime();
                self.pop_runtime();
                if self.dynamic_stack {
                    state.clear();
                }
            }
            "maxlength" => {
                self.pop_any_op(state, operator)?;
                self.load_bits_at_sp(4);
                self.mask_payload();
                self.emit_call_helper(Helper::DictMaxlength);
                self.body.push(Instruction::F32ConvertI32S);
                self.pop_runtime();
                self.store_at_sp(0);
                self.add_sp(4);
                if self.dynamic_stack {
                    state.clear();
                } else {
                    state.push(Slot::Number(None));
                }
            }
            "length" => {
                let popped = self.pop_any_op(state, operator)?;
                if let (false, Some(Slot::Name(id))) = (self.dynamic_stack, popped) {
                    let len = self
                        .program
                        .name(id)
                        .map(|name| name.chars().count())
                        .unwrap_or(0) as f32;
                    self.pop_runtime();
                    self.push_number(len);
                    if !self.dynamic_stack {
                        state.push(Slot::Number(Some(len)));
                    }
                } else {
                    self.load_bits_at_sp(4);
                    self.emit_call_helper(Helper::Length);
                    self.body.push(Instruction::F32ConvertI32S);
                    self.pop_runtime();
                    self.store_at_sp(0);
                    self.add_sp(4);
                    if !self.dynamic_stack {
                        state.push(Slot::Number(None));
                    }
                }
            }
            other => {
                return Err(Error::Unsupported(format!("operator {other:?}")));
            }
        }
        Ok(())
    }

    fn pop_any_op(
        &mut self,
        state: &mut StackState,
        operator: &str,
    ) -> Result<Option<Slot>, Error> {
        if self.dynamic_stack {
            return Ok(None);
        }
        state
            .pop()
            .map(Some)
            .ok_or_else(|| self.underflow(operator))
    }

    fn load_bits_at_sp(&mut self, offset_from_sp: u32) {
        self.local_get(SCRATCH);
        self.local_get(SP);
        self.i32_const(offset_from_sp as i32);
        self.body.push(Instruction::I32Sub);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::I32Load(mem_arg()));
    }

    fn mask_payload(&mut self) {
        self.i32_const(PAYLOAD_MASK as i32);
        self.body.push(Instruction::I32And);
    }

    fn push_word(&mut self, word: i32) {
        self.i32_const(word);
        self.body.push(Instruction::F32ReinterpretI32);
        self.store_at_sp(0);
        self.add_sp(4);
    }

    fn emit_push_i32_word(&mut self) {
        self.body.push(Instruction::F32ReinterpretI32);
        self.store_at_sp(0);
        self.add_sp(4);
    }

    fn emit_push_result_word(&mut self) {
        self.body.push(Instruction::F32ReinterpretI32);
        self.store_at_sp(0);
        self.add_sp(4);
    }

    fn emit_push_result_tagged(&mut self, tag_base: u32) {
        self.i32_const(tag_base as i32);
        self.body.push(Instruction::I32Or);
        self.emit_push_i32_word();
    }

    fn emit_clear_negative_local(&mut self, local: u32) {
        self.local_get(local);
        self.i32_const(0);
        self.body.push(Instruction::I32LtS);
        self.body.push(Instruction::If(BlockType::Empty));
        self.i32_const(0);
        self.local_set(local);
        self.body.push(Instruction::End);
        self.local_get(local);
        self.i32_const(65536);
        self.body.push(Instruction::I32GtS);
        self.body.push(Instruction::If(BlockType::Empty));
        self.i32_const(65536);
        self.local_set(local);
        self.body.push(Instruction::End);
    }

    fn emit_string_literal(&mut self, bytes: &[u8]) {
        let raw = self.alloc_local(ValType::I32);
        self.i32_const(bytes.len() as i32);
        self.emit_call_helper(Helper::NewString);
        self.local_set(raw);
        for (index, byte) in bytes.iter().enumerate() {
            self.body.push(Instruction::GlobalGet(HEAP_GLOBAL));
            self.local_get(raw);
            self.body.push(Instruction::I32Add);
            self.i32_const((8 + index as u32 * 4) as i32);
            self.body.push(Instruction::I32Add);
            self.i32_const(i32::from(*byte));
            self.body.push(Instruction::I32Store(mem_arg()));
        }
        self.local_get(raw);
        self.i32_const(TAG_STRING_BASE as i32);
        self.body.push(Instruction::I32Or);
        self.emit_push_i32_word();
    }

    fn emit_call_helper(&mut self, helper: Helper) {
        self.body
            .push(Instruction::Call(helper.index() + self.extra_imports));
    }

    fn emit_abort_to_sample(&mut self) {
        if let Some(target) = self.sample_target {
            let depth = self.nesting.saturating_sub(target) as u32;
            self.body.push(Instruction::Br(depth));
        } else {
            self.local_get(SP);
            self.body.push(Instruction::Return);
        }
    }

    fn emit_check_stop_and_error(&mut self) {
        for global in [STOP_SAMPLE_GLOBAL, RUNTIME_ERROR_GLOBAL] {
            self.body.push(Instruction::GlobalGet(global));
            self.i32_const(0);
            self.body.push(Instruction::I32Ne);
            self.body.push(Instruction::If(BlockType::Empty));
            self.nesting += 1;
            self.emit_abort_to_sample();
            self.body.push(Instruction::End);
            self.nesting -= 1;
        }
        if let (Some(&target), Some(&depth_local)) =
            (self.loop_targets.last(), self.loop_depths.last())
        {
            self.body.push(Instruction::GlobalGet(EXIT_TARGET_GLOBAL));
            self.i32_const(0);
            self.body.push(Instruction::I32Ne);
            self.body.push(Instruction::If(BlockType::Empty));
            self.nesting += 1;
            self.body.push(Instruction::GlobalGet(EXIT_TARGET_GLOBAL));
            self.local_get(depth_local);
            self.body.push(Instruction::I32Eq);
            self.body.push(Instruction::If(BlockType::Empty));
            self.nesting += 1;
            self.i32_const(0);
            self.body.push(Instruction::GlobalSet(EXIT_TARGET_GLOBAL));
            self.emit_loop_depth_decrement();
            let depth = self.nesting.saturating_sub(target) as u32;
            self.body.push(Instruction::Br(depth));
            self.body.push(Instruction::Else);
            self.emit_abort_to_sample();
            self.body.push(Instruction::End);
            self.nesting -= 1;
            self.body.push(Instruction::End);
            self.nesting -= 1;
        } else if self.is_proc_helper {
            self.body.push(Instruction::GlobalGet(EXIT_TARGET_GLOBAL));
            self.i32_const(0);
            self.body.push(Instruction::I32Ne);
            self.body.push(Instruction::If(BlockType::Empty));
            self.nesting += 1;
            self.local_get(SP);
            self.body.push(Instruction::Return);
            self.body.push(Instruction::End);
            self.nesting -= 1;
        } else {
            self.body.push(Instruction::GlobalGet(EXIT_TARGET_GLOBAL));
            self.i32_const(0);
            self.body.push(Instruction::I32Ne);
            self.body.push(Instruction::If(BlockType::Empty));
            self.nesting += 1;
            self.emit_abort_to_sample();
            self.body.push(Instruction::End);
            self.nesting -= 1;
        }
    }

    fn emit_call_proc_word(&mut self, word: u32) {
        self.dynamic_dispatch = true;
        self.local_get(word);
        self.i32_const(TAG_MASK as i32);
        self.body.push(Instruction::I32And);
        self.i32_const(TAG_BASE as i32);
        self.body.push(Instruction::I32Eq);
        self.local_get(word);
        self.i32_const(TAG_TYPE_SHIFT as i32);
        self.body.push(Instruction::I32ShrU);
        self.i32_const(TAG_TYPE_MASK as i32);
        self.body.push(Instruction::I32And);
        self.i32_const(TAG_PROC as i32);
        self.body.push(Instruction::I32Eq);
        self.body.push(Instruction::I32And);
        self.body.push(Instruction::If(BlockType::Empty));
        self.nesting += 1;
        self.local_get(SCRATCH);
        self.local_get(SP);
        self.local_get(word);
        self.i32_const(PAYLOAD_MASK as i32);
        self.body.push(Instruction::I32And);
        self.emit_call_helper(Helper::CallProc);
        self.local_set(SP);
        self.emit_check_stop_and_error();
        self.body.push(Instruction::Else);
        if self.page_protocol() {
            self.i32_const(EVAL_ERROR_TYPE);
            self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
            self.emit_abort_to_sample();
        }
        self.body.push(Instruction::End);
        self.nesting -= 1;
    }

    fn emit_exec_name_value(&mut self, name_local: u32) {
        self.dynamic_dispatch = true;
        self.local_get(SCRATCH);
        self.local_get(SP);
        self.local_get(name_local);
        self.emit_call_helper(Helper::ExecName);
        self.local_set(SP);
        self.emit_check_stop_and_error();
        self.dynamic_stack = true;
    }

    fn emit_exec_name_id(&mut self, name_id: u32) {
        let name_local = self.alloc_local(ValType::I32);
        self.i32_const(name_id as i32);
        self.local_set(name_local);
        self.emit_exec_name_value(name_local);
    }

    fn emit_dynamic_name_id(&mut self, name_id: u32) {
        self.dynamic_dispatch = true;
        let name_local = self.alloc_local(ValType::I32);
        self.i32_const(name_id as i32);
        self.local_set(name_local);
        self.local_get(SCRATCH);
        self.local_get(SP);
        self.local_get(name_local);
        self.emit_call_helper(Helper::ExecDynamicName);
        self.local_set(SP);
        self.emit_check_stop_and_error();
        self.dynamic_stack = true;
    }

    fn compile_setfont(&mut self, state: &mut StackState) -> Result<(), Error> {
        if self.dynamic_stack {
            self.emit_runtime_setfont();
            state.clear();
            return Ok(());
        }
        let Some(operand) = state.pop() else {
            if self.page_protocol() {
                self.i32_const(EVAL_ERROR_TYPE);
                self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
                self.emit_abort_to_sample();
            }
            return Ok(());
        };
        match operand {
            Slot::Bool(_) => {
                self.pop_runtime();
                if self.page_protocol() {
                    self.i32_const(EVAL_ERROR_TYPE);
                    self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
                    self.emit_abort_to_sample();
                }
                Ok(())
            }
            Slot::Number(Some(value)) => {
                let id = value.max(0.0).trunc();
                self.pop_runtime();
                self.emit_store_host_const(HostRegister::TextFont, id);
                self.emit_mark_text_present(host_text_bit(HostRegister::TextFont));
                Ok(())
            }
            Slot::Number(None) => {
                self.emit_runtime_setfont();
                Ok(())
            }
            Slot::Dict(Some(spec)) => match spec.font_id {
                Some(DictField::KnownNumber(font_value)) => {
                    let id = font_value.max(0.0).trunc();
                    let font_id = id as u32;
                    let index = self.fonts.fonts.iter().position(|font| font.id == font_id);
                    let code_field = match (&spec.code_bytes, &spec.code_length) {
                        (Some(DictField::Dynamic), _) | (None, Some(DictField::Dynamic)) => {
                            Some(DictField::Dynamic)
                        }
                        (Some(field), _) => Some(field.clone()),
                        (None, Some(field)) => Some(field.clone()),
                        _ => None,
                    };
                    if matches!(code_field, Some(DictField::Dynamic)) {
                        self.emit_runtime_setfont();
                        return Ok(());
                    }
                    self.pop_runtime();
                    self.emit_store_host_const(HostRegister::TextFont, id);
                    self.emit_mark_text_present(host_text_bit(HostRegister::TextFont));
                    match code_field {
                        Some(DictField::KnownNumber(raw)) => {
                            let code_bytes = raw.max(0.0).trunc() as u8;
                            if let Some(index) = index {
                                if matches!(code_bytes, 1 | 2) {
                                    let global = FONT_CODE_GLOBAL_BASE + index as u32;
                                    self.body.push(Instruction::I32Const(i32::from(code_bytes)));
                                    self.body.push(Instruction::GlobalSet(global));
                                }
                            }
                            Ok(())
                        }
                        Some(DictField::Other) | Some(DictField::Dynamic) | None => Ok(()),
                    }
                }
                Some(DictField::Dynamic) => {
                    self.emit_runtime_setfont();
                    Ok(())
                }
                Some(DictField::Other) | None => {
                    self.pop_runtime();
                    Ok(())
                }
            },
            Slot::Dict(None) => {
                self.emit_runtime_setfont();
                Ok(())
            }
            _ => {
                self.emit_runtime_setfont();
                Ok(())
            }
        }
    }

    fn emit_runtime_setfont(&mut self) {
        self.local_get(SCRATCH);
        self.local_get(SP);
        self.i32_const(i32::from(self.page_protocol()));
        self.emit_call_helper(Helper::SetFont);
        self.local_set(SP);
        self.emit_check_stop_and_error();
    }

    fn emit_show_image_command(
        &mut self,
        image_id: CommandArg,
        matrix: Option<[f32; 6]>,
        matrix_locals: Option<[u32; 6]>,
    ) {
        let mut args = Vec::with_capacity(8);
        args.push(image_id);
        match (matrix, matrix_locals) {
            (Some(matrix), _) => {
                for value in matrix {
                    args.push(CommandArg::Const(value));
                }
            }
            (None, Some(locals)) => {
                for local in locals {
                    args.push(CommandArg::Local(local));
                }
            }
            (None, None) => {
                for register in [
                    ContextRegister::MatrixA,
                    ContextRegister::MatrixB,
                    ContextRegister::MatrixC,
                    ContextRegister::MatrixD,
                    ContextRegister::MatrixE,
                    ContextRegister::MatrixF,
                ] {
                    let local = self.alloc_local(ValType::F32);
                    self.emit_state_addr(STATE_CONTEXT_OFFSET + register.index() as u32 * 4);
                    self.body.push(Instruction::F32Load(mem_arg()));
                    self.local_set(local);
                    args.push(CommandArg::Local(local));
                }
            }
        }
        args.push(CommandArg::Const(0.0));
        self.emit_command(HostCommandOpcode::ShowImage, &args);
    }

    fn load_context_matrix_locals(&mut self) -> [u32; 6] {
        let mut locals = [0u32; 6];
        for (index, register) in [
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
            let local = self.alloc_local(ValType::F32);
            self.emit_state_addr(STATE_CONTEXT_OFFSET + register.index() as u32 * 4);
            self.body.push(Instruction::F32Load(mem_arg()));
            self.local_set(local);
            locals[index] = local;
        }
        locals
    }

    fn emit_image_mismatch_error(&mut self, type_error: bool) {
        self.emit_state_addr(STATE_COMMAND_COUNT_OFFSET);
        self.body.push(Instruction::I32Load(mem_arg()));
        self.i32_const(JIT_HOST_COMMAND_CAPACITY as i32);
        self.body.push(Instruction::I32GeU);
        self.body.push(Instruction::If(BlockType::Empty));
        self.nesting += 1;
        self.i32_const(EVAL_ERROR_COMMAND_QUEUE);
        self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
        self.emit_abort_to_sample();
        if type_error {
            self.body.push(Instruction::Else);
            self.i32_const(EVAL_ERROR_TYPE);
            self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
            self.emit_abort_to_sample();
        }
        self.body.push(Instruction::End);
        self.nesting -= 1;
    }

    fn compile_baked_image(
        &mut self,
        proc: u32,
        pc: u32,
        state: &mut StackState,
    ) -> Result<(), Error> {
        let site = self
            .baked_images
            .sites
            .get(&(proc, pc))
            .cloned()
            .ok_or_else(|| {
                Error::Unsupported(
                    "operator \"image\" requires a statically known dictionary".to_string(),
                )
            })?;
        if matches!(site, BakedImageSite::HostDecode) {
            return self.compile_host_decode_site(state);
        }
        let guard_underflow = self.dynamic_stack && !matches!(site, BakedImageSite::EmptyStack);
        if guard_underflow {
            self.local_get(SP);
            self.i32_const(4);
            self.body.push(Instruction::I32LtU);
            self.body.push(Instruction::If(BlockType::Empty));
            self.nesting += 1;
            if self.page_protocol() {
                self.i32_const(EVAL_ERROR_TYPE);
                self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
                self.emit_abort_to_sample();
            }
            self.body.push(Instruction::Else);
        }
        let operand_word = if matches!(site, BakedImageSite::Dynamic { .. }) {
            let word = self.alloc_local(ValType::I32);
            self.load_bits_at_sp(4);
            self.local_set(word);
            Some(word)
        } else {
            None
        };
        if !matches!(site, BakedImageSite::EmptyStack) {
            self.pop_runtime();
            if !self.dynamic_stack {
                state.pop().ok_or_else(|| self.underflow("image"))?;
            }
        }
        match site {
            BakedImageSite::Spec { matrix } => {
                let image_id = self.alloc_local(ValType::F32);
                self.body.push(Instruction::GlobalGet(IMAGE_COUNTER_GLOBAL));
                self.body.push(Instruction::F32ConvertI32U);
                self.local_set(image_id);
                self.body.push(Instruction::GlobalGet(IMAGE_COUNTER_GLOBAL));
                self.i32_const(1);
                self.body.push(Instruction::I32Add);
                self.body.push(Instruction::GlobalSet(IMAGE_COUNTER_GLOBAL));
                let id_arg = CommandArg::Local(image_id);
                self.emit_show_image_command(id_arg, matrix, None);
            }
            BakedImageSite::Fixed { image_id, matrix } => {
                self.emit_show_image_command(CommandArg::Const(image_id as f32), matrix, None);
            }
            BakedImageSite::Dynamic {
                variants,
                host_fallback,
            } => {
                let Some(word) = operand_word else {
                    return Err(Error::Unsupported(
                        "operator \"image\": dynamic image site has no operand".to_string(),
                    ));
                };
                let is_dict = self.alloc_local(ValType::I32);
                self.local_get(word);
                self.i32_const(TAG_MASK as i32);
                self.body.push(Instruction::I32And);
                self.i32_const(TAG_BASE as i32);
                self.body.push(Instruction::I32Eq);
                self.local_get(word);
                self.i32_const(TAG_TYPE_SHIFT as i32);
                self.body.push(Instruction::I32ShrU);
                self.i32_const(TAG_TYPE_MASK as i32);
                self.body.push(Instruction::I32And);
                self.i32_const(TAG_DICT as i32);
                self.body.push(Instruction::I32Eq);
                self.body.push(Instruction::I32And);
                self.local_set(is_dict);
                self.local_get(is_dict);
                self.body.push(Instruction::If(BlockType::Empty));
                self.nesting += 1;
                let hash = self.alloc_local(ValType::I32);
                self.local_get(word);
                self.i32_const(0);
                self.emit_call_helper(Helper::ImageHash);
                self.local_set(hash);
                let image_id = self.alloc_local(ValType::I32);
                self.i32_const(0);
                self.local_set(image_id);
                let matrix_locals = self.load_context_matrix_locals();
                for variant in &variants {
                    self.local_get(hash);
                    self.i32_const(variant.hash as i32);
                    self.body.push(Instruction::I32Eq);
                    self.body.push(Instruction::If(BlockType::Empty));
                    self.nesting += 1;
                    self.i32_const(variant.image_id as i32);
                    self.local_set(image_id);
                    if let Some(matrix) = variant.matrix {
                        for (local, value) in matrix_locals.iter().copied().zip(matrix) {
                            self.f32_const(value);
                            self.local_set(local);
                        }
                    }
                    self.body.push(Instruction::End);
                    self.nesting -= 1;
                }
                self.local_get(image_id);
                self.body.push(Instruction::I32Eqz);
                self.body.push(Instruction::If(BlockType::Empty));
                self.nesting += 1;
                if host_fallback {
                    self.emit_host_image_call(word)?;
                } else {
                    self.emit_image_mismatch_error(self.page_protocol());
                }
                self.body.push(Instruction::Else);
                let image_id_f32 = self.alloc_local(ValType::F32);
                self.local_get(image_id);
                self.body.push(Instruction::F32ConvertI32U);
                self.local_set(image_id_f32);
                let id_arg = CommandArg::Local(image_id_f32);
                self.emit_show_image_command(id_arg, None, Some(matrix_locals));
                self.body.push(Instruction::End);
                self.nesting -= 1;
                self.body.push(Instruction::Else);
                if self.page_protocol() {
                    self.i32_const(EVAL_ERROR_TYPE);
                    self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
                    self.emit_abort_to_sample();
                }
                self.body.push(Instruction::End);
                self.nesting -= 1;
            }
            BakedImageSite::NonDictionary | BakedImageSite::EmptyStack => {
                if self.page_protocol() {
                    self.i32_const(EVAL_ERROR_TYPE);
                    self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
                    self.emit_abort_to_sample();
                }
            }
            BakedImageSite::HostDecode => unreachable!("handled before operand pop"),
        }
        if guard_underflow {
            self.body.push(Instruction::End);
            self.nesting -= 1;
        }
        Ok(())
    }

    fn pop_runtime_slots(&mut self, slots: u32) {
        if slots == 0 {
            return;
        }
        self.local_get(SP);
        self.i32_const((slots * 4) as i32);
        self.body.push(Instruction::I32Sub);
        self.local_set(SP);
    }

    fn pop_any_ops(
        &mut self,
        state: &mut StackState,
        operator: &str,
        count: usize,
    ) -> Result<(), Error> {
        for _ in 0..count {
            self.pop_any_op(state, operator)?;
        }
        Ok(())
    }

    fn emit_load_sp_word(&mut self, offset: u32) -> u32 {
        let local = self.alloc_local(ValType::I32);
        self.load_bits_at_sp(offset);
        self.local_set(local);
        local
    }

    fn emit_file_call(
        &mut self,
        op: JitFileOp,
        a: Option<u32>,
        b: Option<u32>,
    ) -> Result<u32, Error> {
        let import = self.host_file_import.ok_or_else(|| {
            Error::Unsupported("operator requires the host file-table import".to_string())
        })?;
        self.local_get(SCRATCH);
        self.i32_const(op.as_u32() as i32);
        if let Some(local) = a {
            self.local_get(local);
        } else {
            self.i32_const(0);
        }
        if let Some(local) = b {
            self.local_get(local);
        } else {
            self.i32_const(0);
        }
        self.i32_const(0);
        self.i32_const(0);
        self.body.push(Instruction::Call(import));
        let result = self.alloc_local(ValType::I32);
        self.local_set(result);
        Ok(result)
    }

    fn emit_file_error_check(&mut self, result: u32) {
        let code = self.alloc_local(ValType::I32);
        self.local_get(result);
        self.i32_const(0);
        self.body.push(Instruction::I32LtS);
        self.body.push(Instruction::If(BlockType::Empty));
        self.nesting += 1;
        self.i32_const(EVAL_ERROR_HOST_PROTOCOL);
        self.local_set(code);
        for (host_code, eval_code) in [
            (HOST_FILE_ERROR_TYPE, EVAL_ERROR_TYPE),
            (HOST_FILE_ERROR_UNDEFINED, EVAL_ERROR_UNDEFINED),
            (HOST_FILE_ERROR_ACCESS, EVAL_ERROR_INVALID_ACCESS),
            (HOST_FILE_ERROR_RANGE, EVAL_ERROR_RANGE),
            (HOST_FILE_ERROR_LIMIT, EVAL_ERROR_LIMIT),
            (HOST_FILE_ERROR_PROTOCOL, EVAL_ERROR_HOST_PROTOCOL),
        ] {
            self.local_get(result);
            self.i32_const(host_code);
            self.body.push(Instruction::I32Eq);
            self.body.push(Instruction::If(BlockType::Empty));
            self.nesting += 1;
            self.i32_const(eval_code);
            self.local_set(code);
            self.body.push(Instruction::End);
            self.nesting -= 1;
        }
        self.local_get(code);
        self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
        self.emit_abort_to_sample();
        self.body.push(Instruction::End);
        self.nesting -= 1;
    }

    fn emit_push_file_handle(&mut self, id_local: u32) {
        let rel = self.alloc_local(ValType::I32);
        self.emit_call_helper(Helper::NewDict);
        self.local_set(rel);
        self.local_get(rel);
        self.i32_const(FILE_HANDLE_KEY_ID as i32);
        self.local_get(id_local);
        self.body.push(Instruction::F32ConvertI32S);
        self.body.push(Instruction::I32ReinterpretF32);
        self.emit_call_helper(Helper::DictUpsert);
        self.local_get(rel);
        self.i32_const(TAG_DICT_BASE as i32);
        self.body.push(Instruction::I32Or);
        self.emit_push_i32_word();
    }

    fn emit_push_positive_handle(&mut self, result: u32) {
        self.local_get(result);
        self.i32_const(0);
        self.body.push(Instruction::I32LeS);
        self.body.push(Instruction::If(BlockType::Empty));
        self.nesting += 1;
        self.i32_const(EVAL_ERROR_HOST_PROTOCOL);
        self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
        self.emit_abort_to_sample();
        self.body.push(Instruction::End);
        self.nesting -= 1;
        self.emit_push_file_handle(result);
    }

    fn compile_read_result(&mut self, result: u32) {
        self.local_get(result);
        self.i32_const(HOST_FILE_READ_EOF);
        self.body.push(Instruction::I32Eq);
        self.body.push(Instruction::If(BlockType::Empty));
        self.nesting += 1;
        self.push_bool_word(false);
        self.body.push(Instruction::Else);
        self.emit_file_error_check(result);
        self.local_get(result);
        self.body.push(Instruction::F32ConvertI32S);
        self.store_at_sp(0);
        self.add_sp(4);
        self.push_bool_word(true);
        self.body.push(Instruction::End);
        self.nesting -= 1;
    }

    fn compile_string_read_result(&mut self, result: u32, target: u32) {
        self.emit_file_error_check(result);
        let len = self.alloc_local(ValType::I32);
        let flag = self.alloc_local(ValType::I32);
        self.local_get(result);
        self.i32_const(1);
        self.body.push(Instruction::I32ShrU);
        self.local_set(len);
        self.local_get(result);
        self.i32_const(1);
        self.body.push(Instruction::I32And);
        self.local_set(flag);
        self.local_get(target);
        self.local_get(len);
        self.emit_call_helper(Helper::StringPrefix);
        let string_word = self.alloc_local(ValType::I32);
        self.local_set(string_word);
        self.local_get(string_word);
        self.emit_push_i32_word();
        self.local_get(flag);
        self.i32_condition_to_bool_word();
        self.emit_push_i32_word();
    }

    fn compile_file_operator(
        &mut self,
        operator: &str,
        state: &mut StackState,
    ) -> Result<(), Error> {
        match operator {
            "file" => {
                self.pop_any_ops(state, operator, 2)?;
                let name = self.emit_load_sp_word(8);
                let access = self.emit_load_sp_word(4);
                self.pop_runtime_slots(2);
                let result = self.emit_file_call(JitFileOp::File, Some(name), Some(access))?;
                self.emit_file_error_check(result);
                self.emit_push_positive_handle(result);
            }
            "closefile" => {
                self.pop_any_ops(state, operator, 1)?;
                let handle = self.emit_load_sp_word(4);
                self.pop_runtime_slots(1);
                let result = self.emit_file_call(JitFileOp::CloseFile, Some(handle), None)?;
                self.emit_file_error_check(result);
            }
            "read" => {
                self.pop_any_ops(state, operator, 1)?;
                let handle = self.emit_load_sp_word(4);
                self.pop_runtime_slots(1);
                let result = self.emit_file_call(JitFileOp::Read, Some(handle), None)?;
                self.compile_read_result(result);
            }
            "readstring" | "readline" | "readhexstring" => {
                self.pop_any_ops(state, operator, 2)?;
                let handle = self.emit_load_sp_word(8);
                let target = self.emit_load_sp_word(4);
                self.pop_runtime_slots(2);
                let op = match operator {
                    "readstring" => JitFileOp::ReadString,
                    "readline" => JitFileOp::ReadLine,
                    _ => JitFileOp::ReadHexString,
                };
                let result = self.emit_file_call(op, Some(handle), Some(target))?;
                self.compile_string_read_result(result, target);
            }
            "write" => {
                self.pop_any_ops(state, operator, 2)?;
                let handle = self.emit_load_sp_word(8);
                let value = self.emit_load_sp_word(4);
                self.pop_runtime_slots(2);
                let result = self.emit_file_call(JitFileOp::Write, Some(handle), Some(value))?;
                self.emit_file_error_check(result);
            }
            "writestring" | "writehexstring" => {
                self.pop_any_ops(state, operator, 2)?;
                let handle = self.emit_load_sp_word(8);
                let value = self.emit_load_sp_word(4);
                self.pop_runtime_slots(2);
                let op = if operator == "writestring" {
                    JitFileOp::WriteString
                } else {
                    JitFileOp::WriteHexString
                };
                let result = self.emit_file_call(op, Some(handle), Some(value))?;
                self.emit_file_error_check(result);
            }
            "flushfile" => {
                self.pop_any_ops(state, operator, 1)?;
                let handle = self.emit_load_sp_word(4);
                self.pop_runtime_slots(1);
                let result = self.emit_file_call(JitFileOp::FlushFile, Some(handle), None)?;
                self.emit_file_error_check(result);
            }
            "fileposition" => {
                self.pop_any_ops(state, operator, 1)?;
                let handle = self.emit_load_sp_word(4);
                self.pop_runtime_slots(1);
                let result = self.emit_file_call(JitFileOp::FilePosition, Some(handle), None)?;
                self.emit_file_error_check(result);
                self.local_get(result);
                self.body.push(Instruction::F32ConvertI32U);
                self.store_at_sp(0);
                self.add_sp(4);
            }
            "setfileposition" => {
                self.pop_any_ops(state, operator, 2)?;
                let handle = self.emit_load_sp_word(8);
                let value = self.emit_load_sp_word(4);
                self.pop_runtime_slots(2);
                let result =
                    self.emit_file_call(JitFileOp::SetFilePosition, Some(handle), Some(value))?;
                self.emit_file_error_check(result);
            }
            "status" => {
                self.pop_any_ops(state, operator, 1)?;
                let value = self.emit_load_sp_word(4);
                self.pop_runtime_slots(1);
                let result = self.emit_file_call(JitFileOp::Status, Some(value), None)?;
                self.emit_file_error_check(result);
                self.local_get(result);
                self.i32_condition_to_bool_word();
                self.emit_push_i32_word();
            }
            "currentfile" => {
                let result = self.emit_file_call(JitFileOp::CurrentFile, None, None)?;
                self.emit_file_error_check(result);
                self.emit_push_positive_handle(result);
            }
            "deletefile" => {
                self.pop_any_ops(state, operator, 1)?;
                let name = self.emit_load_sp_word(4);
                self.pop_runtime_slots(1);
                let result = self.emit_file_call(JitFileOp::DeleteFile, Some(name), None)?;
                self.emit_file_error_check(result);
            }
            "renamefile" => {
                self.pop_any_ops(state, operator, 2)?;
                let old = self.emit_load_sp_word(8);
                let new = self.emit_load_sp_word(4);
                self.pop_runtime_slots(2);
                let result = self.emit_file_call(JitFileOp::RenameFile, Some(old), Some(new))?;
                self.emit_file_error_check(result);
            }
            _ => {
                return Err(Error::Unsupported(format!(
                    "operator {operator:?} is not a PostScript file operator"
                )))
            }
        }
        self.dynamic_stack = true;
        state.clear();
        Ok(())
    }

    fn emit_host_image_call(&mut self, word: u32) -> Result<(), Error> {
        let import = self.host_image_import.ok_or_else(|| {
            Error::Unsupported(
                "operator \"image\" requires the host image decoder import".to_string(),
            )
        })?;
        let out_addr = self.alloc_local(ValType::I32);
        self.local_get(SCRATCH);
        self.i32_const((HEAP_OFFSET + H_HOST_IMAGE_RESULT) as i32);
        self.body.push(Instruction::I32Add);
        self.local_set(out_addr);
        self.local_get(SCRATCH);
        self.local_get(word);
        self.local_get(out_addr);
        self.body.push(Instruction::Call(import));
        let status = self.alloc_local(ValType::I32);
        self.local_set(status);
        self.local_get(status);
        self.i32_const(HOST_IMAGE_RESULT_OK);
        self.body.push(Instruction::I32Ne);
        self.body.push(Instruction::If(BlockType::Empty));
        self.nesting += 1;
        self.local_get(status);
        self.i32_const(HOST_IMAGE_RESULT_DECLINED);
        self.body.push(Instruction::I32Eq);
        self.body.push(Instruction::If(BlockType::Empty));
        self.nesting += 1;
        self.i32_const(EVAL_ERROR_IMAGE_DECODE);
        self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
        self.body.push(Instruction::Else);
        self.i32_const(EVAL_ERROR_HOST_PROTOCOL);
        self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
        self.body.push(Instruction::End);
        self.nesting -= 1;
        self.emit_abort_to_sample();
        self.body.push(Instruction::End);
        self.nesting -= 1;
        let id = self.alloc_local(ValType::I32);
        self.local_get(out_addr);
        self.body.push(Instruction::I32Load(mem_arg()));
        self.local_set(id);
        let id_f32 = self.alloc_local(ValType::F32);
        self.local_get(id);
        self.body.push(Instruction::F32ConvertI32U);
        self.local_set(id_f32);
        let mut matrix = [0u32; 6];
        for (index, local) in matrix.iter_mut().enumerate() {
            let value = self.alloc_local(ValType::F32);
            self.local_get(out_addr);
            self.body
                .push(Instruction::F32Load(mem_arg_off(4 + index as u32 * 4)));
            self.local_set(value);
            *local = value;
        }
        self.emit_show_image_command(CommandArg::Local(id_f32), None, Some(matrix));
        Ok(())
    }

    fn compile_host_decode_site(&mut self, state: &mut StackState) -> Result<(), Error> {
        if !self.dynamic_stack && state.pop().is_none() {
            if self.page_protocol() {
                self.i32_const(EVAL_ERROR_TYPE);
                self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
                self.emit_abort_to_sample();
            }
            return Ok(());
        }
        let word = self.alloc_local(ValType::I32);
        let is_dict = self.alloc_local(ValType::I32);
        self.local_get(SP);
        self.i32_const(4);
        self.body.push(Instruction::I32GeU);
        self.body.push(Instruction::If(BlockType::Empty));
        self.nesting += 1;
        self.load_bits_at_sp(4);
        self.local_set(word);
        self.pop_runtime_slots(1);
        self.local_get(word);
        self.i32_const(TAG_MASK as i32);
        self.body.push(Instruction::I32And);
        self.i32_const(TAG_BASE as i32);
        self.body.push(Instruction::I32Eq);
        self.local_get(word);
        self.i32_const(TAG_TYPE_SHIFT as i32);
        self.body.push(Instruction::I32ShrU);
        self.i32_const(TAG_TYPE_MASK as i32);
        self.body.push(Instruction::I32And);
        self.i32_const(TAG_DICT as i32);
        self.body.push(Instruction::I32Eq);
        self.body.push(Instruction::I32And);
        self.local_set(is_dict);
        self.local_get(is_dict);
        self.body.push(Instruction::If(BlockType::Empty));
        self.nesting += 1;
        self.emit_host_image_call(word)?;
        self.body.push(Instruction::Else);
        if self.page_protocol() {
            self.i32_const(EVAL_ERROR_TYPE);
            self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
            self.emit_abort_to_sample();
        }
        self.body.push(Instruction::End);
        self.nesting -= 1;
        self.body.push(Instruction::Else);
        if self.page_protocol() {
            self.i32_const(EVAL_ERROR_TYPE);
            self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
            self.emit_abort_to_sample();
        }
        self.body.push(Instruction::End);
        self.nesting -= 1;
        if self.dynamic_stack {
            state.clear();
        }
        self.dynamic_stack = true;
        Ok(())
    }

    fn emit_exec_word(&mut self, word: u32) {
        self.dynamic_dispatch = true;
        self.local_get(word);
        self.i32_const(TAG_MASK as i32);
        self.body.push(Instruction::I32And);
        self.i32_const(TAG_BASE as i32);
        self.body.push(Instruction::I32Eq);
        self.local_get(word);
        self.i32_const(TAG_TYPE_SHIFT as i32);
        self.body.push(Instruction::I32ShrU);
        self.i32_const(TAG_TYPE_MASK as i32);
        self.body.push(Instruction::I32And);
        self.i32_const(TAG_PROC as i32);
        self.body.push(Instruction::I32Eq);
        self.body.push(Instruction::I32And);
        self.body.push(Instruction::If(BlockType::Empty));
        self.nesting += 1;
        self.local_get(SCRATCH);
        self.local_get(SP);
        self.local_get(word);
        self.i32_const(PAYLOAD_MASK as i32);
        self.body.push(Instruction::I32And);
        self.emit_call_helper(Helper::CallProc);
        self.local_set(SP);
        self.emit_check_stop_and_error();
        self.body.push(Instruction::Else);
        self.local_get(word);
        self.i32_const(TAG_MASK as i32);
        self.body.push(Instruction::I32And);
        self.i32_const(TAG_BASE as i32);
        self.body.push(Instruction::I32Eq);
        self.local_get(word);
        self.i32_const(TAG_TYPE_SHIFT as i32);
        self.body.push(Instruction::I32ShrU);
        self.i32_const(TAG_TYPE_MASK as i32);
        self.body.push(Instruction::I32And);
        self.i32_const(TAG_NAME as i32);
        self.body.push(Instruction::I32Eq);
        self.body.push(Instruction::I32And);
        self.body.push(Instruction::If(BlockType::Empty));
        self.nesting += 1;
        let name_local = self.alloc_local(ValType::I32);
        self.local_get(word);
        self.i32_const(PAYLOAD_MASK as i32);
        self.body.push(Instruction::I32And);
        self.local_set(name_local);
        self.emit_exec_name_value(name_local);
        self.body.push(Instruction::Else);
        if self.page_protocol() {
            self.i32_const(EVAL_ERROR_TYPE);
            self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
            self.emit_abort_to_sample();
        }
        self.body.push(Instruction::End); // name branch
        self.nesting -= 1;
        self.body.push(Instruction::End); // procedure branch
        self.nesting -= 1;
    }

    fn emit_control_proc_word(&mut self, word: u32, helper: Helper) {
        self.dynamic_dispatch = true;
        self.local_get(word);
        self.i32_const(TAG_MASK as i32);
        self.body.push(Instruction::I32And);
        self.i32_const(TAG_BASE as i32);
        self.body.push(Instruction::I32Eq);
        self.local_get(word);
        self.i32_const(TAG_TYPE_SHIFT as i32);
        self.body.push(Instruction::I32ShrU);
        self.i32_const(TAG_TYPE_MASK as i32);
        self.body.push(Instruction::I32And);
        self.i32_const(TAG_PROC as i32);
        self.body.push(Instruction::I32Eq);
        self.body.push(Instruction::I32And);
        self.body.push(Instruction::If(BlockType::Empty));
        self.nesting += 1;
        self.local_get(SCRATCH);
        self.local_get(SP);
        self.local_get(word);
        self.i32_const(PAYLOAD_MASK as i32);
        self.body.push(Instruction::I32And);
        self.emit_call_helper(helper);
        self.local_set(SP);
        self.emit_check_stop_and_error();
        self.body.push(Instruction::Else);
        if self.page_protocol() {
            self.i32_const(EVAL_ERROR_TYPE);
            self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
            self.emit_abort_to_sample();
        }
        self.body.push(Instruction::End);
        self.nesting -= 1;
    }

    fn emit_runtime_loop(&mut self) {
        let word = self.alloc_local(ValType::I32);
        self.load_bits_at_sp(4);
        self.local_set(word);
        self.pop_runtime();
        self.emit_control_proc_word(word, Helper::LoopProc);
        self.dynamic_stack = true;
    }

    fn emit_loop_depth_enter(&mut self) -> u32 {
        let my_depth = self.alloc_local(ValType::I32);
        self.body.push(Instruction::GlobalGet(LOOP_DEPTH_GLOBAL));
        self.i32_const(1);
        self.body.push(Instruction::I32Add);
        self.local_set(my_depth);
        self.local_get(my_depth);
        self.body.push(Instruction::GlobalSet(LOOP_DEPTH_GLOBAL));
        my_depth
    }

    fn emit_loop_depth_decrement(&mut self) {
        self.body.push(Instruction::GlobalGet(LOOP_DEPTH_GLOBAL));
        self.i32_const(1);
        self.body.push(Instruction::I32Sub);
        self.body.push(Instruction::GlobalSet(LOOP_DEPTH_GLOBAL));
    }

    fn emit_loop_call_proc(&mut self, word: u32, my_depth: u32, loop_target: usize) {
        self.dynamic_dispatch = true;
        self.local_get(SCRATCH);
        self.local_get(SP);
        self.local_get(word);
        self.i32_const(PAYLOAD_MASK as i32);
        self.body.push(Instruction::I32And);
        self.emit_call_helper(Helper::CallProc);
        self.local_set(SP);
        for global in [STOP_SAMPLE_GLOBAL, RUNTIME_ERROR_GLOBAL] {
            self.body.push(Instruction::GlobalGet(global));
            self.i32_const(0);
            self.body.push(Instruction::I32Ne);
            self.body.push(Instruction::If(BlockType::Empty));
            self.nesting += 1;
            self.emit_loop_depth_decrement();
            self.emit_abort_to_sample();
            self.body.push(Instruction::End);
            self.nesting -= 1;
        }
        self.body.push(Instruction::GlobalGet(EXIT_TARGET_GLOBAL));
        self.i32_const(0);
        self.body.push(Instruction::I32Ne);
        self.body.push(Instruction::If(BlockType::Empty));
        self.nesting += 1;
        self.body.push(Instruction::GlobalGet(EXIT_TARGET_GLOBAL));
        self.local_get(my_depth);
        self.body.push(Instruction::I32Eq);
        self.body.push(Instruction::If(BlockType::Empty));
        self.nesting += 1;
        self.i32_const(0);
        self.body.push(Instruction::GlobalSet(EXIT_TARGET_GLOBAL));
        let depth = self.nesting.saturating_sub(loop_target) as u32;
        self.body.push(Instruction::Br(depth));
        self.body.push(Instruction::End);
        self.nesting -= 1;
        self.emit_loop_depth_decrement();
        self.emit_abort_to_sample();
        self.body.push(Instruction::End);
        self.nesting -= 1;
    }

    fn emit_runtime_forall(&mut self) {
        let word = self.alloc_local(ValType::I32);
        let coll = self.alloc_local(ValType::I32);
        let ctype = self.alloc_local(ValType::I32);
        let obj = self.alloc_local(ValType::I32);
        let len = self.alloc_local(ValType::I32);
        let idx = self.alloc_local(ValType::I32);
        let snap = self.alloc_local(ValType::I32);
        let out_index = self.alloc_local(ValType::I32);
        let entry = self.alloc_local(ValType::I32);
        let best = self.alloc_local(ValType::I32);
        let best_rank = self.alloc_local(ValType::I32);
        let last_rank = self.alloc_local(ValType::I32);
        let name_id = self.alloc_local(ValType::I32);
        let rank = self.alloc_local(ValType::I32);

        self.load_bits_at_sp(4);
        self.local_set(word);
        self.pop_runtime();
        self.load_bits_at_sp(4);
        self.local_set(coll);
        self.pop_runtime();
        self.dynamic_dispatch = true;

        // Procedure tag check.
        self.local_get(word);
        self.i32_const(TAG_MASK as i32);
        self.body.push(Instruction::I32And);
        self.i32_const(TAG_BASE as i32);
        self.body.push(Instruction::I32Eq);
        self.local_get(word);
        self.i32_const(TAG_TYPE_SHIFT as i32);
        self.body.push(Instruction::I32ShrU);
        self.i32_const(TAG_TYPE_MASK as i32);
        self.body.push(Instruction::I32And);
        self.i32_const(TAG_PROC as i32);
        self.body.push(Instruction::I32Eq);
        self.body.push(Instruction::I32And);
        self.body.push(Instruction::If(BlockType::Empty));
        self.nesting += 1;

        // Collection tag check / type extraction.
        self.local_get(coll);
        self.i32_const(TAG_MASK as i32);
        self.body.push(Instruction::I32And);
        self.i32_const(TAG_BASE as i32);
        self.body.push(Instruction::I32Eq);
        self.body.push(Instruction::If(BlockType::Empty));
        self.local_get(coll);
        self.i32_const(TAG_TYPE_SHIFT as i32);
        self.body.push(Instruction::I32ShrU);
        self.i32_const(TAG_TYPE_MASK as i32);
        self.body.push(Instruction::I32And);
        self.local_set(ctype);
        self.body.push(Instruction::Else);
        self.i32_const(0xff);
        self.local_set(ctype);
        self.body.push(Instruction::End);

        // Array: snapshot the element words, then iterate the snapshot.
        self.local_get(ctype);
        self.i32_const(TAG_ARRAY as i32);
        self.body.push(Instruction::I32Eq);
        self.body.push(Instruction::If(BlockType::Empty));
        self.nesting += 1;
        self.body.push(Instruction::GlobalGet(HEAP_GLOBAL));
        self.local_get(coll);
        self.i32_const(PAYLOAD_MASK as i32);
        self.body.push(Instruction::I32And);
        self.body.push(Instruction::I32Add);
        self.local_set(obj);
        self.local_get(obj);
        self.body.push(Instruction::I32Load(mem_arg_off(4)));
        self.local_set(len);
        self.local_get(len);
        self.emit_call_helper(Helper::Alloc);
        self.local_set(snap);
        self.i32_const(0);
        self.local_set(idx);
        self.body.push(Instruction::Block(BlockType::Empty));
        self.nesting += 1;
        self.body.push(Instruction::Loop(BlockType::Empty));
        self.nesting += 1;
        self.local_get(idx);
        self.local_get(len);
        self.body.push(Instruction::I32GeS);
        self.body.push(Instruction::BrIf(1));
        // dst = heap + snap + idx*4
        self.body.push(Instruction::GlobalGet(HEAP_GLOBAL));
        self.local_get(snap);
        self.body.push(Instruction::I32Add);
        self.local_get(idx);
        self.i32_const(4);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Add);
        // src = heap + obj + 8 + idx*4
        self.local_get(obj);
        self.i32_const(8);
        self.body.push(Instruction::I32Add);
        self.local_get(idx);
        self.i32_const(4);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::I32Load(mem_arg()));
        self.emit_call_helper(Helper::DeepSnapshot);
        self.body.push(Instruction::I32Store(mem_arg()));
        self.local_get(idx);
        self.i32_const(1);
        self.body.push(Instruction::I32Add);
        self.local_set(idx);
        self.body.push(Instruction::Br(0));
        self.body.push(Instruction::End);
        self.body.push(Instruction::End);
        self.nesting -= 2;
        self.i32_const(0);
        self.local_set(idx);
        let array_depth = self.emit_loop_depth_enter();
        self.body.push(Instruction::Block(BlockType::Empty));
        self.nesting += 1;
        let array_target = self.nesting;
        self.body.push(Instruction::Loop(BlockType::Empty));
        self.nesting += 1;
        self.local_get(idx);
        self.local_get(len);
        self.body.push(Instruction::I32GeS);
        self.body.push(Instruction::BrIf(1));
        self.local_get(SCRATCH);
        self.local_get(SP);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::GlobalGet(HEAP_GLOBAL));
        self.local_get(snap);
        self.body.push(Instruction::I32Add);
        self.local_get(idx);
        self.i32_const(4);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::I32Load(mem_arg()));
        self.body.push(Instruction::I32Store(mem_arg()));
        self.add_sp(4);
        self.local_get(idx);
        self.i32_const(1);
        self.body.push(Instruction::I32Add);
        self.local_set(idx);
        self.emit_loop_call_proc(word, array_depth, array_target);
        self.body.push(Instruction::Br(0));
        self.body.push(Instruction::End);
        self.body.push(Instruction::End);
        self.nesting -= 2;
        self.emit_loop_depth_decrement();
        self.body.push(Instruction::Else);

        // String: snapshot bytes, then emit numeric values from the snapshot.
        self.local_get(ctype);
        self.i32_const(TAG_STRING as i32);
        self.body.push(Instruction::I32Eq);
        self.body.push(Instruction::If(BlockType::Empty));
        self.nesting += 1;
        self.body.push(Instruction::GlobalGet(HEAP_GLOBAL));
        self.local_get(coll);
        self.i32_const(PAYLOAD_MASK as i32);
        self.body.push(Instruction::I32And);
        self.body.push(Instruction::I32Add);
        self.local_set(obj);
        self.local_get(obj);
        self.body.push(Instruction::I32Load(mem_arg_off(4)));
        self.local_set(len);
        self.local_get(len);
        self.emit_call_helper(Helper::Alloc);
        self.local_set(snap);
        self.i32_const(0);
        self.local_set(idx);
        self.body.push(Instruction::Block(BlockType::Empty));
        self.nesting += 1;
        self.body.push(Instruction::Loop(BlockType::Empty));
        self.nesting += 1;
        self.local_get(idx);
        self.local_get(len);
        self.body.push(Instruction::I32GeS);
        self.body.push(Instruction::BrIf(1));
        self.body.push(Instruction::GlobalGet(HEAP_GLOBAL));
        self.local_get(snap);
        self.body.push(Instruction::I32Add);
        self.local_get(idx);
        self.i32_const(4);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Add);
        self.local_get(obj);
        self.i32_const(8);
        self.body.push(Instruction::I32Add);
        self.local_get(idx);
        self.i32_const(4);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::I32Load(mem_arg()));
        self.emit_call_helper(Helper::DeepSnapshot);
        self.body.push(Instruction::I32Store(mem_arg()));
        self.local_get(idx);
        self.i32_const(1);
        self.body.push(Instruction::I32Add);
        self.local_set(idx);
        self.body.push(Instruction::Br(0));
        self.body.push(Instruction::End);
        self.body.push(Instruction::End);
        self.nesting -= 2;
        self.i32_const(0);
        self.local_set(idx);
        let string_depth = self.emit_loop_depth_enter();
        self.body.push(Instruction::Block(BlockType::Empty));
        self.nesting += 1;
        let string_target = self.nesting;
        self.body.push(Instruction::Loop(BlockType::Empty));
        self.nesting += 1;
        self.local_get(idx);
        self.local_get(len);
        self.body.push(Instruction::I32GeS);
        self.body.push(Instruction::BrIf(1));
        self.local_get(SCRATCH);
        self.local_get(SP);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::GlobalGet(HEAP_GLOBAL));
        self.local_get(snap);
        self.body.push(Instruction::I32Add);
        self.local_get(idx);
        self.i32_const(4);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::I32Load(mem_arg()));
        self.body.push(Instruction::F32ConvertI32U);
        self.body.push(Instruction::F32Store(mem_arg()));
        self.add_sp(4);
        self.local_get(idx);
        self.i32_const(1);
        self.body.push(Instruction::I32Add);
        self.local_set(idx);
        self.emit_loop_call_proc(word, string_depth, string_target);
        self.body.push(Instruction::Br(0));
        self.body.push(Instruction::End);
        self.body.push(Instruction::End);
        self.nesting -= 2;
        self.emit_loop_depth_decrement();
        self.body.push(Instruction::Else);

        // Dictionary: build a sorted key/value snapshot, then iterate it.
        self.local_get(ctype);
        self.i32_const(TAG_DICT as i32);
        self.body.push(Instruction::I32Eq);
        self.body.push(Instruction::If(BlockType::Empty));
        self.nesting += 1;
        self.body.push(Instruction::GlobalGet(HEAP_GLOBAL));
        self.local_get(coll);
        self.i32_const(PAYLOAD_MASK as i32);
        self.body.push(Instruction::I32And);
        self.body.push(Instruction::I32Add);
        self.local_set(obj);
        self.local_get(obj);
        self.body.push(Instruction::I32Load(mem_arg_off(4)));
        self.local_set(len);
        self.local_get(len);
        self.i32_const(2);
        self.body.push(Instruction::I32Mul);
        self.emit_call_helper(Helper::Alloc);
        self.local_set(snap);
        self.i32_const(0);
        self.local_set(out_index);
        self.i32_const(-1);
        self.local_set(last_rank);
        self.body.push(Instruction::Block(BlockType::Empty));
        self.nesting += 1;
        self.body.push(Instruction::Loop(BlockType::Empty));
        self.nesting += 1;
        self.i32_const(0);
        self.local_set(best);
        self.i32_const(0x7fff_ffff);
        self.local_set(best_rank);
        self.local_get(obj);
        self.body.push(Instruction::I32Load(mem_arg_off(8)));
        self.local_set(entry);
        self.body.push(Instruction::Block(BlockType::Empty));
        self.nesting += 1;
        self.body.push(Instruction::Loop(BlockType::Empty));
        self.nesting += 1;
        self.local_get(entry);
        self.i32_const(0);
        self.body.push(Instruction::I32Eq);
        self.body.push(Instruction::BrIf(1));
        self.body.push(Instruction::GlobalGet(HEAP_GLOBAL));
        self.local_get(entry);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::I32Load(mem_arg_off(4)));
        self.local_set(name_id);
        self.body.push(Instruction::GlobalGet(HEAP_GLOBAL));
        self.i32_const(NAME_RANK_TABLE as i32);
        self.body.push(Instruction::I32Add);
        self.local_get(name_id);
        self.i32_const(4);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::I32Load(mem_arg()));
        self.local_set(rank);
        self.local_get(rank);
        self.local_get(last_rank);
        self.body.push(Instruction::I32GtS);
        self.local_get(rank);
        self.local_get(best_rank);
        self.body.push(Instruction::I32LtS);
        self.body.push(Instruction::I32And);
        self.body.push(Instruction::If(BlockType::Empty));
        self.local_get(entry);
        self.local_set(best);
        self.local_get(rank);
        self.local_set(best_rank);
        self.body.push(Instruction::End);
        self.body.push(Instruction::GlobalGet(HEAP_GLOBAL));
        self.local_get(entry);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::I32Load(mem_arg()));
        self.local_set(entry);
        self.body.push(Instruction::Br(0));
        self.body.push(Instruction::End);
        self.body.push(Instruction::End);
        self.nesting -= 2;
        self.local_get(best);
        self.i32_const(0);
        self.body.push(Instruction::I32Eq);
        self.body.push(Instruction::BrIf(1));
        self.local_get(best_rank);
        self.local_set(last_rank);
        // snapshot key (name word)
        self.body.push(Instruction::GlobalGet(HEAP_GLOBAL));
        self.local_get(snap);
        self.body.push(Instruction::I32Add);
        self.local_get(out_index);
        self.i32_const(8);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::GlobalGet(HEAP_GLOBAL));
        self.local_get(best);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::I32Load(mem_arg_off(4)));
        self.i32_const(TAG_NAME_BASE as i32);
        self.body.push(Instruction::I32Or);
        self.body.push(Instruction::I32Store(mem_arg()));
        // snapshot value
        self.body.push(Instruction::GlobalGet(HEAP_GLOBAL));
        self.local_get(snap);
        self.body.push(Instruction::I32Add);
        self.local_get(out_index);
        self.i32_const(8);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::GlobalGet(HEAP_GLOBAL));
        self.local_get(best);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::I32Load(mem_arg_off(8)));
        self.emit_call_helper(Helper::DeepSnapshot);
        self.body.push(Instruction::I32Store(mem_arg_off(4)));
        self.local_get(out_index);
        self.i32_const(1);
        self.body.push(Instruction::I32Add);
        self.local_set(out_index);
        self.body.push(Instruction::Br(0));
        self.body.push(Instruction::End);
        self.body.push(Instruction::End);
        self.nesting -= 2;
        self.i32_const(0);
        self.local_set(idx);
        let dict_depth = self.emit_loop_depth_enter();
        self.body.push(Instruction::Block(BlockType::Empty));
        self.nesting += 1;
        let dict_target = self.nesting;
        self.body.push(Instruction::Loop(BlockType::Empty));
        self.nesting += 1;
        self.local_get(idx);
        self.local_get(out_index);
        self.body.push(Instruction::I32GeS);
        self.body.push(Instruction::BrIf(1));
        // key
        self.local_get(SCRATCH);
        self.local_get(SP);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::GlobalGet(HEAP_GLOBAL));
        self.local_get(snap);
        self.body.push(Instruction::I32Add);
        self.local_get(idx);
        self.i32_const(8);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::I32Load(mem_arg()));
        self.body.push(Instruction::I32Store(mem_arg()));
        self.add_sp(4);
        // value
        self.local_get(SCRATCH);
        self.local_get(SP);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::GlobalGet(HEAP_GLOBAL));
        self.local_get(snap);
        self.body.push(Instruction::I32Add);
        self.local_get(idx);
        self.i32_const(8);
        self.body.push(Instruction::I32Mul);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::I32Load(mem_arg_off(4)));
        self.body.push(Instruction::I32Store(mem_arg()));
        self.add_sp(4);
        self.local_get(idx);
        self.i32_const(1);
        self.body.push(Instruction::I32Add);
        self.local_set(idx);
        self.emit_loop_call_proc(word, dict_depth, dict_target);
        self.body.push(Instruction::Br(0));
        self.body.push(Instruction::End);
        self.body.push(Instruction::End);
        self.nesting -= 2;
        self.emit_loop_depth_decrement();
        self.body.push(Instruction::Else);
        if self.page_protocol() {
            self.i32_const(EVAL_ERROR_TYPE);
            self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
            self.emit_abort_to_sample();
        }
        self.body.push(Instruction::End); // dictionary branch
        self.nesting -= 1;
        self.body.push(Instruction::End); // string branch
        self.nesting -= 1;
        self.body.push(Instruction::End); // array branch
        self.nesting -= 1;
        self.body.push(Instruction::Else); // procedure tag branch
        if self.page_protocol() {
            self.i32_const(EVAL_ERROR_TYPE);
            self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
            self.emit_abort_to_sample();
        }
        self.body.push(Instruction::End);
        self.nesting -= 1;
        self.dynamic_stack = true;
    }

    fn emit_runtime_stopped(&mut self) {
        let word = self.alloc_local(ValType::I32);
        self.load_bits_at_sp(4);
        self.local_set(word);
        self.pop_runtime();
        self.dynamic_dispatch = true;
        self.local_get(word);
        self.i32_const(TAG_MASK as i32);
        self.body.push(Instruction::I32And);
        self.i32_const(TAG_BASE as i32);
        self.body.push(Instruction::I32Eq);
        self.local_get(word);
        self.i32_const(TAG_TYPE_SHIFT as i32);
        self.body.push(Instruction::I32ShrU);
        self.i32_const(TAG_TYPE_MASK as i32);
        self.body.push(Instruction::I32And);
        self.i32_const(TAG_PROC as i32);
        self.body.push(Instruction::I32Eq);
        self.body.push(Instruction::I32And);
        self.body.push(Instruction::If(BlockType::Empty));
        self.nesting += 1;
        self.local_get(SCRATCH);
        self.local_get(SP);
        self.local_get(word);
        self.i32_const(PAYLOAD_MASK as i32);
        self.body.push(Instruction::I32And);
        self.emit_call_helper(Helper::CallProc);
        self.local_set(SP);
        for global in [STOP_SAMPLE_GLOBAL, EXIT_TARGET_GLOBAL] {
            self.body.push(Instruction::GlobalGet(global));
            self.i32_const(0);
            self.body.push(Instruction::I32Ne);
            self.body.push(Instruction::If(BlockType::Empty));
            self.emit_abort_to_sample();
            self.body.push(Instruction::End);
        }
        self.body.push(Instruction::GlobalGet(RUNTIME_ERROR_GLOBAL));
        self.i32_const(0);
        self.body.push(Instruction::I32Ne);
        self.body
            .push(Instruction::If(BlockType::Result(ValType::I32)));
        self.i32_const(0);
        self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
        self.i32_const(BOOL_TRUE_WORD as i32);
        self.body.push(Instruction::Else);
        self.i32_const(BOOL_FALSE_WORD as i32);
        self.body.push(Instruction::End);
        self.store_i32_word_at_sp(0);
        self.add_sp(4);
        self.body.push(Instruction::Else);
        if self.page_protocol() {
            self.i32_const(EVAL_ERROR_TYPE);
            self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
            self.emit_abort_to_sample();
        } else {
            self.push_bool_word(false);
        }
        self.body.push(Instruction::End);
        self.nesting -= 1;
        self.dynamic_stack = true;
    }

    fn emit_runtime_for(&mut self) {
        let word = self.alloc_local(ValType::I32);
        let current = self.alloc_local(ValType::F32);
        let step = self.alloc_local(ValType::F32);
        let limit = self.alloc_local(ValType::F32);
        self.load_bits_at_sp(4);
        self.local_set(word);
        self.pop_runtime();
        self.load_number_at_sp(4);
        self.local_set(limit);
        self.pop_runtime();
        self.load_number_at_sp(4);
        self.local_set(step);
        self.pop_runtime();
        self.load_number_at_sp(4);
        self.local_set(current);
        self.pop_runtime();
        self.local_get(word);
        self.i32_const(TAG_MASK as i32);
        self.body.push(Instruction::I32And);
        self.i32_const(TAG_BASE as i32);
        self.body.push(Instruction::I32Eq);
        self.local_get(word);
        self.i32_const(TAG_TYPE_SHIFT as i32);
        self.body.push(Instruction::I32ShrU);
        self.i32_const(TAG_TYPE_MASK as i32);
        self.body.push(Instruction::I32And);
        self.i32_const(TAG_PROC as i32);
        self.body.push(Instruction::I32Eq);
        self.body.push(Instruction::I32And);
        self.body.push(Instruction::If(BlockType::Empty));
        self.nesting += 1;
        let for_depth = self.emit_loop_depth_enter();
        self.body.push(Instruction::Block(BlockType::Empty));
        self.nesting += 1;
        let for_target = self.nesting;
        self.body.push(Instruction::Loop(BlockType::Empty));
        self.nesting += 1;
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
        self.emit_loop_call_proc(word, for_depth, for_target);
        self.body.push(Instruction::Br(0));
        self.body.push(Instruction::End);
        self.body.push(Instruction::End);
        self.nesting -= 2;
        self.emit_loop_depth_decrement();
        self.body.push(Instruction::Else);
        if self.page_protocol() {
            self.i32_const(EVAL_ERROR_TYPE);
            self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
            self.emit_abort_to_sample();
        }
        self.body.push(Instruction::End);
        self.nesting -= 1;
        self.dynamic_stack = true;
    }

    fn emit_integer_validation(&mut self, raw: u32, allow_negative: bool) {
        if !self.page_protocol() {
            return;
        }
        self.local_get(raw);
        self.local_get(raw);
        self.body.push(Instruction::F32Trunc);
        self.body.push(Instruction::F32Eq);
        self.local_get(raw);
        self.f32_const(if allow_negative {
            -2_147_483_648.0
        } else {
            0.0
        });
        self.body.push(Instruction::F32Ge);
        self.body.push(Instruction::I32And);
        self.local_get(raw);
        self.f32_const(2_147_483_647.0);
        self.body.push(Instruction::F32Le);
        self.body.push(Instruction::I32And);
        self.body.push(Instruction::I32Eqz);
        self.emit_abort_if(EVAL_ERROR_RANGE);
    }

    fn emit_repeat_count_validation(&mut self, raw: u32) {
        self.emit_integer_validation(raw, false);
    }

    fn emit_abort_if(&mut self, code: i32) {
        self.body.push(Instruction::If(BlockType::Empty));
        self.nesting += 1;
        self.i32_const(code);
        self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
        self.emit_abort_to_sample();
        self.body.push(Instruction::End);
        self.nesting -= 1;
    }

    fn emit_postscript_divisor_check(&mut self) {
        if !self.page_protocol() {
            return;
        }
        self.load_number_at_sp(4);
        self.f32_const(0.0);
        self.body.push(Instruction::F32Eq);
        self.emit_abort_if(EVAL_ERROR_RANGE);
    }

    fn emit_postscript_integer_operand_check(&mut self) {
        if !self.page_protocol() {
            return;
        }
        // (a != trunc(a)) || (b != trunc(b)) -> TypeMismatch
        self.load_number_at_sp(8);
        self.body.push(Instruction::F32Trunc);
        self.load_number_at_sp(8);
        self.body.push(Instruction::F32Ne);
        self.load_number_at_sp(4);
        self.body.push(Instruction::F32Trunc);
        self.load_number_at_sp(4);
        self.body.push(Instruction::F32Ne);
        self.body.push(Instruction::I32Or);
        self.emit_abort_if(EVAL_ERROR_TYPE);
    }

    fn emit_dynamic_repeat(&mut self) {
        let word = self.alloc_local(ValType::I32);
        let counter = self.alloc_local(ValType::I32);
        let raw = self.alloc_local(ValType::F32);
        self.load_bits_at_sp(4);
        self.local_set(word);
        self.pop_runtime();
        self.load_number_at_sp(4);
        self.local_set(raw);
        self.pop_runtime();
        self.emit_repeat_count_validation(raw);
        self.local_get(raw);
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
        let loop_depth = self.emit_loop_depth_enter();
        self.body.push(Instruction::Block(BlockType::Empty));
        self.nesting += 1;
        let target = self.nesting;
        self.body.push(Instruction::Loop(BlockType::Empty));
        self.nesting += 1;
        self.loop_targets.push(target);
        self.loop_depths.push(loop_depth);
        self.local_get(counter);
        self.i32_const(0);
        self.body.push(Instruction::I32LeS);
        self.body.push(Instruction::BrIf(1));
        self.emit_call_proc_word(word);
        self.local_get(counter);
        self.i32_const(1);
        self.body.push(Instruction::I32Sub);
        self.local_set(counter);
        self.body.push(Instruction::Br(0));
        self.body.push(Instruction::End);
        self.body.push(Instruction::End);
        self.nesting -= 2;
        self.loop_targets.pop();
        self.loop_depths.pop();
        self.emit_loop_depth_decrement();
        self.dynamic_stack = true;
    }

    fn emit_runtime_exec(&mut self) {
        let word = self.alloc_local(ValType::I32);
        self.load_bits_at_sp(4);
        self.local_set(word);
        self.pop_runtime();
        self.emit_exec_word(word);
    }

    fn emit_dynamic_if(&mut self) {
        let word = self.alloc_local(ValType::I32);
        self.load_bits_at_sp(4);
        self.local_set(word);
        self.pop_runtime();
        self.load_number_at_sp(4);
        self.f32_const(0.0);
        self.body.push(Instruction::F32Ne);
        self.pop_runtime();
        self.body.push(Instruction::If(BlockType::Empty));
        self.nesting += 1;
        self.emit_call_proc_word(word);
        self.body.push(Instruction::End);
        self.nesting -= 1;
    }

    fn emit_runtime_bind(&mut self) {
        let word = self.alloc_local(ValType::I32);
        self.local_get(SP);
        self.i32_const(4);
        self.body.push(Instruction::I32GeU);
        self.body.push(Instruction::If(BlockType::Empty));
        self.load_bits_at_sp(4);
        self.local_set(word);
        self.local_get(word);
        self.i32_const(TAG_MASK as i32);
        self.body.push(Instruction::I32And);
        self.i32_const(TAG_BASE as i32);
        self.body.push(Instruction::I32Eq);
        self.local_get(word);
        self.i32_const(TAG_TYPE_SHIFT as i32);
        self.body.push(Instruction::I32ShrU);
        self.i32_const(TAG_TYPE_MASK as i32);
        self.body.push(Instruction::I32And);
        self.i32_const(TAG_PROC as i32);
        self.body.push(Instruction::I32Eq);
        self.body.push(Instruction::I32And);
        self.body.push(Instruction::I32Eqz);
        self.body.push(Instruction::If(BlockType::Empty));
        self.pop_runtime();
        self.body.push(Instruction::End);
        self.body.push(Instruction::End);
    }

    fn emit_dynamic_ifelse(&mut self) {
        let alternate = self.alloc_local(ValType::I32);
        let consequent = self.alloc_local(ValType::I32);
        self.load_bits_at_sp(4);
        self.local_set(alternate);
        self.pop_runtime();
        self.load_bits_at_sp(4);
        self.local_set(consequent);
        self.pop_runtime();
        self.load_number_at_sp(4);
        self.f32_const(0.0);
        self.body.push(Instruction::F32Ne);
        self.pop_runtime();
        self.body.push(Instruction::If(BlockType::Empty));
        self.nesting += 1;
        self.emit_call_proc_word(consequent);
        self.body.push(Instruction::Else);
        self.emit_call_proc_word(alternate);
        self.body.push(Instruction::End);
        self.nesting -= 1;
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
        self.load_number_at_sp(4);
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
        self.emit_paint_color_commands(fill, COLOR_SPACE_GRAY, &[TMP_F32]);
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
            self.load_number_at_sp(((3 - index) * 4) as u32);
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
        for (register, local) in registers.into_iter().zip(locals.iter().copied()) {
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
        self.emit_paint_color_commands(fill, COLOR_SPACE_RGB, &locals);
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
            self.load_number_at_sp(((4 - index) * 4) as u32);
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
        for (register, local) in registers.into_iter().zip(locals.iter().copied()) {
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
        self.emit_paint_color_commands(fill, COLOR_SPACE_CMYK, &locals);
        Ok(())
    }

    fn emit_paint_color_commands(&mut self, fill: bool, space: f32, components: &[u32]) {
        if !self.page_protocol() {
            return;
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
        self.emit_command(space_op, &[CommandArg::Const(space)]);
        let mut args = Vec::with_capacity(5);
        args.push(CommandArg::Const(space));
        for local in components {
            args.push(CommandArg::Local(*local));
        }
        while args.len() < 5 {
            args.push(CommandArg::Const(0.0));
        }
        self.emit_command(color_op, &args);
    }

    fn clamp_unit_f32(&mut self) {
        self.f32_const(0.0);
        self.body.push(Instruction::F32Max);
        self.f32_const(1.0);
        self.body.push(Instruction::F32Min);
    }

    fn emit_nonnegative_id_f32(&mut self) {
        self.f32_const(0.0);
        self.body.push(Instruction::F32Max);
        self.body.push(Instruction::F32Trunc);
        self.body.push(Instruction::I32TruncSatF32U);
        self.body.push(Instruction::F32ConvertI32U);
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

    fn emit_load_host_local(&mut self, register: HostRegister) -> u32 {
        let offset = STATE_HOST_OFFSET + register.index() as u32 * 4;
        self.emit_state_addr(offset);
        self.body.push(Instruction::F32Load(mem_arg()));
        let local = self.alloc_local(ValType::F32);
        self.local_set(local);
        local
    }

    fn emit_mark_text_present(&mut self, mask: u32) {
        self.emit_state_addr(STATE_TEXT_PRESENCE_OFFSET);
        self.emit_state_addr(STATE_TEXT_PRESENCE_OFFSET);
        self.body.push(Instruction::I32Load(mem_arg()));
        self.i32_const(mask as i32);
        self.body.push(Instruction::I32Or);
        self.body.push(Instruction::I32Store(mem_arg()));
    }

    fn emit_command_from_locals(&mut self, opcode: HostCommandOpcode, locals: &[u32]) {
        let args: Vec<CommandArg> = locals.iter().copied().map(CommandArg::Local).collect();
        self.emit_command(opcode, &args);
    }

    fn emit_command(&mut self, opcode: HostCommandOpcode, args: &[CommandArg]) {
        debug_assert!(args.len() <= 8);
        self.command_sites = self.command_sites.saturating_add(1);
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
        self.i32_const((opcode as u32 | (args.len() as u32) << 16) as i32);
        self.body.push(Instruction::I32Store(mem_arg()));
        for (index, arg) in args.iter().enumerate() {
            self.local_get(base);
            self.i32_const(4 + index as i32 * 4);
            self.body.push(Instruction::I32Add);
            match arg {
                CommandArg::Const(value) => self.f32_const(*value),
                CommandArg::Local(local) => self.local_get(*local),
            }
            self.body.push(Instruction::F32Store(mem_arg()));
        }
        for index in args.len()..8 {
            self.local_get(base);
            self.i32_const(4 + index as i32 * 4);
            self.body.push(Instruction::I32Add);
            self.f32_const(0.0);
            self.body.push(Instruction::F32Store(mem_arg()));
        }
        self.emit_state_addr(STATE_COMMAND_COUNT_OFFSET);
        self.local_get(count);
        self.i32_const(1);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::I32Store(mem_arg()));
        self.body.push(Instruction::Else);
        self.i32_const(EVAL_ERROR_COMMAND_QUEUE);
        self.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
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
        if self.page_protocol() {
            self.emit_command(HostCommandOpcode::SaveState, &[]);
        }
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
        if self.page_protocol() {
            self.emit_command(HostCommandOpcode::RestoreState, &[]);
        }
        self.body.push(Instruction::End);
    }

    fn emit_page_count(&mut self) -> u32 {
        let page = self.alloc_local(ValType::F32);
        self.emit_state_addr(STATE_PAGE_COUNT_OFFSET);
        self.emit_state_addr(STATE_PAGE_COUNT_OFFSET);
        self.body.push(Instruction::I32Load(mem_arg()));
        self.i32_const(1);
        self.body.push(Instruction::I32Add);
        self.body.push(Instruction::I32Store(mem_arg()));
        self.emit_state_addr(STATE_PAGE_COUNT_OFFSET);
        self.body.push(Instruction::I32Load(mem_arg()));
        self.body.push(Instruction::F32ConvertI32S);
        self.local_set(page);
        page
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
        let raw = self.alloc_local(ValType::F32);
        self.load_number_at_sp(4);
        self.local_set(raw);
        self.emit_repeat_count_validation(raw);
        self.local_get(raw);
        self.body.push(Instruction::I32TruncSatF32S);
        self.local_set(count);
        self.pop_runtime();
        self.local_get(SP);
        self.i32_const(2);
        self.body.push(Instruction::I32ShrU);
        self.local_set(avail);
        if self.page_protocol() {
            self.local_get(count);
            self.local_get(avail);
            self.body.push(Instruction::I32GtS);
            self.emit_abort_if(EVAL_ERROR_RANGE);
        }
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
        let raw = self.alloc_local(ValType::F32);
        self.load_number_at_sp(4);
        self.local_set(raw);
        self.emit_repeat_count_validation(raw);
        self.local_get(raw);
        self.body.push(Instruction::I32TruncSatF32S);
        self.local_set(index);
        self.pop_runtime();
        self.local_get(SP);
        self.i32_const(2);
        self.body.push(Instruction::I32ShrU);
        self.local_set(avail);
        if self.page_protocol() {
            self.local_get(index);
            self.local_get(avail);
            self.body.push(Instruction::I32GeS);
            self.emit_abort_if(EVAL_ERROR_RANGE);
        }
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
        let raw_shift = self.alloc_local(ValType::F32);
        let raw_count = self.alloc_local(ValType::F32);
        self.load_number_at_sp(4);
        self.local_set(raw_shift);
        self.emit_integer_validation(raw_shift, true);
        self.load_number_at_sp(8);
        self.local_set(raw_count);
        self.emit_repeat_count_validation(raw_count);
        self.local_get(raw_shift);
        self.body.push(Instruction::I32TruncSatF32S);
        self.local_set(shift_local);
        self.local_get(raw_count);
        self.body.push(Instruction::I32TruncSatF32S);
        self.local_set(count_local);
        self.pop_runtime();
        self.pop_runtime();
        self.local_get(SP);
        self.i32_const(2);
        self.body.push(Instruction::I32ShrU);
        self.local_set(avail_local);
        if self.page_protocol() {
            self.local_get(count_local);
            self.local_get(avail_local);
            self.body.push(Instruction::I32GtS);
            self.emit_abort_if(EVAL_ERROR_RANGE);
        }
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
        self.load_number_at_sp(4);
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
            .filter(Slot::is_number_like)
            .map(|_| ())
            .ok_or_else(|| self.underflow(operator))
    }

    fn pop_number_slot(
        &mut self,
        state: &mut StackState,
        operator: &str,
    ) -> Result<Option<f32>, Error> {
        if self.dynamic_stack {
            return Ok(None);
        }
        state
            .pop()
            .ok_or_else(|| self.underflow(operator))
            .and_then(|slot| match slot {
                Slot::Number(value) => Ok(value),
                Slot::Bool(value) => Ok(value.map(|flag| if flag { 1.0 } else { 0.0 })),
                _ => Err(self.underflow(operator)),
            })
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
        if require_number && !slot.is_number_like() {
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

    fn push_bool_word(&mut self, value: bool) {
        let word = if value {
            BOOL_TRUE_WORD
        } else {
            BOOL_FALSE_WORD
        };
        self.push_word(word as i32);
    }

    fn i32_condition_to_bool_word(&mut self) {
        self.local_set(AVAIL);
        self.i32_const(BOOL_TRUE_WORD as i32);
        self.i32_const(BOOL_FALSE_WORD as i32);
        self.local_get(AVAIL);
        self.body.push(Instruction::Select);
    }

    fn store_i32_word_at_sp(&mut self, offset_from_sp: u32) {
        self.body.push(Instruction::F32ReinterpretI32);
        self.store_at_sp(offset_from_sp);
    }

    fn load_number_at_sp(&mut self, offset_from_sp: u32) {
        self.load_bits_at_sp(offset_from_sp);
        self.emit_call_helper(Helper::UnboxNumber);
        self.body.push(Instruction::F32ReinterpretI32);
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
        self.load_number_at_sp(8);
        self.load_number_at_sp(4);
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
        self.load_number_at_sp(4);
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
        // PostScript/Ghostscript round is floor(x + 0.5): half ties go toward
        // positive infinity (-2.5 -> -2).  For |x| >= 2^23 every f32 is
        // already an integer, so adding 0.5 can round to the wrong neighbour;
        // return x unchanged in that range.
        self.load_number_at_sp(4);
        self.body.push(Instruction::F32Abs);
        self.f32_const(8_388_608.0);
        self.body.push(Instruction::F32Ge);
        self.body
            .push(Instruction::If(BlockType::Result(ValType::F32)));
        self.load_number_at_sp(4);
        self.body.push(Instruction::Else);
        self.load_number_at_sp(4);
        self.f32_const(0.5);
        self.body.push(Instruction::F32Add);
        self.body.push(Instruction::F32Floor);
        self.body.push(Instruction::End);
        self.store_at_sp(4);
    }

    fn unary_math(&mut self, operator: &str) {
        self.load_number_at_sp(4);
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
        self.load_number_at_sp(8);
        self.load_number_at_sp(4);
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
        self.load_number_at_sp(8);
        self.load_number_at_sp(4);
        match operator {
            "eq" => self.body.push(Instruction::F32Eq),
            "ne" => self.body.push(Instruction::F32Ne),
            "gt" => self.body.push(Instruction::F32Gt),
            "ge" => self.body.push(Instruction::F32Ge),
            "lt" => self.body.push(Instruction::F32Lt),
            "le" => self.body.push(Instruction::F32Le),
            _ => unreachable!(),
        }
        self.i32_condition_to_bool_word();
        self.store_i32_word_at_sp(8);
        self.pop_runtime();
    }

    fn bitwise(&mut self, operator: &str) {
        self.load_number_at_sp(8);
        self.body.push(Instruction::I32TruncSatF32S);
        self.local_set(AVAIL);
        self.load_number_at_sp(4);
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
        if self.mode == VmMode::Type4 {
            self.i32_condition_to_bool_word();
            self.store_i32_word_at_sp(8);
        } else {
            self.body.push(Instruction::F32ConvertI32U);
            self.store_at_sp(8);
        }
        self.pop_runtime();
    }

    fn i32_not(&mut self) {
        // not: (value as i32) == 0 ? 1 : 0
        self.load_number_at_sp(4);
        self.body.push(Instruction::I32TruncSatF32S);
        self.body.push(Instruction::I32Eqz);
        if self.mode == VmMode::Type4 {
            self.i32_condition_to_bool_word();
            self.store_i32_word_at_sp(4);
        } else {
            self.body.push(Instruction::F32ConvertI32U);
            self.store_at_sp(4);
        }
    }

    fn call_unary_import(&mut self, function: u32) {
        self.body.push(Instruction::Call(function));
    }

    fn call_binary_import(&mut self, function: u32) {
        self.load_number_at_sp(8);
        self.load_number_at_sp(4);
        self.body.push(Instruction::Call(function));
        self.store_at_sp(8);
        self.pop_runtime();
    }
}

#[derive(Clone, Copy)]
#[repr(u32)]
enum Helper {
    Alloc,
    NewDict,
    NewArray,
    NewString,
    DictFind,
    DictUpsert,
    DictDelete,
    DictSet,
    DictRemove,
    DictGet,
    DictLen,
    DictMaxlength,
    NewDictCapacity,
    UndoPush,
    UndoApply,
    Get,
    Put,
    Length,
    PushDict,
    PopDict,
    CountDict,
    ClearDict,
    CurrentDict,
    Where,
    Load,
    Store,
    Def,
    Save,
    Restore,
    Reset,
    RightArray,
    RightDict,
    SetDash,
    SelectOutputs,
    LoopProc,
    ExecName,
    DeepSnapshot,
    FontInfo,
    FontWidth,
    FontOriginX,
    FontOriginY,
    Show,
    ShowImage,
    SetFont,
    ExecDynamicName,
    BlendMode,
    ImageHash,
    UnboxNumber,
    StringPrefix,
    CallProc,
}

impl Helper {
    fn index(self) -> u32 {
        8 + self as u32
    }
    fn ty(self) -> u32 {
        match self {
            Self::Alloc
            | Self::NewArray
            | Self::NewString
            | Self::DictLen
            | Self::DictMaxlength
            | Self::NewDictCapacity
            | Self::Length
            | Self::Where
            | Self::Load
            | Self::Restore
            | Self::DeepSnapshot
            | Self::FontInfo
            | Self::UnboxNumber => 3,
            Self::NewDict | Self::CountDict | Self::CurrentDict | Self::Save => 4,
            Self::DictFind
            | Self::DictDelete
            | Self::DictRemove
            | Self::DictGet
            | Self::Get
            | Self::Store
            | Self::Def
            | Self::RightArray
            | Self::RightDict
            | Self::ImageHash
            | Self::StringPrefix => 5,
            Self::DictSet
            | Self::CallProc
            | Self::LoopProc
            | Self::ExecName
            | Self::Show
            | Self::ShowImage
            | Self::SetFont
            | Self::ExecDynamicName
            | Self::BlendMode => 6,
            Self::UndoPush => 7,
            Self::UndoApply | Self::PushDict => 8,
            Self::DictUpsert | Self::Put => 9,
            Self::PopDict | Self::ClearDict | Self::Reset => 10,
            Self::SetDash | Self::SelectOutputs => 11,
            Self::FontWidth | Self::FontOriginX | Self::FontOriginY => 12,
        }
    }
    fn returns_i32(self) -> bool {
        !matches!(
            self,
            Self::DictUpsert
                | Self::UndoPush
                | Self::UndoApply
                | Self::Put
                | Self::PushDict
                | Self::PopDict
                | Self::ClearDict
                | Self::Reset
                | Self::SetDash
                | Self::SelectOutputs
        )
    }
}

fn mem_arg_off(offset: u32) -> MemArg {
    MemArg {
        offset: offset as u64,
        align: 2,
        target: MemArgTarget::Memory(0),
        ordering: None,
    }
}

struct Hb {
    nparams: u32,
    locals: Vec<ValType>,
    body: Vec<Instruction<'static>>,
}

impl Hb {
    fn new(nparams: u32) -> Self {
        Self {
            nparams,
            locals: Vec::new(),
            body: Vec::new(),
        }
    }
    fn local(&mut self, ty: ValType) -> u32 {
        let index = self.nparams + self.locals.len() as u32;
        self.locals.push(ty);
        index
    }
    fn get(&mut self, l: u32) {
        self.body.push(Instruction::LocalGet(l));
    }
    fn set(&mut self, l: u32) {
        self.body.push(Instruction::LocalSet(l));
    }
    fn i32c(&mut self, v: i32) {
        self.body.push(Instruction::I32Const(v));
    }
    fn load(&mut self, offset: u32) {
        self.body.push(Instruction::I32Load(mem_arg_off(offset)));
    }
    fn store(&mut self, offset: u32) {
        self.body.push(Instruction::I32Store(mem_arg_off(offset)));
    }
    fn f32_load(&mut self, offset: u32) {
        self.body.push(Instruction::F32Load(mem_arg_off(offset)));
    }
    fn f32c(&mut self, value: f32) {
        self.body.push(Instruction::F32Const(Ieee32::from(value)));
    }
    fn f32_bits(&mut self, bits: u32) {
        self.body.push(Instruction::F32Const(Ieee32::new(bits)));
    }
    fn f32_store(&mut self, offset: u32) {
        self.body.push(Instruction::F32Store(mem_arg_off(offset)));
    }
    fn f32_gt(&mut self) {
        self.body.push(Instruction::F32Gt);
    }
    fn add(&mut self) {
        self.body.push(Instruction::I32Add);
    }
    fn sub(&mut self) {
        self.body.push(Instruction::I32Sub);
    }
    fn mul(&mut self) {
        self.body.push(Instruction::I32Mul);
    }
    fn and(&mut self) {
        self.body.push(Instruction::I32And);
    }
    fn or(&mut self) {
        self.body.push(Instruction::I32Or);
    }
    fn eq(&mut self) {
        self.body.push(Instruction::I32Eq);
    }
    fn ne(&mut self) {
        self.body.push(Instruction::I32Ne);
    }
    fn lt_s(&mut self) {
        self.body.push(Instruction::I32LtS);
    }
    fn lt_u(&mut self) {
        self.body.push(Instruction::I32LtU);
    }
    fn ge_u(&mut self) {
        self.body.push(Instruction::I32GeU);
    }
    fn gt_u(&mut self) {
        self.body.push(Instruction::I32GtU);
    }
    fn global_get(&mut self, index: u32) {
        self.body.push(Instruction::GlobalGet(index));
    }
    fn ge_s(&mut self) {
        self.body.push(Instruction::I32GeS);
    }
    fn gt_s(&mut self) {
        self.body.push(Instruction::I32GtS);
    }
    fn le_u(&mut self) {
        self.body.push(Instruction::I32LeU);
    }
    fn le_s(&mut self) {
        self.body.push(Instruction::I32LeS);
    }
    fn shr_u(&mut self) {
        self.body.push(Instruction::I32ShrU);
    }
    fn shl(&mut self) {
        self.body.push(Instruction::I32Shl);
    }
    fn eqz(&mut self) {
        self.body.push(Instruction::I32Eqz);
    }
    fn block(&mut self) {
        self.body.push(Instruction::Block(BlockType::Empty));
    }
    fn loop_(&mut self) {
        self.body.push(Instruction::Loop(BlockType::Empty));
    }
    fn if_empty(&mut self) {
        self.body.push(Instruction::If(BlockType::Empty));
    }
    fn else_(&mut self) {
        self.body.push(Instruction::Else);
    }
    fn end(&mut self) {
        self.body.push(Instruction::End);
    }
    fn br(&mut self, depth: u32) {
        self.body.push(Instruction::Br(depth));
    }
    fn br_if(&mut self, depth: u32) {
        self.body.push(Instruction::BrIf(depth));
    }
    fn return_(&mut self) {
        self.body.push(Instruction::Return);
    }
    fn unreachable(&mut self) {
        self.body.push(Instruction::Unreachable);
    }
    fn drop_(&mut self) {
        self.body.push(Instruction::Drop);
    }
    fn f32_convert_i32_u(&mut self) {
        self.body.push(Instruction::F32ConvertI32U);
    }
    fn i32_trunc_sat_f32_u(&mut self) {
        self.body.push(Instruction::I32TruncSatF32U);
    }
    fn f32_max(&mut self) {
        self.body.push(Instruction::F32Max);
    }
    fn f32_trunc(&mut self) {
        self.body.push(Instruction::F32Trunc);
    }
    fn f32_add(&mut self) {
        self.body.push(Instruction::F32Add);
    }
    fn f32_sub(&mut self) {
        self.body.push(Instruction::F32Sub);
    }
    fn f32_mul(&mut self) {
        self.body.push(Instruction::F32Mul);
    }
    fn f32_div(&mut self) {
        self.body.push(Instruction::F32Div);
    }
    fn f32_eq(&mut self) {
        self.body.push(Instruction::F32Eq);
    }
    fn select(&mut self) {
        self.body.push(Instruction::Select);
    }
    fn i32_reinterpret_f32(&mut self) {
        self.body.push(Instruction::I32ReinterpretF32);
    }
    fn f32_reinterpret_i32(&mut self) {
        self.body.push(Instruction::F32ReinterpretI32);
    }
    fn i32_trunc_sat_f32_s(&mut self) {
        self.body.push(Instruction::I32TruncSatF32S);
    }
    fn call(&mut self, h: Helper) {
        self.body.push(Instruction::Call(h.index()));
    }
    fn heap_base(&mut self) {
        self.body.push(Instruction::GlobalGet(HEAP_GLOBAL));
    }
    fn heap_addr(&mut self, offset: u32) {
        self.heap_base();
        if offset != 0 {
            self.i32c(offset as i32);
            self.add();
        }
    }
    /// Push absolute address of `heap_base + rel` for relative local `rel`.
    fn rel(&mut self, rel: u32) {
        self.heap_base();
        self.get(rel);
        self.add();
    }
    fn header_addr(&mut self, rel: u32) {
        self.heap_addr(rel);
    }
    fn payload_of(&mut self, local: u32) {
        self.get(local);
        self.i32c(PAYLOAD_MASK as i32);
        self.and();
    }
    fn is_tagged(&mut self, local: u32) {
        self.get(local);
        self.i32c(TAG_MASK as i32);
        self.and();
        self.i32c(TAG_BASE as i32);
        self.eq();
    }
    fn is_type(&mut self, local: u32, ty: u32) {
        self.is_tagged(local);
        self.get(local);
        self.i32c(TAG_TYPE_SHIFT as i32);
        self.shr_u();
        self.i32c(TAG_TYPE_MASK as i32);
        self.and();
        self.i32c(ty as i32);
        self.eq();
        self.and();
    }
    fn is_bool_word(&mut self, local: u32) {
        self.is_tagged(local);
        self.get(local);
        self.i32c(TAG_TYPE_SHIFT as i32);
        self.shr_u();
        self.i32c(TAG_TYPE_MASK as i32);
        self.and();
        self.i32c(TAG_BOOL as i32);
        self.eq();
        self.and();
        self.get(local);
        self.i32c(PAYLOAD_MASK as i32);
        self.and();
        self.i32c(BOOL_FALSE_PAYLOAD as i32);
        self.sub();
        self.i32c(1);
        self.le_u();
        self.and();
    }
    fn is_numeric_word(&mut self, local: u32) {
        self.get(local);
        self.i32c(MARK_BITS as i32);
        self.ne();
        self.get(local);
        self.i32c(TAG_MASK as i32);
        self.and();
        self.i32c(TAG_BASE as i32);
        self.ne();
        self.get(local);
        self.i32c(TAG_TYPE_SHIFT as i32);
        self.shr_u();
        self.i32c(TAG_TYPE_MASK as i32);
        self.and();
        self.eqz();
        self.or();
        self.and();
        self.is_bool_word(local);
        self.eqz();
        self.and();
    }
    fn is_scalar_word(&mut self, local: u32) {
        self.is_numeric_word(local);
        self.is_bool_word(local);
        self.or();
    }
    fn word_to_number_bits(&mut self, local: u32) {
        self.is_bool_word(local);
        self.body
            .push(Instruction::If(BlockType::Result(ValType::I32)));
        self.get(local);
        self.i32c(PAYLOAD_MASK as i32);
        self.and();
        self.i32c(BOOL_TRUE_PAYLOAD as i32);
        self.eq();
        self.body
            .push(Instruction::If(BlockType::Result(ValType::I32)));
        self.i32c(0x3f80_0000);
        self.else_();
        self.i32c(0);
        self.end();
        self.else_();
        self.get(local);
        self.end();
    }
    fn index_from_number(&mut self, word_local: u32, dst: u32) {
        self.get(word_local);
        self.body.push(Instruction::F32ReinterpretI32);
        self.body.push(Instruction::I32TruncSatF32S);
        self.set(dst);
        self.get(dst);
        self.i32c(0);
        self.lt_s();
        self.if_empty();
        self.i32c(0);
        self.set(dst);
        self.end();
    }
    fn finish(mut self, _returns_value: bool) -> (Vec<(u32, ValType)>, Vec<Instruction<'static>>) {
        self.body.push(Instruction::End);
        let locals = self.locals.into_iter().map(|ty| (1u32, ty)).collect();
        (locals, self.body)
    }
}

fn build_helpers(
    program: &PsProgram,
    proc_targets: &[u32],
    op_targets: &[(u32, u32)],
    page_protocol: bool,
    fonts: &BakedFonts,
    helper_extra: u32,
) -> Vec<(Helper, Hb)> {
    use Helper::*;
    let mut out: Vec<(Helper, Hb)> = Vec::new();

    // Alloc(n_words) -> relative offset
    {
        let mut h = Hb::new(1);
        let top = h.local(ValType::I32);
        let next = h.local(ValType::I32);
        h.header_addr(H_TOP);
        h.load(0);
        h.set(top);
        h.get(top);
        h.get(0);
        h.i32c(4);
        h.mul();
        h.add();
        h.set(next);
        h.get(next);
        h.i32c(HEAP_BYTES as i32);
        h.gt_s();
        h.if_empty();
        h.unreachable();
        h.end();
        h.header_addr(H_TOP);
        h.get(next);
        h.store(0);
        h.get(top);
        out.push((Alloc, h));
    }
    // NewDict() -> relative offset
    {
        let mut h = Hb::new(0);
        let a = h.local(ValType::I32);
        h.i32c(4);
        h.call(Alloc);
        h.set(a);
        h.rel(a);
        h.i32c(KIND_DICT as i32);
        h.store(0);
        h.rel(a);
        h.i32c(0);
        h.store(4);
        h.rel(a);
        h.i32c(0);
        h.store(8);
        h.rel(a);
        h.i32c(0);
        h.store(12);
        h.get(a);
        out.push((NewDict, h));
    }
    // NewArray(n) -> relative offset
    {
        let mut h = Hb::new(1);
        let a = h.local(ValType::I32);
        let i = h.local(ValType::I32);
        h.get(0);
        h.i32c(2);
        h.add();
        h.call(Alloc);
        h.set(a);
        h.rel(a);
        h.i32c(KIND_ARRAY as i32);
        h.store(0);
        h.rel(a);
        h.get(0);
        h.store(4);
        h.i32c(0);
        h.set(i);
        h.block();
        h.loop_();
        h.get(i);
        h.get(0);
        h.ge_s();
        h.br_if(1);
        h.rel(a);
        h.get(i);
        h.i32c(4);
        h.mul();
        h.add();
        h.i32c(NULL_WORD as i32);
        h.store(8);
        h.get(i);
        h.i32c(1);
        h.add();
        h.set(i);
        h.br(0);
        h.end();
        h.end();
        h.get(a);
        out.push((NewArray, h));
    }
    // NewString(n) -> relative offset
    {
        let mut h = Hb::new(1);
        let a = h.local(ValType::I32);
        let i = h.local(ValType::I32);
        h.get(0);
        h.i32c(2);
        h.add();
        h.call(Alloc);
        h.set(a);
        h.rel(a);
        h.i32c(KIND_STRING as i32);
        h.store(0);
        h.rel(a);
        h.get(0);
        h.store(4);
        h.i32c(0);
        h.set(i);
        h.block();
        h.loop_();
        h.get(i);
        h.get(0);
        h.ge_s();
        h.br_if(1);
        h.rel(a);
        h.get(i);
        h.i32c(4);
        h.mul();
        h.add();
        h.i32c(0);
        h.store(8);
        h.get(i);
        h.i32c(1);
        h.add();
        h.set(i);
        h.br(0);
        h.end();
        h.end();
        h.get(a);
        out.push((NewString, h));
    }
    // DictFind(d, name) -> entry rel or 0
    {
        let mut h = Hb::new(2);
        let e = h.local(ValType::I32);
        h.rel(0);
        h.load(8);
        h.set(e);
        h.block();
        h.loop_();
        h.get(e);
        h.i32c(0);
        h.eq();
        h.br_if(1);
        h.rel(e);
        h.load(4);
        h.get(1);
        h.eq();
        h.if_empty();
        h.get(e);
        h.return_();
        h.end();
        h.rel(e);
        h.load(0);
        h.set(e);
        h.br(0);
        h.end();
        h.end();
        h.i32c(0);
        out.push((DictFind, h));
    }
    // DictUpsert(d, name, value) -> ()
    {
        let mut h = Hb::new(3);
        let e = h.local(ValType::I32);
        h.get(0);
        h.get(1);
        h.call(DictFind);
        h.set(e);
        h.get(e);
        h.i32c(0);
        h.ne();
        h.if_empty();
        h.rel(e);
        h.get(2);
        h.store(8);
        h.else_();
        h.i32c(3);
        h.call(Alloc);
        h.set(e);
        h.rel(e);
        h.rel(0);
        h.load(8);
        h.store(0);
        h.rel(e);
        h.get(1);
        h.store(4);
        h.rel(e);
        h.get(2);
        h.store(8);
        h.rel(0);
        h.get(e);
        h.store(8);
        h.rel(0);
        h.rel(0);
        h.load(4);
        h.i32c(1);
        h.add();
        h.store(4);
        h.end();
        out.push((DictUpsert, h));
    }
    // DictDelete(d, name) -> found bool
    {
        let mut h = Hb::new(2);
        let prev = h.local(ValType::I32);
        let e = h.local(ValType::I32);
        let next = h.local(ValType::I32);
        h.i32c(0);
        h.set(prev);
        h.rel(0);
        h.load(8);
        h.set(e);
        h.block();
        h.loop_();
        h.get(e);
        h.i32c(0);
        h.eq();
        h.br_if(1);
        h.rel(e);
        h.load(4);
        h.get(1);
        h.eq();
        h.if_empty();
        h.rel(e);
        h.load(0);
        h.set(next);
        h.get(prev);
        h.i32c(0);
        h.eq();
        h.if_empty();
        h.rel(0);
        h.get(next);
        h.store(8);
        h.else_();
        h.rel(prev);
        h.get(next);
        h.store(0);
        h.end();
        h.rel(0);
        h.rel(0);
        h.load(4);
        h.i32c(1);
        h.sub();
        h.store(4);
        h.i32c(1);
        h.return_();
        h.end();
        h.get(e);
        h.set(prev);
        h.rel(e);
        h.load(0);
        h.set(e);
        h.br(0);
        h.end();
        h.end();
        h.i32c(0);
        out.push((DictDelete, h));
    }
    // DictSet(d, name, value) -> entry/0 (logs undo)
    {
        let mut h = Hb::new(3);
        let e = h.local(ValType::I32);
        let old = h.local(ValType::I32);
        let present = h.local(ValType::I32);
        h.get(0);
        h.get(1);
        h.call(DictFind);
        h.set(e);
        h.get(e);
        h.i32c(0);
        h.ne();
        h.if_empty();
        h.rel(e);
        h.load(8);
        h.set(old);
        h.i32c(1);
        h.set(present);
        h.else_();
        h.i32c(NULL_WORD as i32);
        h.set(old);
        h.i32c(0);
        h.set(present);
        h.end();
        h.i32c(2);
        h.get(0);
        h.get(1);
        h.get(old);
        h.get(present);
        h.call(UndoPush);
        h.get(0);
        h.get(1);
        h.get(2);
        h.call(DictUpsert);
        h.get(e);
        out.push((DictSet, h));
    }
    // DictRemove(d, name) -> found bool (logs undo)
    {
        let mut h = Hb::new(2);
        let e = h.local(ValType::I32);
        let old = h.local(ValType::I32);
        h.get(0);
        h.get(1);
        h.call(DictFind);
        h.set(e);
        h.get(e);
        h.i32c(0);
        h.eq();
        h.if_empty();
        h.i32c(0);
        h.return_();
        h.end();
        h.rel(e);
        h.load(8);
        h.set(old);
        h.i32c(2);
        h.get(0);
        h.get(1);
        h.get(old);
        h.i32c(1);
        h.call(UndoPush);
        h.get(0);
        h.get(1);
        h.call(DictDelete);
        h.drop_();
        h.i32c(1);
        out.push((DictRemove, h));
    }
    // DictGet(d, name) -> value word or NULL_WORD
    {
        let mut h = Hb::new(2);
        let e = h.local(ValType::I32);
        h.get(0);
        h.get(1);
        h.call(DictFind);
        h.set(e);
        h.get(e);
        h.i32c(0);
        h.eq();
        h.if_empty();
        h.i32c(NULL_WORD as i32);
        h.return_();
        h.end();
        h.rel(e);
        h.load(8);
        out.push((DictGet, h));
    }
    // DictLen(d) -> count
    {
        let mut h = Hb::new(1);
        h.rel(0);
        h.load(4);
        out.push((DictLen, h));
    }
    // DictMaxlength(d) -> capacity
    {
        let mut h = Hb::new(1);
        h.rel(0);
        h.load(12);
        out.push((DictMaxlength, h));
    }
    // NewDictCapacity(capacity) -> relative offset
    {
        let mut h = Hb::new(1);
        let a = h.local(ValType::I32);
        h.i32c(4);
        h.call(Alloc);
        h.set(a);
        h.rel(a);
        h.i32c(KIND_DICT as i32);
        h.store(0);
        h.rel(a);
        h.i32c(0);
        h.store(4);
        h.rel(a);
        h.i32c(0);
        h.store(8);
        h.rel(a);
        h.get(0);
        h.store(12);
        h.get(a);
        out.push((NewDictCapacity, h));
    }
    // UndoPush(kind, target, key, old, present)
    {
        let mut h = Hb::new(5);
        let r = h.local(ValType::I32);
        h.i32c(6);
        h.call(Alloc);
        h.set(r);
        h.rel(r);
        h.header_addr(H_UNDO_HEAD);
        h.load(0);
        h.store(0);
        h.rel(r);
        h.get(0);
        h.store(4);
        h.rel(r);
        h.get(1);
        h.store(8);
        h.rel(r);
        h.get(2);
        h.store(12);
        h.rel(r);
        h.get(3);
        h.store(16);
        h.rel(r);
        h.get(4);
        h.store(20);
        h.header_addr(H_UNDO_HEAD);
        h.get(r);
        h.store(0);
        out.push((UndoPush, h));
    }
    // UndoApply(tail)
    {
        let mut h = Hb::new(1);
        let rec = h.local(ValType::I32);
        let kind = h.local(ValType::I32);
        let t = h.local(ValType::I32);
        let key = h.local(ValType::I32);
        let old = h.local(ValType::I32);
        let present = h.local(ValType::I32);
        h.block();
        h.loop_();
        h.header_addr(H_UNDO_HEAD);
        h.load(0);
        h.set(rec);
        h.get(rec);
        h.i32c(0);
        h.eq();
        h.br_if(1);
        h.get(rec);
        h.get(0);
        h.eq();
        h.br_if(1);
        h.rel(rec);
        h.load(4);
        h.set(kind);
        h.get(kind);
        h.i32c(1);
        h.eq();
        h.if_empty();
        h.rel(rec);
        h.load(8);
        h.set(t);
        h.rel(rec);
        h.load(12);
        h.set(key);
        h.rel(rec);
        h.load(16);
        h.set(old);
        h.heap_base();
        h.get(t);
        h.add();
        h.get(key);
        h.i32c(4);
        h.mul();
        h.add();
        h.get(old);
        h.store(8);
        h.else_();
        h.rel(rec);
        h.load(8);
        h.set(t);
        h.rel(rec);
        h.load(12);
        h.set(key);
        h.rel(rec);
        h.load(16);
        h.set(old);
        h.rel(rec);
        h.load(20);
        h.set(present);
        h.get(present);
        h.i32c(0);
        h.ne();
        h.if_empty();
        h.get(t);
        h.get(key);
        h.get(old);
        h.call(DictUpsert);
        h.else_();
        h.get(t);
        h.get(key);
        h.call(DictDelete);
        h.drop_();
        h.end();
        h.end();
        h.header_addr(H_UNDO_HEAD);
        h.rel(rec);
        h.load(0);
        h.store(0);
        h.br(0);
        h.end();
        h.end();
        out.push((UndoApply, h));
    }
    // Get(container, key) -> value word (0.0 on missing/invalid)
    {
        let mut h = Hb::new(2);
        let typ = h.local(ValType::I32);
        let idx = h.local(ValType::I32);
        let len = h.local(ValType::I32);
        let word = h.local(ValType::I32);
        h.is_tagged(0);
        h.eqz();
        h.if_empty();
        h.i32c(0);
        h.return_();
        h.end();
        h.get(0);
        h.i32c(TAG_TYPE_SHIFT as i32);
        h.shr_u();
        h.i32c(TAG_TYPE_MASK as i32);
        h.and();
        h.set(typ);
        // dict
        h.get(typ);
        h.i32c(TAG_DICT as i32);
        h.eq();
        h.if_empty();
        h.is_type(1, TAG_NAME);
        h.eqz();
        h.if_empty();
        h.i32c(0);
        h.return_();
        h.end();
        h.payload_of(0);
        h.payload_of(1);
        h.call(DictGet);
        h.set(word);
        h.get(word);
        h.i32c(NULL_WORD as i32);
        h.eq();
        h.if_empty();
        h.i32c(0);
        h.return_();
        h.end();
        h.get(word);
        h.return_();
        h.end();
        // array / string
        h.get(typ);
        h.i32c(TAG_ARRAY as i32);
        h.eq();
        h.get(typ);
        h.i32c(TAG_STRING as i32);
        h.eq();
        h.or();
        h.if_empty();
        h.is_numeric_word(1);
        h.eqz();
        h.if_empty();
        h.i32c(0);
        h.return_();
        h.end();
        h.index_from_number(1, idx);
        h.payload_of(0);
        h.set(word);
        h.rel(word);
        h.load(4);
        h.set(len);
        h.get(idx);
        h.get(len);
        h.lt_u();
        h.if_empty();
        h.rel(word);
        h.get(idx);
        h.i32c(4);
        h.mul();
        h.add();
        h.load(8);
        h.set(word);
        h.get(typ);
        h.i32c(TAG_STRING as i32);
        h.eq();
        h.if_empty();
        h.get(word);
        h.f32_convert_i32_u();
        h.i32_reinterpret_f32();
        h.return_();
        h.end();
        h.get(word);
        h.return_();
        h.end();
        h.i32c(0);
        h.return_();
        h.end();
        h.i32c(0);
        out.push((Get, h));
    }
    // Put(container, key, value)
    {
        let mut h = Hb::new(3);
        let typ = h.local(ValType::I32);
        let idx = h.local(ValType::I32);
        let len = h.local(ValType::I32);
        let old = h.local(ValType::I32);
        let byte = h.local(ValType::I32);
        let word = h.local(ValType::I32);
        h.is_tagged(0);
        h.eqz();
        h.if_empty();
        h.return_();
        h.end();
        h.get(0);
        h.i32c(TAG_TYPE_SHIFT as i32);
        h.shr_u();
        h.i32c(TAG_TYPE_MASK as i32);
        h.and();
        h.set(typ);
        // dict
        h.get(typ);
        h.i32c(TAG_DICT as i32);
        h.eq();
        h.if_empty();
        h.is_type(1, TAG_NAME);
        h.if_empty();
        h.payload_of(0);
        h.payload_of(1);
        h.get(2);
        h.call(DictSet);
        h.drop_();
        h.end();
        h.return_();
        h.end();
        // array
        h.get(typ);
        h.i32c(TAG_ARRAY as i32);
        h.eq();
        h.if_empty();
        h.is_numeric_word(1);
        h.eqz();
        h.if_empty();
        h.return_();
        h.end();
        h.index_from_number(1, idx);
        h.payload_of(0);
        h.set(word);
        h.rel(word);
        h.load(4);
        h.set(len);
        h.get(idx);
        h.get(len);
        h.lt_u();
        h.if_empty();
        h.rel(word);
        h.get(idx);
        h.i32c(4);
        h.mul();
        h.add();
        h.load(8);
        h.set(old);
        h.i32c(1);
        h.payload_of(0);
        h.get(idx);
        h.get(old);
        h.i32c(1);
        h.call(UndoPush);
        h.rel(word);
        h.get(idx);
        h.i32c(4);
        h.mul();
        h.add();
        h.get(2);
        h.store(8);
        h.end();
        h.return_();
        h.end();
        // string
        h.get(typ);
        h.i32c(TAG_STRING as i32);
        h.eq();
        h.if_empty();
        h.is_numeric_word(1);
        h.eqz();
        h.if_empty();
        h.return_();
        h.end();
        h.is_bool_word(2);
        h.if_empty();
        h.else_();
        h.is_tagged(2);
        h.if_empty();
        h.return_();
        h.end();
        h.end();
        h.index_from_number(1, idx);
        h.payload_of(0);
        h.set(word);
        h.rel(word);
        h.load(4);
        h.set(len);
        h.get(idx);
        h.get(len);
        h.lt_u();
        h.if_empty();
        h.rel(word);
        h.get(idx);
        h.i32c(4);
        h.mul();
        h.add();
        h.load(8);
        h.set(old);
        h.i32c(1);
        h.payload_of(0);
        h.get(idx);
        h.get(old);
        h.i32c(1);
        h.call(UndoPush);
        h.get(2);
        h.call(Helper::UnboxNumber);
        h.f32_reinterpret_i32();
        h.i32_trunc_sat_f32_s();
        h.set(byte);
        h.get(byte);
        h.i32c(0);
        h.lt_s();
        h.if_empty();
        h.i32c(0);
        h.set(byte);
        h.end();
        h.get(byte);
        h.i32c(255);
        h.gt_s();
        h.if_empty();
        h.i32c(255);
        h.set(byte);
        h.end();
        h.rel(word);
        h.get(idx);
        h.i32c(4);
        h.mul();
        h.add();
        h.get(byte);
        h.store(8);
        h.end();
        h.return_();
        h.end();
        out.push((Put, h));
    }
    // Length(container) -> integer length
    {
        let mut h = Hb::new(1);
        let typ = h.local(ValType::I32);
        h.is_tagged(0);
        h.eqz();
        h.if_empty();
        h.i32c(0);
        h.return_();
        h.end();
        h.get(0);
        h.i32c(TAG_TYPE_SHIFT as i32);
        h.shr_u();
        h.i32c(TAG_TYPE_MASK as i32);
        h.and();
        h.set(typ);
        h.get(typ);
        h.i32c(TAG_NAME as i32);
        h.eq();
        h.if_empty();
        h.payload_of(0);
        h.set(typ);
        h.heap_addr(NAME_LEN_TABLE);
        h.get(typ);
        h.i32c(4);
        h.mul();
        h.add();
        h.load(0);
        h.return_();
        h.end();
        h.get(typ);
        h.i32c(TAG_ARRAY as i32);
        h.eq();
        h.get(typ);
        h.i32c(TAG_STRING as i32);
        h.eq();
        h.or();
        h.get(typ);
        h.i32c(TAG_DICT as i32);
        h.eq();
        h.or();
        h.if_empty();
        h.payload_of(0);
        h.set(typ);
        h.rel(typ);
        h.load(4);
        h.return_();
        h.end();
        h.i32c(0);
        out.push((Length, h));
    }
    // PushDict(handle)
    {
        let mut h = Hb::new(1);
        let depth = h.local(ValType::I32);
        h.header_addr(H_DICT_DEPTH);
        h.load(0);
        h.set(depth);
        h.get(depth);
        h.i32c(MAX_DICTS as i32);
        h.lt_u();
        h.if_empty();
        h.heap_addr(H_DICT_HANDLES);
        h.get(depth);
        h.i32c(4);
        h.mul();
        h.add();
        h.get(0);
        h.store(0);
        h.header_addr(H_DICT_DEPTH);
        h.get(depth);
        h.i32c(1);
        h.add();
        h.store(0);
        h.end();
        out.push((PushDict, h));
    }
    // PopDict()
    {
        let mut h = Hb::new(0);
        h.header_addr(H_DICT_DEPTH);
        h.load(0);
        h.i32c(1);
        h.gt_s();
        h.if_empty();
        h.header_addr(H_DICT_DEPTH);
        h.header_addr(H_DICT_DEPTH);
        h.load(0);
        h.i32c(1);
        h.sub();
        h.store(0);
        h.end();
        out.push((PopDict, h));
    }
    // CountDict() -> depth + 1
    {
        let mut h = Hb::new(0);
        h.header_addr(H_DICT_DEPTH);
        h.load(0);
        h.i32c(1);
        h.add();
        out.push((CountDict, h));
    }
    // ClearDict()
    {
        let mut h = Hb::new(0);
        let a = h.local(ValType::I32);
        h.call(NewDict);
        h.set(a);
        h.header_addr(H_DICT_HANDLES);
        h.get(a);
        h.store(0);
        h.header_addr(H_DICT_DEPTH);
        h.i32c(1);
        h.store(0);
        out.push((ClearDict, h));
    }
    // CurrentDict() -> handle
    {
        let mut h = Hb::new(0);
        let depth = h.local(ValType::I32);
        let a = h.local(ValType::I32);
        h.header_addr(H_DICT_DEPTH);
        h.load(0);
        h.set(depth);
        h.get(depth);
        h.i32c(0);
        h.eq();
        h.if_empty();
        h.call(NewDict);
        h.set(a);
        h.header_addr(H_DICT_HANDLES);
        h.get(a);
        h.store(0);
        h.header_addr(H_DICT_DEPTH);
        h.i32c(1);
        h.store(0);
        h.get(a);
        h.return_();
        h.end();
        h.heap_addr(H_DICT_HANDLES);
        h.get(depth);
        h.i32c(1);
        h.sub();
        h.i32c(4);
        h.mul();
        h.add();
        h.load(0);
        out.push((CurrentDict, h));
    }
    // Where(name) -> dict rel or 0
    {
        let mut h = Hb::new(1);
        let i = h.local(ValType::I32);
        let d = h.local(ValType::I32);
        h.header_addr(H_DICT_DEPTH);
        h.load(0);
        h.i32c(1);
        h.sub();
        h.set(i);
        h.block();
        h.loop_();
        h.get(i);
        h.i32c(0);
        h.lt_s();
        h.br_if(1);
        h.heap_addr(H_DICT_HANDLES);
        h.get(i);
        h.i32c(4);
        h.mul();
        h.add();
        h.load(0);
        h.set(d);
        h.get(d);
        h.get(0);
        h.call(DictFind);
        h.i32c(0);
        h.ne();
        h.if_empty();
        h.get(d);
        h.return_();
        h.end();
        h.get(i);
        h.i32c(1);
        h.sub();
        h.set(i);
        h.br(0);
        h.end();
        h.end();
        h.i32c(0);
        out.push((Where, h));
    }
    // Load(name) -> value word or 0.0
    {
        let mut h = Hb::new(1);
        let i = h.local(ValType::I32);
        let d = h.local(ValType::I32);
        h.header_addr(H_DICT_DEPTH);
        h.load(0);
        h.i32c(1);
        h.sub();
        h.set(i);
        h.block();
        h.loop_();
        h.get(i);
        h.i32c(0);
        h.lt_s();
        h.br_if(1);
        h.heap_addr(H_DICT_HANDLES);
        h.get(i);
        h.i32c(4);
        h.mul();
        h.add();
        h.load(0);
        h.set(d);
        h.get(d);
        h.get(0);
        h.call(DictFind);
        h.i32c(0);
        h.ne();
        h.if_empty();
        h.get(d);
        h.get(0);
        h.call(DictGet);
        h.return_();
        h.end();
        h.get(i);
        h.i32c(1);
        h.sub();
        h.set(i);
        h.br(0);
        h.end();
        h.end();
        h.i32c(0);
        out.push((Load, h));
    }
    // Store(name, value) -> found bool
    {
        let mut h = Hb::new(2);
        let i = h.local(ValType::I32);
        let d = h.local(ValType::I32);
        h.header_addr(H_DICT_DEPTH);
        h.load(0);
        h.i32c(1);
        h.sub();
        h.set(i);
        h.block();
        h.loop_();
        h.get(i);
        h.i32c(0);
        h.lt_s();
        h.br_if(1);
        h.heap_addr(H_DICT_HANDLES);
        h.get(i);
        h.i32c(4);
        h.mul();
        h.add();
        h.load(0);
        h.set(d);
        h.get(d);
        h.get(0);
        h.call(DictFind);
        h.i32c(0);
        h.ne();
        h.if_empty();
        h.get(d);
        h.get(0);
        h.get(1);
        h.call(DictSet);
        h.drop_();
        h.i32c(1);
        h.return_();
        h.end();
        h.get(i);
        h.i32c(1);
        h.sub();
        h.set(i);
        h.br(0);
        h.end();
        h.end();
        h.i32c(0);
        out.push((Store, h));
    }
    // Def(name, value) -> 0 (sets current dict, logs undo)
    {
        let mut h = Hb::new(2);
        let d = h.local(ValType::I32);
        h.call(CurrentDict);
        h.set(d);
        h.get(d);
        h.get(0);
        h.get(1);
        h.call(DictSet);
        h.drop_();
        h.i32c(0);
        out.push((Def, h));
    }
    // Save() -> save id
    {
        let mut h = Hb::new(0);
        let id = h.local(ValType::I32);
        let depth = h.local(ValType::I32);
        let snap = h.local(ValType::I32);
        let sdepth = h.local(ValType::I32);
        let i = h.local(ValType::I32);
        let frame = h.local(ValType::I32);
        h.header_addr(H_SAVE_NEXT);
        h.load(0);
        h.set(id);
        h.header_addr(H_SAVE_NEXT);
        h.get(id);
        h.i32c(1);
        h.add();
        h.store(0);
        h.header_addr(H_DICT_DEPTH);
        h.load(0);
        h.set(depth);
        h.get(depth);
        h.call(Alloc);
        h.set(snap);
        h.i32c(0);
        h.set(i);
        h.block();
        h.loop_();
        h.get(i);
        h.get(depth);
        h.ge_s();
        h.br_if(1);
        h.heap_base();
        h.get(snap);
        h.add();
        h.get(i);
        h.i32c(4);
        h.mul();
        h.add();
        h.heap_addr(H_DICT_HANDLES);
        h.get(i);
        h.i32c(4);
        h.mul();
        h.add();
        h.load(0);
        h.store(0);
        h.get(i);
        h.i32c(1);
        h.add();
        h.set(i);
        h.br(0);
        h.end();
        h.end();
        h.header_addr(H_SAVE_DEPTH);
        h.load(0);
        h.set(sdepth);
        h.heap_addr(H_SAVE_FRAMES);
        h.get(sdepth);
        h.i32c(SAVE_FRAME_BYTES as i32);
        h.mul();
        h.add();
        h.set(frame);
        h.get(frame);
        h.get(id);
        h.store(0);
        h.get(frame);
        h.get(snap);
        h.store(4);
        h.get(frame);
        h.get(depth);
        h.store(8);
        h.get(frame);
        h.header_addr(H_UNDO_HEAD);
        h.load(0);
        h.store(12);
        h.header_addr(H_SAVE_DEPTH);
        h.get(sdepth);
        h.i32c(1);
        h.add();
        h.store(0);
        h.get(id);
        out.push((Save, h));
    }
    // Restore(id) -> 0 ok, -1 not found
    {
        let mut h = Hb::new(1);
        let i = h.local(ValType::I32);
        let frame = h.local(ValType::I32);
        let ndepth = h.local(ValType::I32);
        let snap = h.local(ValType::I32);
        let j = h.local(ValType::I32);
        h.header_addr(H_SAVE_DEPTH);
        h.load(0);
        h.i32c(1);
        h.sub();
        h.set(i);
        h.block();
        h.loop_();
        h.get(i);
        h.i32c(0);
        h.lt_s();
        h.br_if(1);
        h.heap_addr(H_SAVE_FRAMES);
        h.get(i);
        h.i32c(SAVE_FRAME_BYTES as i32);
        h.mul();
        h.add();
        h.set(frame);
        h.get(frame);
        h.load(0);
        h.get(0);
        h.eq();
        h.if_empty();
        h.get(frame);
        h.load(12);
        h.call(UndoApply);
        h.get(frame);
        h.load(8);
        h.set(ndepth);
        h.get(frame);
        h.load(4);
        h.set(snap);
        h.i32c(0);
        h.set(j);
        h.block();
        h.loop_();
        h.get(j);
        h.get(ndepth);
        h.ge_s();
        h.br_if(1);
        h.heap_addr(H_DICT_HANDLES);
        h.get(j);
        h.i32c(4);
        h.mul();
        h.add();
        h.heap_base();
        h.get(snap);
        h.add();
        h.get(j);
        h.i32c(4);
        h.mul();
        h.add();
        h.load(0);
        h.store(0);
        h.get(j);
        h.i32c(1);
        h.add();
        h.set(j);
        h.br(0);
        h.end();
        h.end();
        h.header_addr(H_DICT_DEPTH);
        h.get(ndepth);
        h.store(0);
        h.header_addr(H_SAVE_DEPTH);
        h.get(i);
        h.store(0);
        h.i32c(0);
        h.return_();
        h.end();
        h.get(i);
        h.i32c(1);
        h.sub();
        h.set(i);
        h.br(0);
        h.end();
        h.end();
        h.i32c(-1);
        out.push((Restore, h));
    }
    // Reset()
    {
        let mut h = Hb::new(0);
        let a = h.local(ValType::I32);
        let mut names: Vec<&str> = Vec::new();
        let mut name_id = 0u32;
        while let Some(name) = program.name(name_id) {
            let length = name.chars().count() as i32;
            h.heap_addr(NAME_LEN_TABLE + name_id * 4);
            h.i32c(length);
            h.store(0);
            names.push(name);
            name_id += 1;
        }
        let mut order: Vec<usize> = (0..names.len()).collect();
        order.sort_by(|left, right| names[*left].cmp(names[*right]));
        for (rank, original) in order.into_iter().enumerate() {
            h.heap_addr(NAME_RANK_TABLE + original as u32 * 4);
            h.i32c(rank as i32);
            h.store(0);
        }
        h.header_addr(H_TOP);
        h.i32c(HEAP_OBJECT_BASE as i32);
        h.store(0);
        h.header_addr(H_UNDO_HEAD);
        h.i32c(0);
        h.store(0);
        h.header_addr(H_SAVE_DEPTH);
        h.i32c(0);
        h.store(0);
        h.header_addr(H_SAVE_NEXT);
        h.i32c(1);
        h.store(0);
        h.header_addr(H_DICT_DEPTH);
        h.i32c(1);
        h.store(0);
        h.call(NewDict);
        h.set(a);
        h.header_addr(H_DICT_HANDLES);
        h.get(a);
        h.store(0);
        out.push((Reset, h));
    }
    // RightArray(base, sp) -> new sp
    {
        let mut h = Hb::new(2);
        let pos = h.local(ValType::I32);
        let mark = h.local(ValType::I32);
        let count = h.local(ValType::I32);
        let arr = h.local(ValType::I32);
        let j = h.local(ValType::I32);
        let word = h.local(ValType::I32);
        h.get(1);
        h.set(pos);
        h.i32c(-1);
        h.set(mark);
        h.block();
        h.loop_();
        h.get(pos);
        h.get(0);
        h.le_u();
        h.br_if(1);
        h.get(pos);
        h.i32c(4);
        h.sub();
        h.set(pos);
        h.get(0);
        h.get(pos);
        h.add();
        h.load(0);
        h.set(word);
        h.get(word);
        h.i32c(MARK_BITS as i32);
        h.eq();
        h.if_empty();
        h.get(pos);
        h.set(mark);
        h.end();
        h.get(mark);
        h.i32c(0);
        h.ge_s();
        h.br_if(1);
        h.br(0);
        h.end();
        h.end();
        h.get(mark);
        h.i32c(0);
        h.ge_s();
        h.if_empty();
        h.get(1);
        h.get(mark);
        h.sub();
        h.i32c(4);
        h.sub();
        h.i32c(2);
        h.shr_u();
        h.set(count);
        h.get(count);
        h.call(NewArray);
        h.set(arr);
        h.i32c(0);
        h.set(j);
        h.block();
        h.loop_();
        h.get(j);
        h.get(count);
        h.ge_s();
        h.br_if(1);
        h.heap_base();
        h.get(arr);
        h.add();
        h.get(j);
        h.i32c(4);
        h.mul();
        h.add();
        h.get(0);
        h.get(mark);
        h.add();
        h.i32c(4);
        h.add();
        h.get(j);
        h.i32c(4);
        h.mul();
        h.add();
        h.load(0);
        h.store(8);
        h.get(j);
        h.i32c(1);
        h.add();
        h.set(j);
        h.br(0);
        h.end();
        h.end();
        h.get(0);
        h.get(mark);
        h.add();
        h.i32c(TAG_ARRAY_BASE as i32);
        h.get(arr);
        h.or();
        h.store(0);
        h.get(mark);
        h.i32c(4);
        h.add();
        h.return_();
        h.end();
        h.i32c(0);
        h.call(NewArray);
        h.set(arr);
        h.get(0);
        h.get(1);
        h.add();
        h.i32c(TAG_ARRAY_BASE as i32);
        h.get(arr);
        h.or();
        h.store(0);
        h.get(1);
        h.i32c(4);
        h.add();
        out.push((RightArray, h));
    }
    // RightDict(base, sp) -> new sp
    {
        let mut h = Hb::new(2);
        let pos = h.local(ValType::I32);
        let mark = h.local(ValType::I32);
        let words = h.local(ValType::I32);
        let d = h.local(ValType::I32);
        let j = h.local(ValType::I32);
        let key = h.local(ValType::I32);
        let val = h.local(ValType::I32);
        h.get(1);
        h.set(pos);
        h.i32c(-1);
        h.set(mark);
        h.block();
        h.loop_();
        h.get(pos);
        h.get(0);
        h.le_u();
        h.br_if(1);
        h.get(pos);
        h.i32c(4);
        h.sub();
        h.set(pos);
        h.get(0);
        h.get(pos);
        h.add();
        h.load(0);
        h.i32c(MARK_BITS as i32);
        h.eq();
        h.if_empty();
        h.get(pos);
        h.set(mark);
        h.end();
        h.get(mark);
        h.i32c(0);
        h.ge_s();
        h.br_if(1);
        h.br(0);
        h.end();
        h.end();
        h.get(mark);
        h.i32c(0);
        h.ge_s();
        h.if_empty();
        h.get(1);
        h.get(mark);
        h.sub();
        h.i32c(4);
        h.sub();
        h.i32c(2);
        h.shr_u();
        h.set(words);
        h.call(NewDict);
        h.set(d);
        h.i32c(0);
        h.set(j);
        h.block();
        h.loop_();
        h.get(j);
        h.i32c(1);
        h.add();
        h.get(words);
        h.ge_s();
        h.br_if(1);
        h.get(0);
        h.get(mark);
        h.add();
        h.i32c(4);
        h.add();
        h.get(j);
        h.i32c(4);
        h.mul();
        h.add();
        h.load(0);
        h.set(key);
        h.get(0);
        h.get(mark);
        h.add();
        h.i32c(8);
        h.add();
        h.get(j);
        h.i32c(4);
        h.mul();
        h.add();
        h.load(0);
        h.set(val);
        h.is_type(key, TAG_NAME);
        h.if_empty();
        h.payload_of(key);
        h.set(key);
        h.get(d);
        h.get(key);
        h.get(val);
        h.call(DictUpsert);
        h.end();
        h.get(j);
        h.i32c(2);
        h.add();
        h.set(j);
        h.br(0);
        h.end();
        h.end();
        h.get(0);
        h.get(mark);
        h.add();
        h.i32c(TAG_DICT_BASE as i32);
        h.get(d);
        h.or();
        h.store(0);
        h.get(mark);
        h.i32c(4);
        h.add();
        h.return_();
        h.end();
        h.call(NewDict);
        h.set(d);
        h.get(0);
        h.get(1);
        h.add();
        h.i32c(TAG_DICT_BASE as i32);
        h.get(d);
        h.or();
        h.store(0);
        h.get(1);
        h.i32c(4);
        h.add();
        out.push((RightDict, h));
    }
    // SetDash(scratch, dashes_word, phase_bits, emit_command)
    {
        let mut h = Hb::new(4);
        let arr = h.local(ValType::I32);
        let len = h.local(ValType::I32);
        let idx = h.local(ValType::I32);
        let count = h.local(ValType::I32);
        let base = h.local(ValType::I32);
        let qcount = h.local(ValType::I32);
        let word = h.local(ValType::I32);
        let value = h.local(ValType::F32);
        let clamped = h.local(ValType::F32);
        let phase = h.local(ValType::I32);

        h.get(2);
        h.set(phase);
        // Dash phase context register (raw f32 bits).
        h.get(0);
        h.i32c(
            (STATE_BASE_OFFSET
                + STATE_CONTEXT_OFFSET
                + ContextRegister::DashPhase.index() as u32 * 4) as i32,
        );
        h.add();
        h.word_to_number_bits(phase);
        h.store(0);

        // Clear the eight dash length registers.
        h.i32c(0);
        h.set(idx);
        h.block();
        h.loop_();
        h.get(idx);
        h.i32c(8);
        h.ge_s();
        h.br_if(1);
        h.get(0);
        h.i32c(
            (STATE_BASE_OFFSET + STATE_HOST_OFFSET + HostRegister::Dash0.index() as u32 * 4) as i32,
        );
        h.add();
        h.get(idx);
        h.i32c(4);
        h.mul();
        h.add();
        h.i32c(0);
        h.store(0);
        h.get(idx);
        h.i32c(1);
        h.add();
        h.set(idx);
        h.br(0);
        h.end();
        h.end();

        h.i32c(0);
        h.set(arr);
        h.i32c(0);
        h.set(len);

        h.get(1);
        h.i32c(TAG_MASK as i32);
        h.and();
        h.i32c(TAG_BASE as i32);
        h.eq();
        h.get(1);
        h.i32c(TAG_TYPE_SHIFT as i32);
        h.shr_u();
        h.i32c(TAG_TYPE_MASK as i32);
        h.and();
        h.i32c(TAG_ARRAY as i32);
        h.eq();
        h.and();
        h.if_empty();
        h.body.push(Instruction::GlobalGet(HEAP_GLOBAL));
        h.get(1);
        h.i32c(PAYLOAD_MASK as i32);
        h.and();
        h.add();
        h.set(arr);
        h.get(arr);
        h.load(4);
        h.set(len);
        h.end();

        h.i32c(0);
        h.set(base);
        h.get(3);
        h.if_empty();
        h.get(0);
        h.i32c((STATE_BASE_OFFSET + STATE_COMMAND_COUNT_OFFSET) as i32);
        h.add();
        h.load(0);
        h.set(qcount);
        h.get(qcount);
        h.i32c(JIT_HOST_COMMAND_CAPACITY as i32);
        h.lt_u();
        h.if_empty();
        h.get(0);
        h.i32c((STATE_BASE_OFFSET + STATE_COMMAND_BASE_OFFSET) as i32);
        h.add();
        h.get(qcount);
        h.i32c(HOST_COMMAND_BYTES as i32);
        h.mul();
        h.add();
        h.set(base);
        h.get(base);
        h.i32c((HostCommandOpcode::SetDash as u32 | 8u32 << 16) as i32);
        h.store(0);
        h.get(base);
        h.word_to_number_bits(phase);
        h.store(4);
        for offset in 1..8u32 {
            h.get(base);
            h.i32c(0);
            h.store(4 + offset * 4);
        }
        h.get(0);
        h.i32c((STATE_BASE_OFFSET + STATE_COMMAND_COUNT_OFFSET) as i32);
        h.add();
        h.get(qcount);
        h.i32c(1);
        h.add();
        h.store(0);
        h.else_();
        h.i32c(EVAL_ERROR_COMMAND_QUEUE);
        h.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
        h.end();
        h.end();

        h.get(arr);
        h.i32c(0);
        h.ne();
        h.if_empty();
        h.i32c(0);
        h.set(idx);
        h.i32c(0);
        h.set(count);
        h.block();
        h.loop_();
        h.get(idx);
        h.get(len);
        h.ge_s();
        h.br_if(1);
        h.get(arr);
        h.i32c(8);
        h.add();
        h.get(idx);
        h.i32c(4);
        h.mul();
        h.add();
        h.load(0);
        h.set(word);
        h.is_scalar_word(word);
        h.if_empty();
        h.get(word);
        h.call(Helper::UnboxNumber);
        h.body.push(Instruction::F32ReinterpretI32);
        h.set(value);
        h.get(value);
        h.f32c(0.0);
        h.f32_gt();
        h.body
            .push(Instruction::If(BlockType::Result(ValType::F32)));
        h.get(value);
        h.else_();
        h.f32c(0.0);
        h.end();
        h.set(clamped);
        h.get(count);
        h.i32c(8);
        h.lt_s();
        h.if_empty();
        h.get(0);
        h.i32c(
            (STATE_BASE_OFFSET + STATE_HOST_OFFSET + HostRegister::Dash0.index() as u32 * 4) as i32,
        );
        h.add();
        h.get(count);
        h.i32c(4);
        h.mul();
        h.add();
        h.get(clamped);
        h.f32_store(0);
        h.end();
        h.get(base);
        h.i32c(0);
        h.ne();
        h.get(count);
        h.i32c(6);
        h.lt_s();
        h.and();
        h.if_empty();
        h.get(base);
        h.i32c(12);
        h.add();
        h.get(count);
        h.i32c(4);
        h.mul();
        h.add();
        h.get(clamped);
        h.f32_store(0);
        h.end();
        h.get(count);
        h.i32c(1);
        h.add();
        h.set(count);
        h.end();
        h.get(idx);
        h.i32c(1);
        h.add();
        h.set(idx);
        h.br(0);
        h.end();
        h.end();
        h.end();

        // Host DashCount register.
        h.get(0);
        h.i32c(
            (STATE_BASE_OFFSET + STATE_HOST_OFFSET + HostRegister::DashCount.index() as u32 * 4)
                as i32,
        );
        h.add();
        h.get(count);
        h.body.push(Instruction::F32ConvertI32S);
        h.f32_store(0);

        // Command budget carries min(count, 6) in args[1].
        h.get(base);
        h.i32c(0);
        h.ne();
        h.if_empty();
        h.get(base);
        h.i32c(8);
        h.add();
        h.get(count);
        h.i32c(6);
        h.lt_s();
        h.body
            .push(Instruction::If(BlockType::Result(ValType::I32)));
        h.get(count);
        h.else_();
        h.i32c(6);
        h.end();
        h.body.push(Instruction::F32ConvertI32S);
        h.f32_store(0);
        h.end();

        out.push((SetDash, h));
    }
    // SelectOutputs(scratch, sp, out_ptr, outputs): copy the last `outputs`
    // numeric (non-tagged) stack words in order, zero-padding if fewer.
    {
        let mut h = Hb::new(4);
        let entries = h.local(ValType::I32);
        let total = h.local(ValType::I32);
        let i = h.local(ValType::I32);
        let word = h.local(ValType::I32);
        let skip = h.local(ValType::I32);
        let out_index = h.local(ValType::I32);

        h.get(1);
        h.i32c(2);
        h.shr_u();
        h.set(entries);

        // Count numeric words (tagged words are not numeric).
        h.i32c(0);
        h.set(i);
        h.i32c(0);
        h.set(total);
        h.block();
        h.loop_();
        h.get(i);
        h.get(entries);
        h.ge_s();
        h.br_if(1);
        h.get(0);
        h.get(i);
        h.i32c(4);
        h.mul();
        h.add();
        h.load(0);
        h.set(word);
        h.is_scalar_word(word);
        h.if_empty();
        h.get(total);
        h.i32c(1);
        h.add();
        h.set(total);
        h.end();
        h.get(i);
        h.i32c(1);
        h.add();
        h.set(i);
        h.br(0);
        h.end();
        h.end();

        // skip = total > outputs ? total - outputs : 0
        h.get(total);
        h.get(3);
        h.gt_s();
        h.body
            .push(Instruction::If(BlockType::Result(ValType::I32)));
        h.get(total);
        h.get(3);
        h.sub();
        h.else_();
        h.i32c(0);
        h.end();
        h.set(skip);

        h.i32c(0);
        h.set(i);
        h.i32c(0);
        h.set(out_index);
        h.block();
        h.loop_();
        h.get(i);
        h.get(entries);
        h.ge_s();
        h.br_if(1);
        h.get(0);
        h.get(i);
        h.i32c(4);
        h.mul();
        h.add();
        h.load(0);
        h.set(word);
        h.is_scalar_word(word);
        h.if_empty();
        h.get(skip);
        h.i32c(0);
        h.gt_s();
        h.if_empty();
        h.get(skip);
        h.i32c(1);
        h.sub();
        h.set(skip);
        h.else_();
        h.get(out_index);
        h.get(3);
        h.lt_s();
        h.if_empty();
        h.get(2);
        h.get(out_index);
        h.i32c(4);
        h.mul();
        h.add();
        h.get(word);
        h.call(Helper::UnboxNumber);
        h.store(0);
        h.get(out_index);
        h.i32c(1);
        h.add();
        h.set(out_index);
        h.end();
        h.end();
        h.end();
        h.get(i);
        h.i32c(1);
        h.add();
        h.set(i);
        h.br(0);
        h.end();
        h.end();

        // Zero-pad remaining output slots.
        h.block();
        h.loop_();
        h.get(out_index);
        h.get(3);
        h.ge_s();
        h.br_if(1);
        h.get(2);
        h.get(out_index);
        h.i32c(4);
        h.mul();
        h.add();
        h.i32c(0);
        h.store(0);
        h.get(out_index);
        h.i32c(1);
        h.add();
        h.set(out_index);
        h.br(0);
        h.end();
        h.end();

        out.push((SelectOutputs, h));
    }
    // LoopProc(scratch, sp, proc_id) -> sp. Drives a dynamic `loop` body via
    // CallProc and consumes an EXIT_TARGET targeted at this loop.
    {
        let mut h = Hb::new(3);
        let my_depth = h.local(ValType::I32);
        let decrement = |h: &mut Hb| {
            h.body.push(Instruction::GlobalGet(LOOP_DEPTH_GLOBAL));
            h.i32c(1);
            h.sub();
            h.body.push(Instruction::GlobalSet(LOOP_DEPTH_GLOBAL));
        };
        h.body.push(Instruction::GlobalGet(LOOP_DEPTH_GLOBAL));
        h.i32c(1);
        h.add();
        h.set(my_depth);
        h.get(my_depth);
        h.body.push(Instruction::GlobalSet(LOOP_DEPTH_GLOBAL));
        h.block();
        h.loop_();
        h.get(0);
        h.get(1);
        h.get(2);
        h.body.push(Instruction::Call(Helper::CallProc.index()));
        h.set(1);
        for global in [STOP_SAMPLE_GLOBAL, RUNTIME_ERROR_GLOBAL] {
            h.body.push(Instruction::GlobalGet(global));
            h.i32c(0);
            h.ne();
            h.if_empty();
            decrement(&mut h);
            h.get(1);
            h.return_();
            h.end();
        }
        h.body.push(Instruction::GlobalGet(EXIT_TARGET_GLOBAL));
        h.i32c(0);
        h.ne();
        h.if_empty();
        h.body.push(Instruction::GlobalGet(EXIT_TARGET_GLOBAL));
        h.get(my_depth);
        h.eq();
        h.if_empty();
        h.i32c(0);
        h.body.push(Instruction::GlobalSet(EXIT_TARGET_GLOBAL));
        h.end();
        decrement(&mut h);
        h.get(1);
        h.return_();
        h.end();
        h.br(0);
        h.end();
        h.end();
        decrement(&mut h);
        h.get(1);
        out.push((LoopProc, h));
    }
    out.push((
        ExecName,
        build_exec_name_helper(program, op_targets, page_protocol, false),
    ));
    // DeepSnapshot(word) -> word. Recursively clones arrays/dicts/strings to
    // match VM Value::snapshot semantics for forall; a depth cap makes cycles
    // a deterministic runtime error instead of unbounded recursion.
    {
        let mut h = Hb::new(1);
        let word = h.local(ValType::I32);
        let typ = h.local(ValType::I32);
        let len = h.local(ValType::I32);
        let i = h.local(ValType::I32);
        let clone = h.local(ValType::I32);
        let entry = h.local(ValType::I32);
        let child = h.local(ValType::I32);
        let val = h.local(ValType::I32);
        let name_id = h.local(ValType::I32);

        h.get(0);
        h.set(word);
        h.is_tagged(word);
        h.eqz();
        h.if_empty();
        h.get(word);
        h.return_();
        h.end();
        h.get(word);
        h.i32c(TAG_TYPE_SHIFT as i32);
        h.shr_u();
        h.i32c(TAG_TYPE_MASK as i32);
        h.and();
        h.set(typ);

        // String: copy bytes.
        h.get(typ);
        h.i32c(TAG_STRING as i32);
        h.eq();
        h.if_empty();
        h.heap_base();
        h.payload_of(word);
        h.add();
        h.load(4);
        h.set(len);
        h.get(len);
        h.call(NewString);
        h.set(clone);
        h.i32c(0);
        h.set(i);
        h.block();
        h.loop_();
        h.get(i);
        h.get(len);
        h.ge_s();
        h.br_if(1);
        h.heap_base();
        h.get(clone);
        h.add();
        h.i32c(8);
        h.add();
        h.get(i);
        h.i32c(4);
        h.mul();
        h.add();
        h.heap_base();
        h.payload_of(word);
        h.add();
        h.i32c(8);
        h.add();
        h.get(i);
        h.i32c(4);
        h.mul();
        h.add();
        h.load(0);
        h.store(0);
        h.get(i);
        h.i32c(1);
        h.add();
        h.set(i);
        h.br(0);
        h.end();
        h.end();
        h.get(clone);
        h.i32c(TAG_STRING_BASE as i32);
        h.or();
        h.return_();
        h.end();

        // Array: clone the element words recursively.
        h.get(typ);
        h.i32c(TAG_ARRAY as i32);
        h.eq();
        h.if_empty();
        h.body.push(Instruction::GlobalGet(SNAPSHOT_DEPTH_GLOBAL));
        h.i32c(MAX_SNAPSHOT_DEPTH as i32);
        h.ge_s();
        h.if_empty();
        h.i32c(EVAL_ERROR_RECURSION_DEPTH);
        h.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
        h.get(word);
        h.return_();
        h.end();
        h.body.push(Instruction::GlobalGet(SNAPSHOT_DEPTH_GLOBAL));
        h.i32c(1);
        h.add();
        h.body.push(Instruction::GlobalSet(SNAPSHOT_DEPTH_GLOBAL));
        h.heap_base();
        h.payload_of(word);
        h.add();
        h.load(4);
        h.set(len);
        h.get(len);
        h.i32c(2);
        h.add();
        h.call(Alloc);
        h.set(clone);
        h.heap_base();
        h.get(clone);
        h.add();
        h.i32c(KIND_ARRAY as i32);
        h.store(0);
        h.heap_base();
        h.get(clone);
        h.add();
        h.get(len);
        h.store(4);
        h.i32c(0);
        h.set(i);
        h.block();
        h.loop_();
        h.get(i);
        h.get(len);
        h.ge_s();
        h.br_if(1);
        h.heap_base();
        h.payload_of(word);
        h.add();
        h.i32c(8);
        h.add();
        h.get(i);
        h.i32c(4);
        h.mul();
        h.add();
        h.load(0);
        h.set(child);
        h.get(child);
        h.call(DeepSnapshot);
        h.set(child);
        h.heap_base();
        h.get(clone);
        h.add();
        h.i32c(8);
        h.add();
        h.get(i);
        h.i32c(4);
        h.mul();
        h.add();
        h.get(child);
        h.store(0);
        h.get(i);
        h.i32c(1);
        h.add();
        h.set(i);
        h.br(0);
        h.end();
        h.end();
        h.body.push(Instruction::GlobalGet(SNAPSHOT_DEPTH_GLOBAL));
        h.i32c(1);
        h.sub();
        h.body.push(Instruction::GlobalSet(SNAPSHOT_DEPTH_GLOBAL));
        h.get(clone);
        h.i32c(TAG_ARRAY_BASE as i32);
        h.or();
        h.return_();
        h.end();

        // Dict: clone values recursively through DictUpsert.
        h.get(typ);
        h.i32c(TAG_DICT as i32);
        h.eq();
        h.if_empty();
        h.body.push(Instruction::GlobalGet(SNAPSHOT_DEPTH_GLOBAL));
        h.i32c(MAX_SNAPSHOT_DEPTH as i32);
        h.ge_s();
        h.if_empty();
        h.i32c(EVAL_ERROR_RECURSION_DEPTH);
        h.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
        h.get(word);
        h.return_();
        h.end();
        h.body.push(Instruction::GlobalGet(SNAPSHOT_DEPTH_GLOBAL));
        h.i32c(1);
        h.add();
        h.body.push(Instruction::GlobalSet(SNAPSHOT_DEPTH_GLOBAL));
        h.heap_base();
        h.payload_of(word);
        h.add();
        h.load(12);
        h.call(NewDictCapacity);
        h.set(clone);
        h.heap_base();
        h.payload_of(word);
        h.add();
        h.load(8);
        h.set(entry);
        h.block();
        h.loop_();
        h.get(entry);
        h.i32c(0);
        h.eq();
        h.br_if(1);
        h.heap_base();
        h.get(entry);
        h.add();
        h.load(4);
        h.set(name_id);
        h.heap_base();
        h.get(entry);
        h.add();
        h.load(8);
        h.set(val);
        h.get(val);
        h.call(DeepSnapshot);
        h.set(val);
        h.get(clone);
        h.get(name_id);
        h.get(val);
        h.call(DictUpsert);
        h.heap_base();
        h.get(entry);
        h.add();
        h.load(0);
        h.set(entry);
        h.br(0);
        h.end();
        h.end();
        h.body.push(Instruction::GlobalGet(SNAPSHOT_DEPTH_GLOBAL));
        h.i32c(1);
        h.sub();
        h.body.push(Instruction::GlobalSet(SNAPSHOT_DEPTH_GLOBAL));
        h.get(clone);
        h.i32c(TAG_DICT_BASE as i32);
        h.or();
        h.return_();
        h.end();

        h.get(word);
        out.push((DeepSnapshot, h));
    }
    out.push((FontInfo, build_font_info_helper(fonts)));
    out.push((FontWidth, build_font_width_helper(fonts)));
    out.push((FontOriginX, build_font_origin_x_helper(fonts)));
    out.push((FontOriginY, build_font_origin_y_helper(fonts)));
    out.push((Show, build_show_helper(fonts)));
    out.push((ShowImage, build_show_image_helper()));
    out.push((SetFont, build_setfont_helper(program, fonts)));
    out.push((
        ExecDynamicName,
        build_exec_name_helper(program, op_targets, page_protocol, true),
    ));
    out.push((BlendMode, build_blend_mode_helper(program)));
    out.push((ImageHash, build_image_hash_helper()));
    // UnboxNumber(word) -> f32 bits with tagged booleans mapped to 1.0/0.0.
    {
        let mut h = Hb::new(1);
        h.word_to_number_bits(0);
        out.push((UnboxNumber, h));
    }

    // StringPrefix(word, len) -> tagged string word.  Copies the first `len`
    // bytes of a JIT heap string into a fresh string object.
    {
        let mut h = Hb::new(2);
        let src = h.local(ValType::I32);
        let dst = h.local(ValType::I32);
        let count = h.local(ValType::I32);
        let limit = h.local(ValType::I32);
        let index = h.local(ValType::I32);
        let byte = h.local(ValType::I32);
        h.is_type(0, TAG_STRING);
        h.eqz();
        h.if_empty();
        h.i32c(NULL_WORD as i32);
        h.return_();
        h.end();
        h.payload_of(0);
        h.set(src);
        h.get(1);
        h.i32c(0);
        h.lt_s();
        h.if_empty();
        h.i32c(0);
        h.set(1);
        h.end();
        h.get(src);
        h.set(limit);
        h.rel(limit);
        h.load(4);
        h.set(limit);
        h.get(1);
        h.get(limit);
        h.gt_u();
        h.if_empty();
        h.get(limit);
        h.set(1);
        h.end();
        h.get(1);
        h.set(count);
        h.get(count);
        h.call(NewString);
        h.set(dst);
        h.i32c(0);
        h.set(index);
        h.block();
        h.loop_();
        h.get(index);
        h.get(count);
        h.ge_u();
        h.br_if(1);
        h.rel(src);
        h.get(index);
        h.i32c(4);
        h.mul();
        h.add();
        h.load(8);
        h.set(byte);
        h.rel(dst);
        h.get(index);
        h.i32c(4);
        h.mul();
        h.add();
        h.get(byte);
        h.store(8);
        h.get(index);
        h.i32c(1);
        h.add();
        h.set(index);
        h.br(0);
        h.end();
        h.end();
        h.get(dst);
        h.i32c(TAG_STRING_BASE as i32);
        h.or();
        out.push((StringPrefix, h));
    }
    // CallProc(scratch, sp, proc_id) -> sp.  Dispatches to compiled procedure
    // helper functions with a bounded recursion depth.
    {
        let mut h = Hb::new(3);
        let result = h.local(ValType::I32);
        h.body.push(Instruction::GlobalGet(EXEC_DEPTH_GLOBAL));
        h.i32c(MAX_PROC_CALL_DEPTH as i32);
        h.ge_s();
        h.if_empty();
        h.i32c(EVAL_ERROR_RECURSION_DEPTH);
        h.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
        h.get(1);
        h.return_();
        h.end();
        h.body.push(Instruction::GlobalGet(EXEC_DEPTH_GLOBAL));
        h.i32c(1);
        h.add();
        h.body.push(Instruction::GlobalSet(EXEC_DEPTH_GLOBAL));
        let first_proc = Helper::CallProc.index() + 1 + helper_extra;
        for (ordinal, proc_id) in proc_targets.iter().enumerate() {
            h.get(2);
            h.i32c(*proc_id as i32);
            h.eq();
            h.if_empty();
            h.get(0);
            h.get(1);
            h.i32c(0);
            h.i32c(0);
            h.body.push(Instruction::Call(first_proc + ordinal as u32));
            h.set(result);
            h.body.push(Instruction::GlobalGet(EXEC_DEPTH_GLOBAL));
            h.i32c(1);
            h.sub();
            h.body.push(Instruction::GlobalSet(EXEC_DEPTH_GLOBAL));
            h.get(result);
            h.return_();
            h.end();
        }
        h.body.push(Instruction::GlobalGet(EXEC_DEPTH_GLOBAL));
        h.i32c(1);
        h.sub();
        h.body.push(Instruction::GlobalSet(EXEC_DEPTH_GLOBAL));
        h.get(1);
        out.push((CallProc, h));
    }

    if helper_extra != 0 {
        let last_helper = Helper::CallProc.index();
        for (_, hb) in &mut out {
            for instruction in &mut hb.body {
                if let Instruction::Call(target) = instruction {
                    if *target >= 8 && *target <= last_helper {
                        *target += helper_extra;
                    }
                }
            }
        }
    }

    out
}

fn hb_store_blend_mode(h: &mut Hb, value: f32) {
    h.get(0);
    h.i32c(
        (STATE_BASE_OFFSET + STATE_HOST_OFFSET + HostRegister::BlendMode.index() as u32 * 4) as i32,
    );
    h.add();
    h.f32c(value);
    h.f32_store(0);
}

fn build_blend_mode_helper(program: &PsProgram) -> Hb {
    const BLEND_NAMES: [&[u8]; 15] = [
        b"Multiply",
        b"Screen",
        b"Overlay",
        b"Darken",
        b"Lighten",
        b"ColorDodge",
        b"ColorBurn",
        b"HardLight",
        b"SoftLight",
        b"Difference",
        b"Exclusion",
        b"Hue",
        b"Saturation",
        b"Color",
        b"Luminosity",
    ];
    let mut h = Hb::new(3);
    let sp = h.local(ValType::I32);
    let word = h.local(ValType::I32);
    let tag = h.local(ValType::I32);
    let rel = h.local(ValType::I32);
    let len = h.local(ValType::I32);
    h.get(1);
    h.set(sp);
    h.get(sp);
    h.i32c(4);
    h.lt_u();
    h.if_empty();
    h.get(2);
    h.if_empty();
    h.i32c(EVAL_ERROR_TYPE);
    h.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
    h.end();
    hb_store_blend_mode(&mut h, 0.0);
    h.get(sp);
    h.return_();
    h.end();
    h.get(sp);
    h.i32c(4);
    h.sub();
    h.set(sp);
    h.get(0);
    h.get(sp);
    h.add();
    h.load(0);
    h.set(word);
    h.is_numeric_word(word);
    h.if_empty();
    let value = h.local(ValType::F32);
    h.get(word);
    h.body.push(Instruction::F32ReinterpretI32);
    h.f32c(0.0);
    h.f32_max();
    h.set(value);
    h.get(0);
    h.i32c(
        (STATE_BASE_OFFSET + STATE_HOST_OFFSET + HostRegister::BlendMode.index() as u32 * 4) as i32,
    );
    h.add();
    h.get(value);
    h.f32_store(0);
    h.get(sp);
    h.return_();
    h.end();
    h.is_tagged(word);
    h.if_empty();
    h.get(word);
    h.i32c(TAG_TYPE_SHIFT as i32);
    h.shr_u();
    h.i32c(TAG_TYPE_MASK as i32);
    h.and();
    h.set(tag);
    h.get(tag);
    h.i32c(TAG_NAME as i32);
    h.eq();
    h.if_empty();
    let mut name_id = 0u32;
    while let Some(name) = program.name(name_id) {
        let code = torcular_display::BlendMode::from_pdf_name(name.as_bytes()) as u8 as f32;
        if code != 0.0 {
            h.get(word);
            h.i32c(PAYLOAD_MASK as i32);
            h.and();
            h.i32c(name_id as i32);
            h.eq();
            h.if_empty();
            hb_store_blend_mode(&mut h, code);
            h.get(sp);
            h.return_();
            h.end();
        }
        name_id += 1;
    }
    hb_store_blend_mode(&mut h, 0.0);
    h.get(sp);
    h.return_();
    h.end();
    h.get(tag);
    h.i32c(TAG_STRING as i32);
    h.eq();
    h.if_empty();
    h.get(word);
    h.i32c(PAYLOAD_MASK as i32);
    h.and();
    h.set(rel);
    h.rel(rel);
    h.load(4);
    h.set(len);
    for name in BLEND_NAMES {
        let code = torcular_display::BlendMode::from_pdf_name(name) as u8 as f32;
        h.get(len);
        h.i32c(name.len() as i32);
        h.eq();
        h.if_empty();
        for (index, byte) in name.iter().enumerate() {
            h.rel(rel);
            h.load(8 + index as u32 * 4);
            h.i32c(i32::from(*byte));
            h.eq();
            if index > 0 {
                h.and();
            }
        }
        h.if_empty();
        hb_store_blend_mode(&mut h, code);
        h.get(sp);
        h.return_();
        h.end();
        h.end();
    }
    hb_store_blend_mode(&mut h, 0.0);
    h.get(sp);
    h.return_();
    h.end();
    h.get(2);
    h.if_empty();
    h.i32c(EVAL_ERROR_TYPE);
    h.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
    h.end();
    hb_store_blend_mode(&mut h, 0.0);
    h.get(sp);
    h.return_();
    h.end();
    h.get(2);
    h.if_empty();
    h.i32c(EVAL_ERROR_TYPE);
    h.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
    h.end();
    hb_store_blend_mode(&mut h, 0.0);
    h.get(sp);
    h
}

fn build_exec_name_helper(
    program: &PsProgram,
    op_targets: &[(u32, u32)],
    page_protocol: bool,
    include_builtins: bool,
) -> Hb {
    let mut h = Hb::new(3);
    let dict = h.local(ValType::I32);
    let value = h.local(ValType::I32);
    h.get(2);
    h.call(Helper::Where);
    h.set(dict);
    h.get(dict);
    h.i32c(0);
    h.ne();
    h.if_empty();
    h.get(dict);
    h.get(2);
    h.call(Helper::DictGet);
    h.set(value);
    h.is_type(value, TAG_PROC);
    h.if_empty();
    h.get(0);
    h.get(1);
    h.payload_of(value);
    h.body.push(Instruction::Call(Helper::CallProc.index()));
    h.return_();
    h.end();
    h.get(0);
    h.get(1);
    h.add();
    h.get(value);
    h.store(0);
    h.get(1);
    h.i32c(4);
    h.add();
    h.return_();
    h.end();
    if include_builtins {
        let mut name_id = 0u32;
        let mut show_image_id = None;
        while let Some(name) = program.name(name_id) {
            if name == "showimageid" {
                show_image_id = Some(name_id);
                break;
            }
            name_id += 1;
        }
        if let Some(show_image_id) = show_image_id {
            h.get(2);
            h.i32c(show_image_id as i32);
            h.eq();
            h.if_empty();
            h.get(0);
            h.get(1);
            h.i32c(i32::from(page_protocol));
            h.body.push(Instruction::Call(Helper::ShowImage.index()));
            h.return_();
            h.end();
        }
    }
    for (target_id, function) in op_targets {
        h.get(2);
        h.i32c(*target_id as i32);
        h.eq();
        h.if_empty();
        h.get(0);
        h.get(1);
        h.i32c(0);
        h.i32c(0);
        h.body.push(Instruction::Call(*function));
        h.return_();
        h.end();
    }
    if page_protocol {
        h.i32c(EVAL_ERROR_UNDEFINED);
        h.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
    }
    h.get(1);
    h
}

fn hb_image_hash_mix_const(h: &mut Hb, hash: u32, value: u32) {
    h.get(hash);
    h.i32c(value as i32);
    h.body.push(Instruction::I32Xor);
    h.i32c(IMAGE_HASH_PRIME as i32);
    h.mul();
    h.set(hash);
}

fn hb_image_hash_mix_local(h: &mut Hb, hash: u32, value: u32) {
    h.get(hash);
    h.get(value);
    h.body.push(Instruction::I32Xor);
    h.i32c(IMAGE_HASH_PRIME as i32);
    h.mul();
    h.set(hash);
}

fn build_image_hash_helper() -> Hb {
    let mut h = Hb::new(2);
    let hash = h.local(ValType::I32);
    let typ = h.local(ValType::I32);
    let payload = h.local(ValType::I32);
    let len = h.local(ValType::I32);
    let idx = h.local(ValType::I32);
    let entry = h.local(ValType::I32);
    let acc = h.local(ValType::I32);
    let name = h.local(ValType::I32);
    let val = h.local(ValType::I32);
    let entry_hash = h.local(ValType::I32);
    let value_hash = h.local(ValType::I32);
    let bool_value = h.local(ValType::I32);

    h.get(1);
    h.i32c(IMAGE_HASH_DEPTH_LIMIT as i32);
    h.gt_s();
    h.if_empty();
    h.i32c(IMAGE_HASH_DEPTH_VALUE as i32);
    h.return_();
    h.end();

    h.i32c(IMAGE_HASH_OFFSET as i32);
    h.set(hash);

    h.get(0);
    h.i32c(TAG_MASK as i32);
    h.and();
    h.i32c(TAG_BASE as i32);
    h.eq();
    h.if_empty();
    h.get(0);
    h.i32c(TAG_TYPE_SHIFT as i32);
    h.shr_u();
    h.i32c(TAG_TYPE_MASK as i32);
    h.and();
    h.set(typ);
    h.get(0);
    h.i32c(PAYLOAD_MASK as i32);
    h.and();
    h.set(payload);

    // Boolean.
    h.get(typ);
    h.i32c(TAG_BOOL as i32);
    h.eq();
    h.if_empty();
    hb_image_hash_mix_const(&mut h, hash, 0x02);
    h.get(payload);
    h.i32c(BOOL_TRUE_PAYLOAD as i32);
    h.eq();
    h.body
        .push(Instruction::If(BlockType::Result(ValType::I32)));
    h.i32c(1);
    h.else_();
    h.get(payload);
    h.i32c(BOOL_FALSE_PAYLOAD as i32);
    h.eq();
    h.body
        .push(Instruction::If(BlockType::Result(ValType::I32)));
    h.i32c(0);
    h.else_();
    h.get(payload);
    h.end();
    h.end();
    h.set(bool_value);
    hb_image_hash_mix_local(&mut h, hash, bool_value);
    h.get(hash);
    h.return_();
    h.end();

    // Name.
    h.get(typ);
    h.i32c(TAG_NAME as i32);
    h.eq();
    h.if_empty();
    hb_image_hash_mix_const(&mut h, hash, 0x03);
    hb_image_hash_mix_local(&mut h, hash, payload);
    h.get(hash);
    h.return_();
    h.end();

    // Null.
    h.get(typ);
    h.i32c(TAG_NULL as i32);
    h.eq();
    h.if_empty();
    hb_image_hash_mix_const(&mut h, hash, 0x07);
    h.get(hash);
    h.return_();
    h.end();

    // String.
    h.get(typ);
    h.i32c(TAG_STRING as i32);
    h.eq();
    h.if_empty();
    hb_image_hash_mix_const(&mut h, hash, 0x04);
    h.heap_base();
    h.get(payload);
    h.add();
    h.load(4);
    h.set(len);
    hb_image_hash_mix_local(&mut h, hash, len);
    h.i32c(0);
    h.set(idx);
    h.block();
    h.loop_();
    h.get(idx);
    h.get(len);
    h.ge_s();
    h.br_if(1);
    h.heap_base();
    h.get(payload);
    h.add();
    h.get(idx);
    h.i32c(4);
    h.mul();
    h.add();
    h.load(8);
    h.set(val);
    hb_image_hash_mix_local(&mut h, hash, val);
    h.get(idx);
    h.i32c(1);
    h.add();
    h.set(idx);
    h.br(0);
    h.end();
    h.end();
    h.get(hash);
    h.return_();
    h.end();

    // Array.
    h.get(typ);
    h.i32c(TAG_ARRAY as i32);
    h.eq();
    h.if_empty();
    hb_image_hash_mix_const(&mut h, hash, 0x05);
    h.heap_base();
    h.get(payload);
    h.add();
    h.load(4);
    h.set(len);
    hb_image_hash_mix_local(&mut h, hash, len);
    h.i32c(0);
    h.set(idx);
    h.block();
    h.loop_();
    h.get(idx);
    h.get(len);
    h.ge_s();
    h.br_if(1);
    h.heap_base();
    h.get(payload);
    h.add();
    h.get(idx);
    h.i32c(4);
    h.mul();
    h.add();
    h.load(8);
    h.set(val);
    h.get(val);
    h.get(1);
    h.i32c(1);
    h.add();
    h.body.push(Instruction::Call(Helper::ImageHash.index()));
    h.set(value_hash);
    hb_image_hash_mix_local(&mut h, hash, value_hash);
    h.get(idx);
    h.i32c(1);
    h.add();
    h.set(idx);
    h.br(0);
    h.end();
    h.end();
    h.get(hash);
    h.return_();
    h.end();

    // Dictionary (entry order independent).
    h.get(typ);
    h.i32c(TAG_DICT as i32);
    h.eq();
    h.if_empty();
    hb_image_hash_mix_const(&mut h, hash, 0x06);
    h.heap_base();
    h.get(payload);
    h.add();
    h.load(4);
    h.set(len);
    hb_image_hash_mix_local(&mut h, hash, len);
    h.i32c(0);
    h.set(acc);
    h.heap_base();
    h.get(payload);
    h.add();
    h.load(8);
    h.set(entry);
    h.block();
    h.loop_();
    h.get(entry);
    h.i32c(0);
    h.eq();
    h.br_if(1);
    h.heap_base();
    h.get(entry);
    h.add();
    h.load(4);
    h.set(name);
    h.heap_base();
    h.get(entry);
    h.add();
    h.load(8);
    h.set(val);
    h.i32c(IMAGE_HASH_OFFSET as i32);
    h.get(name);
    h.body.push(Instruction::I32Xor);
    h.i32c(IMAGE_HASH_PRIME as i32);
    h.mul();
    h.set(entry_hash);
    h.get(val);
    h.get(1);
    h.i32c(1);
    h.add();
    h.body.push(Instruction::Call(Helper::ImageHash.index()));
    h.set(value_hash);
    h.get(entry_hash);
    h.get(value_hash);
    h.body.push(Instruction::I32Xor);
    h.i32c(IMAGE_HASH_PRIME as i32);
    h.mul();
    h.set(entry_hash);
    h.get(acc);
    h.get(entry_hash);
    h.add();
    h.set(acc);
    h.heap_base();
    h.get(entry);
    h.add();
    h.load(0);
    h.set(entry);
    h.br(0);
    h.end();
    h.end();
    hb_image_hash_mix_local(&mut h, hash, acc);
    h.get(hash);
    h.return_();
    h.end();

    // Save/Proc/other tagged values.
    h.get(typ);
    h.i32c(0x08);
    h.add();
    h.set(value_hash);
    hb_image_hash_mix_local(&mut h, hash, value_hash);
    hb_image_hash_mix_local(&mut h, hash, payload);
    h.get(hash);
    h.return_();
    h.else_();

    // Raw scalar number bits.
    hb_image_hash_mix_const(&mut h, hash, 0x01);
    hb_image_hash_mix_local(&mut h, hash, 0);
    h.get(hash);
    h.return_();
    h.end();
    h.i32c(0);
    h
}

fn build_show_image_helper() -> Hb {
    let mut h = Hb::new(3);
    let state = h.local(ValType::I32);
    let word = h.local(ValType::I32);
    let id = h.local(ValType::I32);
    let id_f32 = h.local(ValType::F32);
    let command_count = h.local(ValType::I32);
    let command_base = h.local(ValType::I32);

    h.get(0);
    h.i32c(STATE_BASE_OFFSET as i32);
    h.add();
    h.set(state);

    h.f32c(0.0);
    h.set(id_f32);
    h.get(1);
    h.i32c(4);
    h.ge_s();
    h.if_empty();
    h.get(1);
    h.i32c(4);
    h.sub();
    h.set(1);
    h.get(0);
    h.get(1);
    h.add();
    h.load(0);
    h.set(word);
    h.is_scalar_word(word);
    h.if_empty();
    h.get(word);
    h.call(Helper::UnboxNumber);
    h.f32_reinterpret_i32();
    h.set(id_f32);
    h.else_();
    h.get(2);
    h.i32c(0);
    h.ne();
    h.if_empty();
    h.i32c(EVAL_ERROR_TYPE);
    h.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
    h.get(1);
    h.return_();
    h.end();
    h.end();
    h.else_();
    h.get(2);
    h.i32c(0);
    h.ne();
    h.if_empty();
    h.i32c(EVAL_ERROR_TYPE);
    h.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
    h.get(1);
    h.return_();
    h.end();
    h.end();

    h.get(id_f32);
    h.f32c(0.0);
    h.f32_max();
    h.f32_trunc();
    h.i32_trunc_sat_f32_u();
    h.set(id);
    h.get(id);
    h.f32_convert_i32_u();
    h.set(id_f32);

    h.get(state);
    h.load(STATE_COMMAND_COUNT_OFFSET);
    h.set(command_count);
    h.get(command_count);
    h.i32c(JIT_HOST_COMMAND_CAPACITY as i32);
    h.lt_u();
    h.if_empty();
    h.get(state);
    h.i32c(STATE_COMMAND_BASE_OFFSET as i32);
    h.add();
    h.get(command_count);
    h.i32c(HOST_COMMAND_BYTES as i32);
    h.mul();
    h.add();
    h.set(command_base);
    h.get(command_base);
    h.i32c((u32::from(HostCommandOpcode::ShowImage as u16) | (8u32 << 16)) as i32);
    h.store(0);
    h.get(command_base);
    h.get(id_f32);
    h.f32_store(4);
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
        h.get(command_base);
        h.get(state);
        h.f32_load(STATE_CONTEXT_OFFSET + register.index() as u32 * 4);
        h.f32_store(4 + (slot as u32 + 1) * 4);
    }
    h.get(command_base);
    h.f32c(0.0);
    h.f32_store(4 + 7 * 4);
    h.get(state);
    h.get(command_count);
    h.i32c(1);
    h.add();
    h.store(STATE_COMMAND_COUNT_OFFSET);
    h.else_();
    h.i32c(EVAL_ERROR_COMMAND_QUEUE);
    h.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
    h.get(1);
    h.return_();
    h.end();
    h.get(1);
    h
}

fn host_state_f32_offset(register: HostRegister) -> u32 {
    STATE_HOST_OFFSET + register.index() as u32 * 4
}

fn helper_program_name_id(program: &PsProgram, target: &str) -> Option<u32> {
    let mut name_id = 0u32;
    while let Some(name) = program.name(name_id) {
        if name == target {
            return Some(name_id);
        }
        name_id += 1;
    }
    None
}

fn emit_helper_positive_trunc_f32(h: &mut Hb, source: u32, destination: u32) {
    h.get(source);
    h.f32c(0.0);
    h.f32_gt();
    h.body
        .push(Instruction::If(BlockType::Result(ValType::F32)));
    h.get(source);
    h.else_();
    h.f32c(0.0);
    h.end();
    h.f32_trunc();
    h.set(destination);
}

fn emit_helper_store_text_font(h: &mut Hb, id_f32: u32) {
    let host_offset =
        STATE_BASE_OFFSET + STATE_HOST_OFFSET + HostRegister::TextFont.index() as u32 * 4;
    h.get(0);
    h.i32c(host_offset as i32);
    h.add();
    h.get(id_f32);
    h.f32_store(0);
    let presence_offset = STATE_BASE_OFFSET + STATE_TEXT_PRESENCE_OFFSET;
    h.get(0);
    h.i32c(presence_offset as i32);
    h.add();
    h.get(0);
    h.i32c(presence_offset as i32);
    h.add();
    h.load(0);
    h.i32c(host_text_bit(HostRegister::TextFont) as i32);
    h.or();
    h.store(0);
}

fn build_setfont_helper(program: &PsProgram, fonts: &BakedFonts) -> Hb {
    let mut h = Hb::new(3);
    let sp = h.local(ValType::I32);
    let word = h.local(ValType::I32);
    let id_f32 = h.local(ValType::F32);
    let id_u32 = h.local(ValType::I32);
    let dict_rel = h.local(ValType::I32);
    let entry = h.local(ValType::I32);
    let code_entry = h.local(ValType::I32);
    let code_f32 = h.local(ValType::F32);
    let code_i = h.local(ValType::I32);
    let font_id_name = helper_program_name_id(program, "FontId");
    let code_bytes_name = helper_program_name_id(program, "CodeBytes");
    let code_length_name = helper_program_name_id(program, "CodeLength");

    h.get(1);
    h.set(sp);

    h.get(sp);
    h.i32c(4);
    h.lt_u();
    h.if_empty();
    h.get(2);
    h.i32c(0);
    h.ne();
    h.if_empty();
    h.i32c(EVAL_ERROR_TYPE);
    h.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
    h.end();
    h.get(sp);
    h.return_();
    h.end();

    h.get(sp);
    h.i32c(4);
    h.sub();
    h.set(sp);
    h.get(0);
    h.get(sp);
    h.add();
    h.load(0);
    h.set(word);

    h.is_numeric_word(word);
    h.if_empty();
    h.get(word);
    h.f32_reinterpret_i32();
    h.set(id_f32);
    emit_helper_positive_trunc_f32(&mut h, id_f32, id_f32);
    emit_helper_store_text_font(&mut h, id_f32);
    h.get(sp);
    h.return_();
    h.end();

    h.is_type(word, TAG_DICT);
    h.if_empty();
    h.payload_of(word);
    h.set(dict_rel);
    if let Some(font_id_name) = font_id_name {
        h.get(dict_rel);
        h.i32c(font_id_name as i32);
        h.call(Helper::DictFind);
        h.set(entry);
        h.get(entry);
        h.i32c(0);
        h.ne();
        h.if_empty();
        h.heap_base();
        h.get(entry);
        h.add();
        h.load(8);
        h.set(word);
        h.is_scalar_word(word);
        h.if_empty();
        h.get(word);
        h.call(Helper::UnboxNumber);
        h.f32_reinterpret_i32();
        h.set(id_f32);
        emit_helper_positive_trunc_f32(&mut h, id_f32, id_f32);
        emit_helper_store_text_font(&mut h, id_f32);
        h.get(id_f32);
        h.i32_trunc_sat_f32_u();
        h.set(id_u32);
        h.i32c(0);
        h.set(code_entry);
        if let Some(code_bytes_name) = code_bytes_name {
            h.get(dict_rel);
            h.i32c(code_bytes_name as i32);
            h.call(Helper::DictFind);
            h.set(code_entry);
        }
        if let Some(code_length_name) = code_length_name {
            h.get(code_entry);
            h.i32c(0);
            h.eq();
            h.if_empty();
            h.get(dict_rel);
            h.i32c(code_length_name as i32);
            h.call(Helper::DictFind);
            h.set(code_entry);
            h.end();
        }
        h.get(code_entry);
        h.i32c(0);
        h.ne();
        h.if_empty();
        h.heap_base();
        h.get(code_entry);
        h.add();
        h.load(8);
        h.set(word);
        h.is_scalar_word(word);
        h.if_empty();
        h.get(word);
        h.call(Helper::UnboxNumber);
        h.f32_reinterpret_i32();
        h.set(code_f32);
        emit_helper_positive_trunc_f32(&mut h, code_f32, code_f32);
        h.get(code_f32);
        h.i32_trunc_sat_f32_u();
        h.set(code_i);
        h.get(code_i);
        h.i32c(1);
        h.eq();
        h.get(code_i);
        h.i32c(2);
        h.eq();
        h.or();
        h.if_empty();
        for (index, font) in fonts.fonts.iter().enumerate() {
            h.get(id_u32);
            h.i32c(font.id as i32);
            h.eq();
            h.if_empty();
            h.get(code_i);
            h.body
                .push(Instruction::GlobalSet(FONT_CODE_GLOBAL_BASE + index as u32));
            h.end();
        }
        h.end();
        h.end();
        h.end();
        h.end();
        h.end();
    }
    h.get(sp);
    h.return_();
    h.end();

    h.get(2);
    h.i32c(0);
    h.ne();
    h.if_empty();
    h.i32c(EVAL_ERROR_TYPE);
    h.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
    h.end();
    h.get(sp);
    h
}

fn build_font_info_helper(fonts: &BakedFonts) -> Hb {
    let mut h = Hb::new(1);
    for (index, font) in fonts.fonts.iter().enumerate() {
        let packed = (((index as u32) + 1) << 8) | ((font.vertical as u32) << 3);
        h.get(0);
        h.i32c(font.id as i32);
        h.eq();
        h.if_empty();
        h.i32c(packed as i32);
        h.body
            .push(Instruction::GlobalGet(FONT_CODE_GLOBAL_BASE + index as u32));
        h.or();
        h.return_();
        h.end();
    }
    h.i32c(1);
    h
}

fn emit_binary_search_table(
    h: &mut Hb,
    key: u32,
    count: u32,
    offset: u32,
    entry_bytes: u32,
    value_offset: u32,
    multiplier: Option<f32>,
) {
    let lo = h.local(ValType::I32);
    let hi = h.local(ValType::I32);
    let mid = h.local(ValType::I32);
    let addr = h.local(ValType::I32);
    let entry = h.local(ValType::I32);
    h.i32c(0);
    h.set(lo);
    h.i32c(count as i32);
    h.set(hi);
    h.block();
    h.loop_();
    h.get(lo);
    h.get(hi);
    h.ge_u();
    h.br_if(1);
    h.get(lo);
    h.get(hi);
    h.add();
    h.i32c(1);
    h.shr_u();
    h.set(mid);
    h.global_get(FONT_DATA_GLOBAL);
    if offset != 0 {
        h.i32c(offset as i32);
        h.add();
    }
    h.get(mid);
    h.i32c(entry_bytes as i32);
    h.mul();
    h.add();
    h.set(addr);
    h.get(addr);
    h.load(0);
    h.set(entry);
    h.get(entry);
    h.get(key);
    h.lt_u();
    h.if_empty();
    h.get(mid);
    h.i32c(1);
    h.add();
    h.set(lo);
    h.else_();
    h.get(entry);
    h.get(key);
    h.gt_u();
    h.if_empty();
    h.get(mid);
    h.set(hi);
    h.else_();
    h.get(addr);
    h.f32_load(value_offset);
    if let Some(multiplier) = multiplier {
        h.f32c(multiplier);
        h.body.push(Instruction::F32Mul);
    }
    h.return_();
    h.end();
    h.end();
    h.br(0);
    h.end();
    h.end();
}

fn emit_binary_search_runs(h: &mut Hb, key: u32, count: u32, offset: u32) {
    let lo = h.local(ValType::I32);
    let hi = h.local(ValType::I32);
    let mid = h.local(ValType::I32);
    let addr = h.local(ValType::I32);
    let start = h.local(ValType::I32);
    let end = h.local(ValType::I32);
    h.i32c(0);
    h.set(lo);
    h.i32c(count as i32);
    h.set(hi);
    h.block();
    h.loop_();
    h.get(lo);
    h.get(hi);
    h.ge_u();
    h.br_if(1);
    h.get(lo);
    h.get(hi);
    h.add();
    h.i32c(1);
    h.shr_u();
    h.set(mid);
    h.global_get(FONT_DATA_GLOBAL);
    if offset != 0 {
        h.i32c(offset as i32);
        h.add();
    }
    h.get(mid);
    h.i32c(12);
    h.mul();
    h.add();
    h.set(addr);
    h.get(addr);
    h.load(0);
    h.set(start);
    h.get(addr);
    h.load(4);
    h.set(end);
    h.get(key);
    h.get(start);
    h.lt_u();
    h.if_empty();
    h.get(mid);
    h.set(hi);
    h.else_();
    h.get(key);
    h.get(end);
    h.ge_u();
    h.if_empty();
    h.get(mid);
    h.i32c(1);
    h.add();
    h.set(lo);
    h.else_();
    h.get(addr);
    h.f32_load(8);
    h.return_();
    h.end();
    h.end();
    h.br(0);
    h.end();
    h.end();
}

fn build_font_width_helper(fonts: &BakedFonts) -> Hb {
    let mut h = Hb::new(2);
    for (index, font) in fonts.fonts.iter().enumerate() {
        h.get(0);
        h.i32c((index + 1) as i32);
        h.eq();
        h.if_empty();
        if font.widths_len > 0 {
            h.get(1);
            h.i32c(font.widths_len as i32);
            h.lt_u();
            h.if_empty();
            if font.runs_len > 0 {
                emit_binary_search_runs(&mut h, 1, font.runs_len, font.runs_offset);
            }
            h.f32_bits(font.default_bits);
            h.return_();
            h.end();
        }
        if font.overrides_len > 0 {
            emit_binary_search_table(
                &mut h,
                1,
                font.overrides_len,
                font.overrides_offset,
                8,
                4,
                None,
            );
        }
        h.f32_bits(font.default_bits);
        h.return_();
        h.end();
    }
    h.f32c(0.0);
    h
}

fn build_font_origin_x_helper(fonts: &BakedFonts) -> Hb {
    let mut h = Hb::new(2);
    for (index, font) in fonts.fonts.iter().enumerate() {
        h.get(0);
        h.i32c((index + 1) as i32);
        h.eq();
        h.if_empty();
        if font.vertical_origins_len > 0 {
            emit_binary_search_table(
                &mut h,
                1,
                font.vertical_origins_len,
                font.vertical_origins_offset,
                12,
                4,
                None,
            );
        }
        if font.horizontal_width_overrides_len > 0 {
            emit_binary_search_table(
                &mut h,
                1,
                font.horizontal_width_overrides_len,
                font.horizontal_width_overrides_offset,
                8,
                4,
                Some(0.5),
            );
        }
        h.f32_bits(font.default_horizontal_width.to_bits());
        h.f32c(0.5);
        h.body.push(Instruction::F32Mul);
        h.return_();
        h.end();
    }
    h.f32c(0.0);
    h
}

fn build_font_origin_y_helper(fonts: &BakedFonts) -> Hb {
    let mut h = Hb::new(2);
    for (index, font) in fonts.fonts.iter().enumerate() {
        h.get(0);
        h.i32c((index + 1) as i32);
        h.eq();
        h.if_empty();
        if font.vertical_origins_len > 0 {
            emit_binary_search_table(
                &mut h,
                1,
                font.vertical_origins_len,
                font.vertical_origins_offset,
                12,
                8,
                None,
            );
        }
        h.f32_bits(font.default_vertical_origin_y.to_bits());
        h.return_();
        h.end();
    }
    h.f32c(0.0);
    h
}

fn emit_state_f32(h: &mut Hb, state: u32, destination: u32, offset: u32) {
    h.get(state);
    h.f32_load(offset);
    h.set(destination);
}

fn emit_defaulted_state_f32(
    h: &mut Hb,
    state: u32,
    presence: u32,
    destination: u32,
    offset: u32,
    bit: u32,
    default: f32,
) {
    emit_state_f32(h, state, destination, offset);
    h.get(presence);
    h.i32c(bit as i32);
    h.and();
    h.eqz();
    h.get(destination);
    h.f32c(0.0);
    h.f32_eq();
    h.and();
    h.if_empty();
    h.f32c(default);
    h.set(destination);
    h.end();
}

fn build_show_helper(fonts: &BakedFonts) -> Hb {
    let mut h = Hb::new(3);
    let state = h.local(ValType::I32);
    let word = h.local(ValType::I32);
    let string_rel = h.local(ValType::I32);
    let len = h.local(ValType::I32);
    let pos = h.local(ValType::I32);
    let byte = h.local(ValType::I32);
    let chunk_len = h.local(ValType::I32);
    let codespace_font = h.local(ValType::I32);
    let candidate = h.local(ValType::I32);
    let code = h.local(ValType::I32);
    let low = h.local(ValType::I32);
    let packed = h.local(ValType::I32);
    let font_lookup = h.local(ValType::I32);
    let font_index = h.local(ValType::I32);
    let code_bytes = h.local(ValType::I32);
    let vertical = h.local(ValType::I32);
    let presence = h.local(ValType::I32);
    let command_count = h.local(ValType::I32);
    let command_base = h.local(ValType::I32);
    let second_base = h.local(ValType::I32);
    let font_command = h.local(ValType::F32);
    let size = h.local(ValType::F32);
    let scale = h.local(ValType::F32);
    let char_spacing = h.local(ValType::F32);
    let word_spacing = h.local(ValType::F32);
    let matrix_a = h.local(ValType::F32);
    let matrix_b = h.local(ValType::F32);
    let matrix_c = h.local(ValType::F32);
    let matrix_d = h.local(ValType::F32);
    let matrix_e = h.local(ValType::F32);
    let matrix_f = h.local(ValType::F32);
    let paint_e = h.local(ValType::F32);
    let paint_f = h.local(ValType::F32);
    let origin_x = h.local(ValType::F32);
    let origin_y = h.local(ValType::F32);
    let delta_x = h.local(ValType::F32);
    let delta_y = h.local(ValType::F32);
    let width = h.local(ValType::F32);
    let advance = h.local(ValType::F32);
    let extra = h.local(ValType::F32);

    h.get(0);
    h.i32c(STATE_BASE_OFFSET as i32);
    h.add();
    h.set(state);

    h.get(state);
    h.load(STATE_TEXT_PRESENCE_OFFSET);
    h.set(presence);

    h.i32c(0);
    h.set(word);
    h.get(1);
    h.i32c(4);
    h.ge_s();
    h.if_empty();
    h.get(1);
    h.i32c(4);
    h.sub();
    h.set(1);
    h.get(0);
    h.get(1);
    h.add();
    h.load(0);
    h.set(word);
    h.end();

    // PostScript mode rejects non-string operands; Type 4 treats them as an
    // empty string, matching the VM.
    h.is_type(word, TAG_STRING);
    h.eqz();
    h.get(2);
    h.i32c(0);
    h.ne();
    h.and();
    h.if_empty();
    h.i32c(EVAL_ERROR_TYPE);
    h.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
    h.get(1);
    h.return_();
    h.end();

    h.i32c(0);
    h.set(string_rel);
    h.i32c(0);
    h.set(len);
    h.is_type(word, TAG_STRING);
    h.if_empty();
    h.payload_of(word);
    h.set(string_rel);
    h.heap_base();
    h.get(string_rel);
    h.add();
    h.load(4);
    h.set(len);
    h.end();

    emit_defaulted_state_f32(
        &mut h,
        state,
        presence,
        size,
        host_state_f32_offset(HostRegister::TextSize),
        host_text_bit(HostRegister::TextSize),
        1.0,
    );
    h.get(state);
    h.f32_load(host_state_f32_offset(HostRegister::TextFont));
    h.f32c(0.0);
    h.f32_max();
    h.f32_trunc();
    h.i32_trunc_sat_f32_u();
    h.set(font_lookup);
    h.get(font_lookup);
    h.f32_convert_i32_u();
    h.set(font_command);
    h.get(font_lookup);
    h.call(Helper::FontInfo);
    h.set(packed);
    h.get(packed);
    h.i32c(8);
    h.shr_u();
    h.set(font_index);
    h.get(packed);
    h.i32c(7);
    h.and();
    h.set(code_bytes);
    h.get(packed);
    h.i32c(3);
    h.shr_u();
    h.i32c(1);
    h.and();
    h.set(vertical);

    emit_defaulted_state_f32(
        &mut h,
        state,
        presence,
        scale,
        host_state_f32_offset(HostRegister::TextHorizontalScale),
        host_text_bit(HostRegister::TextHorizontalScale),
        100.0,
    );
    emit_state_f32(
        &mut h,
        state,
        char_spacing,
        host_state_f32_offset(HostRegister::TextCharSpacing),
    );
    emit_state_f32(
        &mut h,
        state,
        word_spacing,
        host_state_f32_offset(HostRegister::TextWordSpacing),
    );
    emit_defaulted_state_f32(
        &mut h,
        state,
        presence,
        matrix_a,
        host_state_f32_offset(HostRegister::TextMatrixA),
        host_text_bit(HostRegister::TextMatrixA),
        1.0,
    );
    emit_state_f32(
        &mut h,
        state,
        matrix_b,
        host_state_f32_offset(HostRegister::TextMatrixB),
    );
    emit_state_f32(
        &mut h,
        state,
        matrix_c,
        host_state_f32_offset(HostRegister::TextMatrixC),
    );
    emit_defaulted_state_f32(
        &mut h,
        state,
        presence,
        matrix_d,
        host_state_f32_offset(HostRegister::TextMatrixD),
        host_text_bit(HostRegister::TextMatrixD),
        1.0,
    );
    emit_state_f32(
        &mut h,
        state,
        matrix_e,
        host_state_f32_offset(HostRegister::TextMatrixE),
    );
    emit_state_f32(
        &mut h,
        state,
        matrix_f,
        host_state_f32_offset(HostRegister::TextMatrixF),
    );

    h.i32c(0);
    h.set(pos);
    h.block();
    h.loop_();
    h.get(pos);
    h.get(len);
    h.ge_s();
    h.br_if(1);

    h.heap_base();
    h.get(string_rel);
    h.add();
    h.i32c(8);
    h.add();
    h.get(pos);
    h.i32c(4);
    h.mul();
    h.add();
    h.load(0);
    h.i32c(0xff);
    h.and();
    h.set(byte);

    h.i32c(1);
    h.set(chunk_len);
    h.i32c(0);
    h.set(codespace_font);
    for (index, font) in fonts.fonts.iter().enumerate() {
        if font.codespaces.is_empty() {
            continue;
        }
        h.get(font_index);
        h.i32c((index + 1) as i32);
        h.eq();
        h.if_empty();
        h.i32c(1);
        h.set(codespace_font);
        for range in &font.codespaces {
            let size = i32::from(range.bytes);
            h.i32c(size);
            h.get(chunk_len);
            h.gt_s();
            h.get(pos);
            h.i32c(size);
            h.add();
            h.get(len);
            h.le_s();
            h.and();
            h.i32c(0);
            h.set(candidate);
            for k in 0..size {
                h.get(candidate);
                h.i32c(8);
                h.shl();
                h.heap_base();
                h.get(string_rel);
                h.add();
                h.i32c(8);
                h.add();
                h.get(pos);
                if k > 0 {
                    h.i32c(k);
                    h.add();
                }
                h.i32c(4);
                h.mul();
                h.add();
                h.load(0);
                h.i32c(0xff);
                h.and();
                h.or();
                h.set(candidate);
            }
            h.i32c(range.low as i32);
            h.get(candidate);
            h.le_u();
            h.and();
            h.get(candidate);
            h.i32c(range.high as i32);
            h.le_u();
            h.and();
            h.if_empty();
            h.i32c(size);
            h.set(chunk_len);
            h.end();
        }
        h.end();
    }
    h.get(codespace_font);
    h.eqz();
    h.if_empty();
    h.get(code_bytes);
    h.i32c(2);
    h.eq();
    h.if_empty();
    h.i32c(2);
    h.set(chunk_len);
    h.else_();
    h.get(code_bytes);
    h.i32c(3);
    h.eq();
    h.if_empty();
    h.get(byte);
    h.i32c(0x81);
    h.ge_s();
    h.get(byte);
    h.i32c(0x9f);
    h.le_s();
    h.and();
    h.get(byte);
    h.i32c(0xe0);
    h.ge_s();
    h.get(byte);
    h.i32c(0xfc);
    h.le_s();
    h.and();
    h.or();
    h.if_empty();
    h.i32c(2);
    h.set(chunk_len);
    h.end();
    h.else_();
    h.get(code_bytes);
    h.i32c(4);
    h.eq();
    h.if_empty();
    h.get(byte);
    h.i32c(0x81);
    h.ge_s();
    h.get(byte);
    h.i32c(0xfe);
    h.le_s();
    h.and();
    h.if_empty();
    h.i32c(2);
    h.set(chunk_len);
    h.end();
    h.end();
    h.end();
    h.end();
    h.end();

    h.i32c(0);
    h.set(code);
    // A legacy two-byte shape with one trailing byte keeps the byte in the
    // high position; a codespace split never requests more bytes than remain.
    h.get(codespace_font);
    h.eqz();
    h.get(code_bytes);
    h.i32c(2);
    h.eq();
    h.and();
    h.get(chunk_len);
    h.i32c(2);
    h.eq();
    h.and();
    h.get(pos);
    h.i32c(1);
    h.add();
    h.get(len);
    h.ge_s();
    h.and();
    h.if_empty();
    h.get(byte);
    h.i32c(8);
    h.shl();
    h.set(code);
    h.else_();
    for k in 0..4u32 {
        h.get(chunk_len);
        h.i32c(k as i32);
        h.gt_s();
        h.get(pos);
        h.i32c(k as i32);
        h.add();
        h.get(len);
        h.lt_u();
        h.and();
        h.if_empty();
        h.heap_base();
        h.get(string_rel);
        h.add();
        h.i32c(8);
        h.add();
        h.get(pos);
        if k > 0 {
            h.i32c(k as i32);
            h.add();
        }
        h.i32c(4);
        h.mul();
        h.add();
        h.load(0);
        h.i32c(0xff);
        h.and();
        h.set(low);
        h.get(code);
        h.i32c(8);
        h.shl();
        h.get(low);
        h.or();
        h.set(code);
        h.end();
    }
    h.end();
    h.get(chunk_len);
    h.get(len);
    h.get(pos);
    h.sub();
    h.lt_s();
    h.if_empty();
    h.get(chunk_len);
    h.set(candidate);
    h.else_();
    h.get(len);
    h.get(pos);
    h.sub();
    h.set(candidate);
    h.end();
    h.get(pos);
    h.get(candidate);
    h.add();
    h.set(pos);

    h.get(font_index);
    h.get(code);
    h.call(Helper::FontWidth);
    h.set(width);
    h.f32c(0.0);
    h.set(extra);
    h.get(code_bytes);
    h.i32c(1);
    h.eq();
    h.get(code);
    h.i32c(0x20);
    h.eq();
    h.and();
    h.if_empty();
    h.get(word_spacing);
    h.set(extra);
    h.end();

    h.get(width);
    h.get(size);
    h.f32_mul();
    h.get(char_spacing);
    h.f32_add();
    h.get(extra);
    h.f32_add();
    h.set(advance);
    h.get(vertical);
    h.i32c(0);
    h.ne();
    h.if_empty();
    h.else_();
    h.get(advance);
    h.get(scale);
    h.f32_mul();
    h.f32c(100.0);
    h.f32_div();
    h.set(advance);
    h.end();

    h.get(matrix_e);
    h.set(paint_e);
    h.get(matrix_f);
    h.set(paint_f);
    h.get(vertical);
    h.i32c(0);
    h.ne();
    h.if_empty();
    h.get(font_index);
    h.get(code);
    h.call(Helper::FontOriginX);
    h.set(origin_x);
    h.get(font_index);
    h.get(code);
    h.call(Helper::FontOriginY);
    h.set(origin_y);
    h.f32c(0.0);
    h.get(origin_x);
    h.f32_sub();
    h.get(size);
    h.f32_mul();
    h.get(scale);
    h.f32_mul();
    h.f32c(100.0);
    h.f32_div();
    h.set(delta_x);
    h.f32c(0.0);
    h.get(origin_y);
    h.f32_sub();
    h.get(size);
    h.f32_mul();
    h.set(delta_y);
    h.get(matrix_e);
    h.get(delta_x);
    h.get(matrix_a);
    h.f32_mul();
    h.f32_add();
    h.get(delta_y);
    h.get(matrix_c);
    h.f32_mul();
    h.f32_add();
    h.set(paint_e);
    h.get(matrix_f);
    h.get(delta_x);
    h.get(matrix_b);
    h.f32_mul();
    h.f32_add();
    h.get(delta_y);
    h.get(matrix_d);
    h.f32_mul();
    h.f32_add();
    h.set(paint_f);
    h.end();

    h.get(code);
    h.i32c(MAX_SHOW_TEXT_CODE as i32);
    h.gt_u();
    h.if_empty();
    h.get(state);
    h.load(STATE_COMMAND_COUNT_OFFSET);
    h.set(command_count);
    h.get(command_count);
    h.i32c(2);
    h.add();
    h.i32c(JIT_HOST_COMMAND_CAPACITY as i32);
    h.le_u();
    h.if_empty();
    h.get(state);
    h.i32c(STATE_COMMAND_BASE_OFFSET as i32);
    h.add();
    h.get(command_count);
    h.i32c(HOST_COMMAND_BYTES as i32);
    h.mul();
    h.add();
    h.set(command_base);
    h.get(command_base);
    h.i32c((u32::from(HostCommandOpcode::SetTextMatrix as u16) | (8u32 << 16)) as i32);
    h.store(0);
    for (offset, local) in [
        (4, matrix_a),
        (8, matrix_b),
        (12, matrix_c),
        (16, matrix_d),
        (20, paint_e),
        (24, paint_f),
    ] {
        h.get(command_base);
        h.get(local);
        h.f32_store(offset);
    }
    for offset in [28, 32] {
        h.get(command_base);
        h.f32c(0.0);
        h.f32_store(offset);
    }
    h.get(command_base);
    h.i32c(HOST_COMMAND_BYTES as i32);
    h.add();
    h.set(second_base);
    h.get(second_base);
    h.i32c((u32::from(HostCommandOpcode::ShowTextWide as u16) | (8u32 << 16)) as i32);
    h.store(0);
    h.get(second_base);
    h.get(font_command);
    h.f32_store(4);
    h.get(second_base);
    h.get(code);
    h.i32c(16);
    h.shr_u();
    h.i32c(0xffff);
    h.and();
    h.f32_convert_i32_u();
    h.f32_store(8);
    h.get(second_base);
    h.get(code);
    h.i32c(0xffff);
    h.and();
    h.f32_convert_i32_u();
    h.f32_store(12);
    for offset in [16, 20, 24, 28, 32] {
        h.get(second_base);
        h.f32c(0.0);
        h.f32_store(offset);
    }
    h.get(state);
    h.get(command_count);
    h.i32c(2);
    h.add();
    h.store(STATE_COMMAND_COUNT_OFFSET);
    h.else_();
    h.i32c(EVAL_ERROR_COMMAND_QUEUE);
    h.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
    h.get(1);
    h.return_();
    h.end();
    h.else_();
    h.get(state);
    h.load(STATE_COMMAND_COUNT_OFFSET);
    h.set(command_count);
    h.get(command_count);
    h.i32c(JIT_HOST_COMMAND_CAPACITY as i32);
    h.lt_u();
    h.if_empty();
    h.get(state);
    h.i32c(STATE_COMMAND_BASE_OFFSET as i32);
    h.add();
    h.get(command_count);
    h.i32c(HOST_COMMAND_BYTES as i32);
    h.mul();
    h.add();
    h.set(command_base);
    h.get(command_base);
    h.i32c((u32::from(HostCommandOpcode::ShowText as u16) | (8u32 << 16)) as i32);
    h.store(0);
    h.get(command_base);
    h.get(font_command);
    h.f32_store(4);
    h.get(command_base);
    h.get(matrix_a);
    h.f32_store(8);
    h.get(command_base);
    h.get(matrix_b);
    h.f32_store(12);
    h.get(command_base);
    h.get(matrix_c);
    h.f32_store(16);
    h.get(command_base);
    h.get(matrix_d);
    h.f32_store(20);
    h.get(command_base);
    h.get(paint_e);
    h.f32_store(24);
    h.get(command_base);
    h.get(paint_f);
    h.f32_store(28);
    h.get(command_base);
    h.get(code);
    h.f32_convert_i32_u();
    h.f32_store(32);
    h.get(state);
    h.get(command_count);
    h.i32c(1);
    h.add();
    h.store(STATE_COMMAND_COUNT_OFFSET);
    h.else_();
    h.i32c(EVAL_ERROR_COMMAND_QUEUE);
    h.body.push(Instruction::GlobalSet(RUNTIME_ERROR_GLOBAL));
    h.get(1);
    h.return_();
    h.end();

    h.end();

    h.get(vertical);
    h.i32c(0);
    h.ne();
    h.if_empty();
    h.get(matrix_e);
    h.get(advance);
    h.get(matrix_c);
    h.f32_mul();
    h.f32_add();
    h.set(matrix_e);
    h.get(matrix_f);
    h.get(advance);
    h.get(matrix_d);
    h.f32_mul();
    h.f32_add();
    h.set(matrix_f);
    h.else_();
    h.get(matrix_e);
    h.get(advance);
    h.get(matrix_a);
    h.f32_mul();
    h.f32_add();
    h.set(matrix_e);
    h.get(matrix_f);
    h.get(advance);
    h.get(matrix_b);
    h.f32_mul();
    h.f32_add();
    h.set(matrix_f);
    h.end();

    h.br(0);
    h.end();
    h.end();

    for (register, local) in [
        (HostRegister::TextMatrixA, matrix_a),
        (HostRegister::TextMatrixB, matrix_b),
        (HostRegister::TextMatrixC, matrix_c),
        (HostRegister::TextMatrixD, matrix_d),
        (HostRegister::TextMatrixE, matrix_e),
        (HostRegister::TextMatrixF, matrix_f),
    ] {
        h.get(state);
        h.get(local);
        h.f32_store(host_state_f32_offset(register));
    }
    h.get(state);
    h.get(state);
    h.load(STATE_TEXT_PRESENCE_OFFSET);
    h.i32c(text_matrix_presence_mask() as i32);
    h.or();
    h.store(STATE_TEXT_PRESENCE_OFFSET);
    h.get(1);
    h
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

fn same_slot_kind(left: &Slot, right: &Slot) -> bool {
    matches!(
        (left, right),
        (Slot::Number(_), Slot::Number(_))
            | (Slot::Bool(_), Slot::Bool(_))
            | (Slot::Number(_), Slot::Bool(_))
            | (Slot::Bool(_), Slot::Number(_))
            | (Slot::Mark, Slot::Mark)
            | (Slot::Name(_), Slot::Name(_))
            | (Slot::String(_), Slot::String(_))
            | (Slot::Array, Slot::Array)
            | (Slot::Dict(_), Slot::Dict(_))
            | (Slot::Save, Slot::Save)
            | (Slot::Proc(_), Slot::Proc(_))
    )
}

fn same_shape(left: &[Slot], right: &[Slot]) -> bool {
    left.len() == right.len() && left.iter().zip(right).all(|(a, b)| same_slot_kind(a, b))
}

fn merge_states(left: &[Slot], right: &[Slot]) -> Result<StackState, Error> {
    if !same_shape(left, right) {
        return Err(Error::Unsupported(
            "branch leaves different stack shapes".to_string(),
        ));
    }
    Ok(left
        .iter()
        .zip(right)
        .map(|(left, right)| match (left, right) {
            (Slot::Number(_) | Slot::Bool(_), Slot::Number(_) | Slot::Bool(_)) => {
                Slot::Number(None)
            }
            (Slot::Proc(a), Slot::Proc(b)) if a == b => Slot::Proc(*a),
            (Slot::Proc(_), Slot::Proc(_)) => Slot::Number(None),
            (Slot::Mark, Slot::Mark) => Slot::Mark,
            (Slot::Name(id), _) => Slot::Name(*id),
            (Slot::String(id), _) => Slot::String(*id),
            (Slot::Array, _) => Slot::Array,
            (Slot::Dict(left), Slot::Dict(right)) if left == right => Slot::Dict(left.clone()),
            (Slot::Dict(_), _) => Slot::Dict(None),
            (Slot::Save, _) => Slot::Save,
            _ => Slot::Number(None),
        })
        .collect())
}
