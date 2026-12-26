//! `/PatternType 1` tiling-pattern resource parsing.

use super::*;

impl<'a, 'r> Builder<'a, 'r> {
    pub(super) fn tiling_pattern_resource(
        &mut self,
        object_id: Option<ObjectId>,
        stream: &torcular_syntax::lopdf::Stream,
        parent_dicts: &[&Dictionary],
        base_maps: &ResourceMaps,
        depth: u8,
    ) -> PdfPatternResource {
        if depth >= 8 {
            return PdfPatternResource::Unsupported(
                "pdf tiling pattern nesting is too deep".to_string(),
            );
        }
        if object_id.is_some_and(|id| self.visiting.contains(&id)) {
            return PdfPatternResource::Unsupported(
                "recursive pdf tiling pattern resources".to_string(),
            );
        }
        let dict = &stream.dict;
        let bbox = dict
            .get_deref(b"BBox", self.document)
            .ok()
            .and_then(|object| object.as_array().ok())
            .and_then(|array| {
                if array.len() != 4 {
                    return None;
                }
                let mut values = [0.0f32; 4];
                for (slot, value) in values.iter_mut().zip(array.iter()) {
                    *slot = deref(self.document, value).as_float().ok()?;
                }
                Some([
                    values[0].min(values[2]),
                    values[1].min(values[3]),
                    values[0].max(values[2]),
                    values[1].max(values[3]),
                ])
            });
        let Some(bbox) = bbox else {
            return PdfPatternResource::Unsupported(
                "pdf tiling pattern has no valid /BBox".to_string(),
            );
        };
        if !bbox.iter().all(|value| value.is_finite()) || bbox[2] <= bbox[0] || bbox[3] <= bbox[1] {
            return PdfPatternResource::Unsupported(
                "pdf tiling pattern /BBox is degenerate".to_string(),
            );
        }
        let paint_type = dict
            .get_deref(b"PaintType", self.document)
            .ok()
            .and_then(|value| value.as_i64().ok());
        let colored = match paint_type {
            Some(1) => true,
            Some(2) => false,
            Some(other) => {
                return PdfPatternResource::Unsupported(format!(
                    "pdf tiling pattern PaintType {other} is not supported"
                ))
            }
            None => {
                return PdfPatternResource::Unsupported(
                    "pdf tiling pattern has no PaintType".to_string(),
                )
            }
        };
        let step = |key: &[u8]| -> Option<f32> {
            dict.get_deref(key, self.document)
                .ok()
                .and_then(|value| value.as_float().ok())
        };
        let Some(x_step) = step(b"XStep") else {
            return PdfPatternResource::Unsupported("pdf tiling pattern has no /XStep".to_string());
        };
        let Some(y_step) = step(b"YStep") else {
            return PdfPatternResource::Unsupported("pdf tiling pattern has no /YStep".to_string());
        };
        if !x_step.is_finite() || !y_step.is_finite() || x_step <= 0.0 || y_step <= 0.0 {
            return PdfPatternResource::Unsupported(
                "pdf tiling pattern /XStep or /YStep is invalid".to_string(),
            );
        }
        let matrix = match dict.get(b"Matrix") {
            Err(_) => [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            Ok(value) => match matrix_values(self.document, value) {
                Some(matrix) if matrix.iter().all(|value| value.is_finite()) => matrix,
                _ => {
                    return PdfPatternResource::Unsupported(
                        "pdf tiling pattern has an invalid /Matrix".to_string(),
                    )
                }
            },
        };
        let Ok(content) = stream.decompressed_content() else {
            return PdfPatternResource::Unsupported(
                "pdf tiling pattern stream could not be decoded".to_string(),
            );
        };
        let own = stream
            .dict
            .get_deref(b"Resources", self.document)
            .ok()
            .and_then(|object| object.as_dict().ok())
            .cloned();
        let resources = match &own {
            Some(resources) => {
                let child_dicts = [resources];
                let raw_resources = merge_resource_dicts(&child_dicts);
                if let Some(id) = object_id {
                    self.visiting.push(id);
                }
                let maps = self.build_maps(&child_dicts, depth + 1);
                if object_id.is_some() {
                    self.visiting.pop();
                }
                (maps, raw_resources)
            }
            None => {
                let mut maps = base_maps.clone();
                maps.patterns.clear();
                (maps, merge_resource_dicts(parent_dicts))
            }
        };
        let (resources, raw_resources) = resources;
        let id = self.next_pattern_id;
        self.next_pattern_id = self.next_pattern_id.saturating_add(1);
        PdfPatternResource::Tiling(PdfTilingPattern {
            id,
            form: PdfForm {
                content,
                matrix: None,
                resources,
                bbox: Some(bbox),
                group: None,
                raw_resources: Some(raw_resources),
                error: None,
            },
            matrix,
            bbox,
            x_step,
            y_step,
            colored,
        })
    }
}
