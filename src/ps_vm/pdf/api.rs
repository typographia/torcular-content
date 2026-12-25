//! Public PDF content lowering and page-content assembly.

use std::fmt::Write;

use torcular_syntax::{Document, ObjectId};

use super::*;

struct ClosureProvider<F, I> {
    font_for: F,
    image_for: I,
}

impl<F, I> PdfResourceProvider for ClosureProvider<F, I>
where
    F: Fn(&str) -> Option<(u32, FontMetrics)>,
    I: Fn(&str) -> Option<u32>,
{
    fn font(&self, name: &str) -> Option<(u32, FontMetrics)> {
        (self.font_for)(name)
    }
    fn image(&self, name: &str) -> Option<u32> {
        (self.image_for)(name)
    }
    fn color_space(&self, name: &str) -> Option<PdfColorSpace> {
        PdfColorSpace::from_name(name.as_bytes())
    }
    fn ext_gstate(&self, _name: &str) -> Option<ExtGState> {
        None
    }
    fn form(&self, _name: &str) -> Option<&PdfForm> {
        None
    }
}

pub(crate) struct LowerOutput {
    pub(crate) source: String,
    pub(crate) fonts: Vec<(u32, FontMetrics)>,
    pub(crate) images: Vec<(u32, ImageSpec)>,
    pub(crate) shadings: Vec<(u32, VmShading)>,
    pub(crate) patterns: Vec<(u32, VmPattern)>,
    pub(crate) soft_masks: Vec<(u32, VmSoftMask)>,
}

pub(crate) fn lower_full<P>(
    data: &[u8],
    provider: &P,
    next_image_id: u32,
    inline: Option<&InlineRaster<'_, '_>>,
) -> Result<LowerOutput, String>
where
    P: PdfResourceProvider + ?Sized,
{
    lower_full_with_ctm(data, provider, next_image_id, inline, Matrix::IDENTITY)
}

pub(crate) fn lower_full_with_ctm<P>(
    data: &[u8],
    provider: &P,
    next_image_id: u32,
    inline: Option<&InlineRaster<'_, '_>>,
    ctm: Matrix,
) -> Result<LowerOutput, String>
where
    P: PdfResourceProvider + ?Sized,
{
    lower_full_with_ctm_and_annotations(data, provider, next_image_id, inline, ctm, None, None, &[])
}

const ANNOTATION_DEFAULT_STATE: &str = "0 setfillgray\n0 setstrokegray\n1 setlinewidth\n0 setlinecap\n0 setlinejoin\n10 setmiterlimit\n[] 0 setdash\n0 setflat\nfalse setoverprint\nfalse setstrokeadjust\n1 setfillalpha\n1 setstrokealpha\n0 setblendmode\n0 settextrendermode\n0 setcharspacing\n0 setwordspacing\n100 sethorizontalscale\n1 0 0 1 0 0 settextmatrix\n0 setfontsize\n0 setfontid\n";

fn lower_annotation_appearances(
    annotations: &[PdfAnnotationAppearance],
    state: &mut LowerState,
    out: &mut String,
    inline: Option<&InlineRaster<'_, '_>>,
    page_maps: Option<&ResourceMaps>,
) -> Result<(), String> {
    for annotation in annotations {
        state.reset_for_annotation();
        state.push_gstate(out, true);
        out.push_str(ANNOTATION_DEFAULT_STATE);
        let [x0, y0, x1, y1] = annotation.rect;
        write_numbers(out, &[x0, y0, x1 - x0, y1 - y0]);
        out.push_str("rect clip newpath\n");
        state.apply_annotation_placement(annotation.placement, out);
        let result = lower_form(&annotation.form, state, out, inline, page_maps);
        state.end_isolated_gstate(out);
        result?;
    }
    Ok(())
}

