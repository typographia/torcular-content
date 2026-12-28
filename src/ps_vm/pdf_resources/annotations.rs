//! PDF annotation appearance lowering for the VM page resources.

use std::collections::BTreeMap;

use torcular_layout::Rect;
use torcular_syntax::lopdf::{Dictionary, Object, Stream};
use torcular_syntax::{Document, ObjectId};

use super::super::annotations::{
    annotation_acroform, annotation_bbox, annotation_has_generated_widget, annotation_hidden_by_oc,
    annotation_need_appearances, annotation_needs_generated_appearance,
    annotation_normal_appearance_stream, annotation_rect, annotation_stream_matrix, page_rotation,
    transform_annotation_bbox,
};
use super::*;
use crate::interp::FormData;

fn blend_mode_name(mode: torcular_display::BlendMode) -> Vec<u8> {
    use torcular_display::BlendMode as B;
    let name: &[u8] = match mode {
        B::Normal => b"Normal",
        B::Multiply => b"Multiply",
        B::Screen => b"Screen",
        B::Overlay => b"Overlay",
        B::Darken => b"Darken",
        B::Lighten => b"Lighten",
        B::ColorDodge => b"ColorDodge",
        B::ColorBurn => b"ColorBurn",
        B::HardLight => b"HardLight",
        B::SoftLight => b"SoftLight",
        B::Difference => b"Difference",
        B::Exclusion => b"Exclusion",
        B::Hue => b"Hue",
        B::Saturation => b"Saturation",
        B::Color => b"Color",
        B::Luminosity => b"Luminosity",
    };
    name.to_vec()
}

fn legacy_extgstate_resources(scope: &crate::interp::ResourceMaps) -> ResourceMaps {
    let mut resources = ResourceMaps::default();
    for (name, state) in scope.extgstates.iter() {
        resources.ext_gstates.insert(
            name.clone(),
            ExtGState {
                fill_alpha: state.fill_alpha,
                stroke_alpha: state.stroke_alpha,
                blend_mode: state.blend.map(blend_mode_name),
                ..ExtGState::default()
            },
        );
    }
    resources
}

fn legacy_type3_font(
    font: &crate::Font,
    next_font_id: &mut u32,
    fonts: &mut Vec<(u32, FontMetrics)>,
    depth: u8,
) -> Result<PdfType3Font, String> {
    if depth > 4 {
        return Err("pdf generated annotation Type3 font nesting is too deep".to_string());
    }
    let mut charprocs = BTreeMap::new();
    for (code, name) in font.type3_encoding.iter().enumerate() {
        if name.is_empty() {
            continue;
        }
        if let Some(data) = font.type3_charprocs.get(name) {
            charprocs.insert(code as u32, data.as_slice().to_vec());
        }
    }
    let resources = match font.type3_scope.get() {
        Some(scope) => Some(legacy_scope_resources(
            scope,
            next_font_id,
            fonts,
            depth + 1,
        )?),
        None => None,
    };
    Ok(PdfType3Font {
        font_matrix: font.font_matrix.map(|value| value as f32),
        charprocs,
        resources,
        raw_resources: None,
    })
}

fn legacy_scope_resources(
    scope: &crate::interp::ResourceMaps,
    next_font_id: &mut u32,
    fonts: &mut Vec<(u32, FontMetrics)>,
    depth: u8,
) -> Result<ResourceMaps, String> {
    let mut resources = legacy_extgstate_resources(scope);
    for (name, font) in scope.fonts.iter() {
        let id = *next_font_id;
        *next_font_id = next_font_id.saturating_add(1);
        let metrics = font_metrics(font);
        resources.fonts.insert(name.clone(), (id, metrics.clone()));
        fonts.push((id, metrics));
        if font.type3 {
            let info = legacy_type3_font(font, next_font_id, fonts, depth)?;
            resources.type3_fonts.insert(id, info);
        }
    }
    Ok(resources)
}

fn generated_resources(
    form: &FormData,
    next_font_id: &mut u32,
    fonts: &mut Vec<(u32, FontMetrics)>,
) -> Result<ResourceMaps, String> {
    let mut resources = legacy_extgstate_resources(&form.resources);
    for (name, font) in form.resources.fonts.iter() {
        let id = *next_font_id;
        *next_font_id = next_font_id.saturating_add(1);
        let metrics = font_metrics(font);
        resources.fonts.insert(name.clone(), (id, metrics.clone()));
        fonts.push((id, metrics));
        if font.type3 {
            let info = legacy_type3_font(font, next_font_id, fonts, 0)?;
            resources.type3_fonts.insert(id, info);
        }
    }
    Ok(resources)
}

