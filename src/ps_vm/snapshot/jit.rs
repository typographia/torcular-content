use crate::ps_vm::CheckpointError;

/// Execution target a serialized page content belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PageTarget {
    Vm = 0,
    Jit = 1,
}

/// JIT-side page data: compile arity/memory mode and optional precompiled
/// wasm bytes.  The program IR lives in the enclosing [`PageContent`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JitPageState {
    inputs: u32,
    outputs: u32,
    imported_memory: bool,
    compiled_wasm: Option<Vec<u8>>,
}

impl JitPageState {
    pub fn new(
        inputs: usize,
        outputs: usize,
        imported_memory: bool,
        compiled_wasm: Option<Vec<u8>>,
    ) -> Result<Self, CheckpointError> {
        if inputs == 0 || inputs > 32 {
            return Err(CheckpointError(format!(
                "JIT page inputs must be 1..=32, got {inputs}"
            )));
        }
        if outputs == 0 || outputs > 32 {
            return Err(CheckpointError(format!(
                "JIT page outputs must be 1..=32, got {outputs}"
            )));
        }
        Ok(Self {
            inputs: inputs as u32,
            outputs: outputs as u32,
            imported_memory,
            compiled_wasm,
        })
    }

    #[must_use]
    pub fn inputs(&self) -> usize {
        self.inputs as usize
    }

    #[must_use]
    pub fn outputs(&self) -> usize {
        self.outputs as usize
    }

    #[must_use]
    pub fn imported_memory(&self) -> bool {
        self.imported_memory
    }

    #[must_use]
    pub fn compiled_wasm(&self) -> Option<&[u8]> {
        self.compiled_wasm.as_deref()
    }
}