pub(crate) fn lower_full_with_ctm_and_annotations<P>(
    data: &[u8],
    provider: &P,
    next_image_id: u32,
    inline: Option<&InlineRaster<'_, '_>>,
    ctm: Matrix,
    page_maps: Option<&ResourceMaps>,
    page_group: Option<&PdfFormGroup>,
    annotations: &[PdfAnnotationAppearance],
) -> Result<LowerOutput, String>
where
    P: PdfResourceProvider + ?Sized,
{
    let gray_group = match page_group {
        Some(group) if group.knockout => {
            return Err("knockout page transparency groups are not supported".to_string())
        }
        Some(group) if group.cmyk => {
            return Err("DeviceCMYK page transparency groups are not supported".to_string())
        }
        Some(group) if group.gray => true,
        _ => false,
    };
    let mut state = LowerState::new_for_page(ctm, next_image_id);
    let mut out = String::new();
    if gray_group {
        write_numbers(&mut out, &[3.0]);
        out.push_str("begingroup\n");
        out.push_str("clearsoftmask\n1 setfillalpha\n1 setstrokealpha\n0 setblendmode\n");
    }
    let wrap_page = !annotations.is_empty();
    if wrap_page {
        state.push_gstate(&mut out, true);
    }
    let result = lower_operations(data, provider, page_maps, &mut state, &mut out, inline);
    if wrap_page {
        state.end_isolated_gstate(&mut out);
    }
    if gray_group {
        out.push_str("endgroup\n");
    }
    result?;
    if wrap_page {
        lower_annotation_appearances(annotations, &mut state, &mut out, inline, page_maps)?;
    }
    Ok(state.into_output(out))
}

pub(crate) fn lower_with_provider<P>(
    data: &[u8],
    provider: &P,
) -> Result<(String, Vec<(u32, FontMetrics)>), String>
where
    P: PdfResourceProvider + ?Sized,
{
    lower_full(data, provider, 1, None).map(|lowered| (lowered.source, lowered.fonts))
}

pub(crate) fn lower_with_fonts<F, I>(
    data: &[u8],
    font_for: F,
    image_for: I,
) -> Result<(String, Vec<(u32, FontMetrics)>), String>
where
    F: Fn(&str) -> Option<(u32, FontMetrics)>,
    I: Fn(&str) -> Option<u32>,
{
    let provider = ClosureProvider {
        font_for,
        image_for,
    };
    lower_with_provider(data, &provider)
}

/// Lowers a PDF content stream's path/state subset to PostScript source.
/// Text operators are rejected because no font resolver is supplied.
pub fn lower_pdf_content_to_ps(data: &[u8]) -> Result<String, String> {
    lower_with_fonts(data, |_| None, |_| None).map(|(source, _)| source)
}

/// Lowers a PDF content stream, resolving `Tf` names through `font_for`.
/// The returned table must be registered on the VM before running the program.
pub fn lower_pdf_content_with_fonts<F>(
    data: &[u8],
    font_for: F,
) -> Result<(String, Vec<(u32, FontMetrics)>), String>
where
    F: Fn(&str) -> Option<(u32, FontMetrics)>,
{
    lower_with_fonts(data, font_for, |_| None)
}

/// Lowers a PDF content stream with both font and image XObject resolvers.
pub fn lower_pdf_content_with_resources<F, I>(
    data: &[u8],
    font_for: F,
    image_for: I,
) -> Result<String, String>
where
    F: Fn(&str) -> Option<(u32, FontMetrics)>,
    I: Fn(&str) -> Option<u32>,
{
    lower_with_fonts(data, font_for, image_for).map(|(source, _)| source)
}

/// Lowers and compiles a PDF content stream with font and image resolvers.
pub fn compile_pdf_content_with_resources<F, I>(
    data: &[u8],
    _mode: VmMode,
    font_for: F,
    image_for: I,
) -> Result<(Arc<PsProgram>, Vec<(u32, FontMetrics)>), String>
where
    F: Fn(&str) -> Option<(u32, FontMetrics)>,
    I: Fn(&str) -> Option<u32>,
{
    let (source, fonts) = lower_with_fonts(data, font_for, image_for)?;
    let tokens = parse_ps_program(&source).map_err(|error| format!("pdf-lowered PS: {error}"))?;
    Ok((compile_program(&tokens), fonts))
}

