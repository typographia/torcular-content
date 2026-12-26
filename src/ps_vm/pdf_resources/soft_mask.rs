//! `/SMask` parsing for ExtGState resources.

use super::*;

impl<'a, 'r> Builder<'a, 'r> {
    pub(super) fn ext_gstate_resource(&mut self, value: &Object, depth: u8) -> ExtGState {
        let mut state = parse_ext_gstate(self.document, value);
        let Ok(dict) = deref(self.document, value).as_dict() else {
            return state;
        };
        let Some(smask) = dict.get_opt(b"SMask") else {
            state.soft_mask_specified = false;
            state.soft_mask = None;
            state.unsupported_soft_mask = false;
            return state;
        };
        state.soft_mask_specified = true;
        state.soft_mask = None;
        state.unsupported_soft_mask = false;
        match deref(self.document, smask) {
            Object::Name(name) if name.as_slice() == b"None" => {}
            Object::Dictionary(mask) => match self.soft_mask_from_dict(mask, depth) {
                Ok(source) => state.soft_mask = Some(source),
                Err(()) => state.unsupported_soft_mask = true,
            },
            _ => state.unsupported_soft_mask = true,
        }
        state
    }

    fn soft_mask_from_dict(
        &mut self,
        mask: &Dictionary,
        depth: u8,
    ) -> Result<PdfSoftMaskSource, ()> {
        if depth > 8 {
            return Err(());
        }
        let doc = self.document;
        let luminosity = mask
            .get_deref(b"S", doc)
            .ok()
            .and_then(|value| value.as_name().ok())
            .map(|name| name == b"Luminosity")
            .unwrap_or(true);
        let g_object = mask.get_opt(b"G").ok_or(())?;
        let object_id = g_object.as_reference().ok();
        let stream = deref(doc, g_object).as_stream().map_err(|_| ())?;
        let content = stream.decompressed_content().map_err(|_| ())?;
        let raw_bbox = bbox_from_stream(stream).ok_or(())?;
        if !raw_bbox.iter().all(|value| value.is_finite()) {
            return Err(());
        }
        let bbox = [
            raw_bbox[0].min(raw_bbox[2]),
            raw_bbox[1].min(raw_bbox[3]),
            raw_bbox[0].max(raw_bbox[2]),
            raw_bbox[1].max(raw_bbox[3]),
        ];
        if bbox[2] <= bbox[0] || bbox[3] <= bbox[1] {
            return Err(());
        }
        let matrix = matrix_from_stream(stream)
            .filter(|matrix| matrix.iter().all(|value| value.is_finite()));
        let own = stream
            .dict
            .get_deref(b"Resources", doc)
            .ok()
            .and_then(|value| value.as_dict().ok())
            .cloned();
        let (resources, raw_resources, page_fallback) = if let Some(own) = own {
            if let Some(id) = object_id {
                if self.visiting.contains(&id) {
                    return Err(());
                }
                self.visiting.push(id);
            }
            let maps = self.build_maps(&[&own], depth + 1);
            if object_id.is_some() {
                self.visiting.pop();
            }
            (maps, Some(own), false)
        } else {
            (ResourceMaps::default(), None, true)
        };
        let backdrop = if luminosity {
            Some(crate::interp::soft_mask_backdrop(doc, mask))
        } else {
            None
        };
        let transfer = mask
            .get_opt(b"TR2")
            .or_else(|| mask.get_opt(b"TR"))
            .and_then(|object| crate::interp::parse_function(doc, object))
            .map(|function| {
                let mut table = [0u8; 256];
                for (index, slot) in table.iter_mut().enumerate() {
                    let value = function.eval(index as f32 / 255.0);
                    *slot = (value.first().copied().unwrap_or(0.0).clamp(0.0, 1.0) * 255.0).round()
                        as u8;
                }
                table
            });
        let group = super::form_group(doc, &stream.dict, Some(&resources));
        Ok(PdfSoftMaskSource {
            luminosity,
            form: PdfForm {
                content,
                matrix,
                resources,
                bbox: Some(bbox),
                group,
                raw_resources,
                error: None,
            },
            page_fallback,
            backdrop,
            transfer,
        })
    }
}
