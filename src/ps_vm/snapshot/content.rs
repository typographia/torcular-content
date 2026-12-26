//! Serialized `PSPC` page content (program IR + context + target payload).

use std::sync::Arc;

use super::super::color_metadata::{get_page_metadata, put_page_metadata};
use super::super::{
    get_file_table, get_font_metrics_extra, get_image_alpha, get_shading, put_bytes,
    put_file_table, put_font_metrics_extra, put_image_alpha_mask, put_shading, put_u32,
    put_var_len, put_var_u32, put_var_u64, CheckpointError, CheckpointHostCodec, ContextRegisters,
    CpReader, FileTable, FontMetrics, HostRegisters, ImageFilter, ImageSpec, PsProgram, Vm, VmMode,
    VmPageMetadata, VmPattern, VmShading, VmSoftMask,
};
use super::PageContent;
use super::tables::{
    get_snapshot_patterns, get_snapshot_soft_masks, put_snapshot_patterns, put_snapshot_soft_masks,
};
use super::{JitPageState, PageSnapshot, PageTarget, ProgramDigest};

const CONTENT_MAGIC: &[u8; 4] = b"PSPC";
const CONTENT_VERSION: u8 = 21;

impl PageContent {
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
            metadata: VmPageMetadata::default(),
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
        let tokens = crate::ps_vm::parse_ps_program(source)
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
        let (tokens, spans) = crate::ps_vm::parse_ps_program_spanned(source)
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
        let program = crate::ps_vm::compile_pdf_content(data, mode)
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
        let (program, fonts) =
            crate::ps_vm::compile_pdf_content_with_fonts(data, mode, font_for)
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
            metadata: VmPageMetadata::default(),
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
                    crate::ps_vm::VmShadingKind::Raster { pixels, .. } => {
                        4 + 4 + 1 + 16 + pixels.len()
                    }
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
        let metadata = self.metadata.estimated_bytes();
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
            + metadata
            + files
            + payload
    }

    #[must_use]
    pub fn program(&self) -> &PsProgram {
        self.program.as_ref()
    }

    /// Shared handle to the embedded program IR.
    #[must_use]
    pub fn shared_program(&self) -> Arc<PsProgram> {
        Arc::clone(&self.program)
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

    pub fn with_metadata(mut self, metadata: VmPageMetadata) -> Self {
        self.metadata = metadata;
        self
    }

    #[must_use]
    pub fn metadata(&self) -> &VmPageMetadata {
        &self.metadata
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
    /// a self-contained `PSPC` v21 byte stream.  Minimal VM content omits the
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
        put_page_metadata(&self.metadata, &mut out)?;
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

    /// Decodes a `PSPC` v21 page content blob.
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
        let metadata = get_page_metadata(&mut reader, bytes.len())?;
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
            metadata,
            files,
            vm_snapshot,
            jit,
        })
    }
}