/// Lowers and compiles a PDF content stream for the shared VM.
pub fn compile_pdf_content(data: &[u8], mode: VmMode) -> Result<Arc<PsProgram>, String> {
    compile_pdf_content_with_fonts(data, mode, |_| None).map(|(program, _)| program)
}

/// Lowers and compiles a PDF content stream with a font resolver.
pub fn compile_pdf_content_with_fonts<F>(
    data: &[u8],
    _mode: VmMode,
    font_for: F,
) -> Result<(Arc<PsProgram>, Vec<(u32, FontMetrics)>), String>
where
    F: Fn(&str) -> Option<(u32, FontMetrics)>,
{
    let (source, fonts) = lower_with_fonts(data, font_for, |_| None)?;
    let tokens = parse_ps_program(&source).map_err(|error| format!("pdf-lowered PS: {error}"))?;
    Ok((compile_program(&tokens), fonts))
}

/// Builds page content for a PDF page using the page's full resource
/// dictionaries: fonts, images (including form-scoped images), resource
/// colour spaces, ExtGState and Form XObjects.
pub fn pdf_page_content(
    document: &Document,
    page_id: ObjectId,
    context: ContextRegisters,
    mode: VmMode,
) -> Result<PageContent, String> {
    build_pdf_page_content(document, page_id, context, mode, None)
}

/// Like [`pdf_page_content`], but pre-decodes image XObjects through
/// `rasterizer` so terminal codecs (CCITT/JBIG2/DCT/JPX) and host-managed
/// colour spaces/masks become raw RGBA `ImageSpec`s (components = 4,
/// filter = Raw) for the page renderer.  Images the rasterizer cannot decode
/// keep the existing compressed/raw spec as the fallback.
pub fn pdf_page_content_with_rasterizer(
    document: &Document,
    page_id: ObjectId,
    context: ContextRegisters,
    mode: VmMode,
    rasterizer: &dyn ImageRasterizer,
) -> Result<PageContent, String> {
    build_pdf_page_content(document, page_id, context, mode, Some(rasterizer))
}

fn build_pdf_page_content(
    document: &Document,
    page_id: ObjectId,
    context: ContextRegisters,
    mode: VmMode,
    rasterizer: Option<&dyn ImageRasterizer>,
) -> Result<PageContent, String> {
    let content = document.get_page_content(page_id);
    let (resources, fonts, mut images, annotations) = match rasterizer {
        Some(rasterizer) => {
            build_page_resources_with_annotations(document, page_id, Some(rasterizer))?
        }
        None => build_page_resources_with_annotations(document, page_id, None)?,
    };
    let inline_scope = rasterizer.map(|rasterizer| InlineRaster {
        document,
        resources: merged_page_resources(document, page_id),
        rasterizer,
    });
    let next_image_id = images
        .iter()
        .map(|(id, _)| *id)
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    let initial_matrix = Matrix::new(
        f64::from(context.read(crate::ps_vm::ContextRegister::MatrixA)),
        f64::from(context.read(crate::ps_vm::ContextRegister::MatrixB)),
        f64::from(context.read(crate::ps_vm::ContextRegister::MatrixC)),
        f64::from(context.read(crate::ps_vm::ContextRegister::MatrixD)),
        f64::from(context.read(crate::ps_vm::ContextRegister::MatrixE)),
        f64::from(context.read(crate::ps_vm::ContextRegister::MatrixF)),
    );
    let page_group = page_transparency_group(document, page_id);
    let lowered = lower_full_with_ctm_and_annotations(
        &content,
        &resources,
        next_image_id,
        inline_scope.as_ref(),
        initial_matrix,
        Some(&resources),
        page_group.as_ref(),
        &annotations,
    )?;
    images.extend(lowered.images);
    let tokens =
        parse_ps_program(&lowered.source).map_err(|error| format!("pdf-lowered PS: {error}"))?;
    Ok(
        PageContent::from_page_program(compile_program(&tokens), context, mode)
            .with_fonts(fonts)
            .with_images(images)
            .with_shadings(lowered.shadings)
            .with_patterns(lowered.patterns)
            .with_soft_masks(lowered.soft_masks),
    )
}