fn appearance_placement(
    rect: Rect,
    raw_bbox: [f32; 4],
    matrix: [f32; 6],
    flags: i64,
    rotation: i32,
) -> crate::Matrix {
    let bbox_rect = Rect::new(
        crate::to_micro(f64::from(raw_bbox[0])),
        crate::to_micro(f64::from(raw_bbox[1])),
        crate::to_micro(f64::from(raw_bbox[2])),
        crate::to_micro(f64::from(raw_bbox[3])),
    );
    let matrix_micro = crate::Matrix::new(
        f64::from(matrix[0]),
        f64::from(matrix[1]),
        f64::from(matrix[2]),
        f64::from(matrix[3]),
        f64::from(matrix[4]) * 1_000_000.0,
        f64::from(matrix[5]) * 1_000_000.0,
    );
    let transformed = transform_annotation_bbox(bbox_rect, matrix_micro);
    let rect_left = rect.left as f64 / 1_000_000.0;
    let rect_bottom = rect.bottom as f64 / 1_000_000.0;
    let rect_top = rect.top as f64 / 1_000_000.0;
    let scale_x = if transformed.width() == 0 {
        1.0
    } else {
        rect.width() as f64 / transformed.width() as f64
    };
    let scale_y = if transformed.height() == 0 {
        1.0
    } else {
        rect.height() as f64 / transformed.height() as f64
    };
    let mut extra = crate::Matrix::new(
        scale_x,
        0.0,
        0.0,
        scale_y,
        rect_left - transformed.left as f64 / 1_000_000.0 * scale_x,
        rect_bottom - transformed.bottom as f64 / 1_000_000.0 * scale_y,
    );
    if flags & 0x10 != 0 && rotation % 360 != 0 {
        let angle = std::f64::consts::PI / 2.0 * f64::from(rotation / 90);
        let (sin, cos) = angle.sin_cos();
        extra = extra
            .then(crate::Matrix::translate(-rect_left, -rect_top))
            .then(crate::Matrix::new(cos, sin, -sin, cos, 0.0, 0.0))
            .then(crate::Matrix::translate(rect_left, rect_top));
    }
    extra
}

fn appearance_from_generated(
    form: FormData,
    resources: ResourceMaps,
    bbox: Rect,
    rect: Rect,
    flags: i64,
    rotation: i32,
) -> PdfAnnotationAppearance {
    let matrix = [
        form.matrix.a as f32,
        form.matrix.b as f32,
        form.matrix.c as f32,
        form.matrix.d as f32,
        form.matrix.e as f32,
        form.matrix.f as f32,
    ];
    let raw_bbox = [
        bbox.left as f32 / 1_000_000.0,
        bbox.bottom as f32 / 1_000_000.0,
        bbox.right as f32 / 1_000_000.0,
        bbox.top as f32 / 1_000_000.0,
    ];
    let extra = appearance_placement(rect, raw_bbox, matrix, flags, rotation);
    let min_x = raw_bbox[0].min(raw_bbox[2]);
    let min_y = raw_bbox[1].min(raw_bbox[3]);
    let max_x = raw_bbox[0].max(raw_bbox[2]);
    let max_y = raw_bbox[1].max(raw_bbox[3]);
    PdfAnnotationAppearance {
        form: PdfForm {
            content: form.content.as_ref().clone(),
            matrix: Some(matrix),
            resources,
            bbox: Some([min_x, min_y, max_x, max_y]),
            group: form.group.as_ref().map(|group| PdfFormGroup {
                isolated: group.isolated,
                knockout: group.knockout,
                gray: group.gray,
                cmyk: group.cmyk,
                cmyk_icc: group.icc.is_some(),
                icc: None,
            }),
            raw_resources: None,
            error: None,
        },
        rect: [
            rect.left as f32 / 1_000_000.0,
            rect.bottom as f32 / 1_000_000.0,
            rect.right as f32 / 1_000_000.0,
            rect.top as f32 / 1_000_000.0,
        ],
        placement: [
            extra.a as f32,
            extra.b as f32,
            extra.c as f32,
            extra.d as f32,
            extra.e as f32,
            extra.f as f32,
        ],
    }
}

fn annotation_subtype(annotation: &Dictionary) -> Option<&[u8]> {
    annotation
        .get_opt(b"Subtype")
        .and_then(|object| object.as_name().ok())
}

