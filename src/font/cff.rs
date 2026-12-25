//! CFF and stet-font outline parsing.

use super::*;

impl Font {
    /// Draws one CFF glyph, composing the deprecated four-argument `endchar`
    /// seac from its StandardEncoding base and accent components
    /// (Type 2 charstring spec, `endchar`; stet reports both codes).
    pub(crate) fn cff_outline_to(
        &self,
        font: &CffFont,
        gid: u32,
        size: f64,
        pen: &mut impl OutlinePen,
    ) -> bool {
        let Some(charstring) = font.char_strings.get(gid as usize) else {
            return false;
        };
        // A CID-keyed font selects its Private DICT (and therefore its local
        // subroutines) per glyph through /FDSelect (CFF spec, FDSelect).  The
        // top-level local subrs are empty for such a face, so using them makes
        // every charstring that calls a subroutine come out wrong
        // (2404.02827.pdf's FandolSong: glyphs drew, faint and incomplete).
        let fd = if font.is_cid {
            font.fd_select
                .get(gid as usize)
                .copied()
                .and_then(|index| font.fd_array.get(index as usize))
        } else {
            None
        };
        let (local_subrs, default_width_x, nominal_width_x) = match fd {
            Some(entry) => (
                &entry.local_subrs,
                entry.default_width_x,
                entry.nominal_width_x,
            ),
            None => (
                &font.local_subrs,
                font.default_width_x,
                font.nominal_width_x,
            ),
        };
        let Ok(result) = execute_type2_charstring(
            charstring,
            local_subrs,
            &font.global_subrs,
            default_width_x,
            nominal_width_x,
            false,
        ) else {
            return false;
        };
        if let Some((adx, ady, bchar, achar)) = result.seac {
            let base_gid = type1_standard_name(bchar)
                .and_then(|name| font.charset.iter().position(|candidate| candidate == name));
            let accent_gid = type1_standard_name(achar)
                .and_then(|name| font.charset.iter().position(|candidate| candidate == name));
            let (Some(base_gid), Some(accent_gid)) = (base_gid, accent_gid) else {
                // A component is genuinely unresolvable: draw nothing.
                return false;
            };
            let base = execute_type2_charstring(
                &font.char_strings[base_gid],
                &font.local_subrs,
                &font.global_subrs,
                font.default_width_x,
                font.nominal_width_x,
                false,
            );
            let accent = execute_type2_charstring(
                &font.char_strings[accent_gid],
                &font.local_subrs,
                &font.global_subrs,
                font.default_width_x,
                font.nominal_width_x,
                false,
            );
            let (Ok(base), Ok(accent)) = (base, accent) else {
                return false;
            };
            emit_stet_path(
                &base.path,
                font.font_matrix[0],
                font.font_matrix[3],
                size,
                (0.0, 0.0),
                pen,
            );
            emit_stet_path(
                &accent.path,
                font.font_matrix[0],
                font.font_matrix[3],
                size,
                (adx, ady),
                pen,
            );
            return true;
        }
        emit_stet_path(
            &result.path,
            font.font_matrix[0],
            font.font_matrix[3],
            size,
            (0.0, 0.0),
            pen,
        );
        true
    }

    pub(crate) fn stet_outline_to(&self, code: u32, size: f64, pen: &mut impl OutlinePen) -> bool {
        if let Some(font) = self.type1_program() {
            let name = self
                .simple_glyph_names
                .get(code as usize)
                .filter(|name| !name.is_empty())
                .cloned()
                .or_else(|| font.encoding.get(code as usize).cloned());
            let Some(name) = name else {
                return false;
            };
            let Some(charstring) = font.charstrings.get(&name) else {
                return false;
            };
            let lookup = |name: &str| font.charstrings.get(name).cloned();
            let Ok(result) =
                execute_charstring_ex(charstring, &font.subrs, font.len_iv, false, Some(&lookup))
            else {
                return false;
            };
            emit_stet_path(
                &result.path,
                font.font_matrix[0],
                font.font_matrix[3],
                size,
                (0.0, 0.0),
                pen,
            );
            return true;
        }
        if let Some(font) = self.cff_program() {
            let Some(gid) = self.cff_glyph_index(code, 1) else {
                return false;
            };
            return self.cff_outline_to(font, gid, size, pen);
        }
        false
    }
}
