//! Page transitions (`/Trans` + `/Dur`) mapped to Acrobat's JS names.

use torcular_syntax::{Document, Object};

/// One page's display/transition settings.
#[derive(Clone, Debug, PartialEq)]
pub struct PageTransition {
    /// 1-based page number.
    pub page: u32,
    /// `/Dur`: seconds before automatic advance; `-1` disables it.
    pub duration: f64,
    /// Acrobat transition name, `Replace` when the page has no `/Trans`.
    pub transition: String,
    /// Transition effect duration (`/Trans /D`), seconds.
    pub trans_duration: f64,
}

pub fn document_page_transitions(document: &Document) -> Vec<PageTransition> {
    document
        .get_pages()
        .values()
        .enumerate()
        .map(|(index, page_id)| {
            let page = document.get_dictionary(*page_id).ok();
            let duration = page
                .and_then(|dict| dict.get(b"Dur").ok())
                .and_then(|value| value.as_float().ok())
                .unwrap_or(-1.0);
            let (transition, trans_duration) = page
                .and_then(|dict| dict.get_deref(b"Trans", document).ok())
                .and_then(|value| value.as_dict().ok())
                .map(transition_from_dict)
                .unwrap_or_else(|| ("Replace".to_string(), 0.0));
            PageTransition {
                page: index as u32 + 1,
                duration: f64::from(duration),
                transition,
                trans_duration,
            }
        })
        .collect()
}

fn name<'a>(dict: &'a torcular_syntax::Dictionary, key: &[u8]) -> Option<&'a [u8]> {
    dict.get(key).ok().and_then(|value| value.as_name().ok())
}

fn transition_from_dict(dict: &torcular_syntax::Dictionary) -> (String, f64) {
    let duration = dict
        .get(b"D")
        .ok()
        .and_then(|value| value.as_float().ok())
        .unwrap_or(0.0);
    let style = name(dict, b"S").unwrap_or(b"Replace");
    let direction = name(dict, b"Di");
    let dimension = name(dict, b"Dm");
    let motion = name(dict, b"M");
    let transition = match style {
        b"Split" => match (dimension, motion) {
            (Some(b"V"), Some(b"O")) => "SplitVerticalOut",
            (Some(b"V"), Some(b"I")) => "SplitVerticalIn",
            (_, Some(b"O")) => "SplitHorizontalOut",
            _ => "SplitHorizontalIn",
        },
        b"Blinds" => {
            if dimension == Some(b"V") {
                "BlindsVertical"
            } else {
                "BlindsHorizontal"
            }
        }
        b"Box" => {
            if motion == Some(b"O") {
                "BoxOut"
            } else {
                "BoxIn"
            }
        }
        b"Wipe" => match direction {
            Some(b"L") => "WipeLeft",
            Some(b"U") => "WipeUp",
            Some(b"D") => "WipeDown",
            _ => "WipeRight",
        },
        b"Glitter" => match direction {
            Some(b"D") => "GlitterDown",
            Some(b"RD") => "GlitterRightDown",
            _ => "GlitterRight",
        },
        b"Dissolve" => "Dissolve",
        b"R" => "Random",
        _ => "Replace",
    };
    (transition.to_string(), f64::from(duration))
}