impl<'a, 'r> Builder<'a, 'r> {
    pub(super) fn collect_annotations(
        &mut self,
        document: &Document,
        page_id: ObjectId,
        page_maps: &ResourceMaps,
        page_raw: &Dictionary,
        out: &mut Vec<PdfAnnotationAppearance>,
    ) -> Result<(), String> {
        let Ok(page) = document.get_dictionary(page_id) else {
            return Ok(());
        };
        let Ok(annots_object) = page.get_deref(b"Annots", document) else {
            return Ok(());
        };
        let Ok(annots) = annots_object.as_array() else {
            return Ok(());
        };
        let need_appearances = annotation_need_appearances(document);
        let (ocg_states, hidden_ocg_names) = crate::interp::ocg_visibility(document);
        let rotation = page_rotation(document, page_id);
        for object in annots {
            let annotation = match object {
                Object::Reference(id) => document.get_dictionary(*id).ok(),
                Object::Dictionary(dict) => Some(dict),
                _ => None,
            };
            let Some(annotation) = annotation else {
                continue;
            };
            let flags = annotation
                .get_opt(b"F")
                .and_then(|object| object.as_i64().ok())
                .unwrap_or(0);
            if flags & 0x23 != 0 {
                continue;
            }
            if annotation_hidden_by_oc(document, annotation, &ocg_states, &hidden_ocg_names) {
                continue;
            }
            let Some(rect) = annotation_rect(document, annotation) else {
                continue;
            };
            let rect = crate::interp::appearance::effective_annotation_rect(document, page_id, annotation, rect);
            let subtype = annotation_subtype(annotation);
            let generated_rect = if subtype == Some(b"Text".as_slice()) {
                Rect::new(
                    rect.left,
                    rect.bottom,
                    rect.left + 20_000_000,
                    rect.bottom + 20_000_000,
                )
            } else {
                rect
            };
            let acroform = annotation_acroform(document);
            if need_appearances && annotation_has_generated_widget(document, annotation) {
                if let Some((form, bbox)) =
                    crate::interp::generated_annotation_appearance_default(
                        document,
                        annotation,
                        generated_rect,
                        acroform.as_ref(),
                    )
                {
                    let resources =
                        generated_resources(&form, &mut self.next_font_id, &mut self.fonts)?;
                    out.push(appearance_from_generated(
                        form,
                        resources,
                        bbox,
                        generated_rect,
                        flags,
                        rotation,
                    ));
                    continue;
                }
            }
            let Some(stream) = annotation_normal_appearance_stream(document, annotation) else {
                if annotation_needs_generated_appearance(document, annotation) {
                    let generated =
                        crate::interp::generated_annotation_appearance_default(
                            document,
                            annotation,
                            generated_rect,
                            acroform.as_ref(),
                        )
                        .or_else(|| {
                            crate::interp::generated_shape_appearance_from_page_fonts_default(
                                document,
                                annotation,
                                generated_rect,
                                &self.page_legacy_fonts,
                            )
                        });
                    let Some((form, bbox)) = generated else {
                        return Err("pdf annotation needs a generated appearance".to_string());
                    };
                    let resources =
                        generated_resources(&form, &mut self.next_font_id, &mut self.fonts)?;
                    out.push(appearance_from_generated(
                        form,
                        resources,
                        bbox,
                        generated_rect,
                        flags,
                        rotation,
                    ));
                }
                continue;
            };
            let raw_bbox = annotation_bbox(document, stream)
                .ok_or_else(|| "pdf annotation appearance has no valid /BBox".to_string())?;
            let parsed_matrix = annotation_stream_matrix(document, stream);
            let matrix = parsed_matrix.unwrap_or([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
            let extra = appearance_placement(rect, raw_bbox, matrix, flags, rotation);
            let content = stream
                .decompressed_content()
                .map_err(|_| "pdf annotation appearance decode failed".to_string())?;
            let own_resources = stream
                .dict
                .get_deref(b"Resources", document)
                .ok()
                .and_then(|object| object.as_dict().ok())
                .cloned();
            let (resources, raw_resources) = match own_resources {
                Some(own) => {
                    let maps = self.build_maps(&[&own], 1);
                    (maps, own)
                }
                None => (page_maps.clone(), page_raw.clone()),
            };
            let min_x = raw_bbox[0].min(raw_bbox[2]);
            let min_y = raw_bbox[1].min(raw_bbox[3]);
            let max_x = raw_bbox[0].max(raw_bbox[2]);
            let max_y = raw_bbox[1].max(raw_bbox[3]);
            let group = form_group(document, &stream.dict, Some(&resources));
            let form = PdfForm {
                content,
                matrix: parsed_matrix,
                resources,
                bbox: Some([min_x, min_y, max_x, max_y]),
                group,
                raw_resources: Some(raw_resources),
                error: None,
            };
            out.push(PdfAnnotationAppearance {
                form,
                rect: [
                    rect.left as f32 / 1_000_000.0,
                    rect.bottom as f32 / 1_000_000.0,
                    rect.right as f32 / 1_000_000.0,
                    rect.top as f32 / 1_000_000.0,
                ],
                placement: [
                    extra.a as f32,
                    extra.b as f32,
                    extra.c as f32,
                    extra.d as f32,
                    extra.e as f32,
                    extra.f as f32,
                ],
            });
        }
        Ok(())
    }
}
