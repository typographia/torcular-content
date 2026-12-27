//! Document- and page-level JavaScript actions.
//!
//! Catalog `/OpenAction` and `/AA` entries and page `/AA` entries hold
//! JavaScript actions just like field actions.  The content crate only
//! surfaces the source text; executing it stays with a JS provider.

use std::collections::BTreeMap;

use torcular_syntax::lopdf::{Document, Object};

use crate::forms::{action_script, resolve};

/// Actions attached to one page (`/AA /O` and `/AA /C`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PageActions {
    pub open: Option<String>,
    pub close: Option<String>,
}

/// Document-level actions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DocumentActions {
    /// Catalog `/OpenAction` when it is a JavaScript action.
    pub open: Option<String>,
    /// Catalog `/AA` entries keyed by event (`WC`, `WS`, `DS`, `WP`, `DP`).
    pub events: BTreeMap<String, String>,
    /// Page additional actions, keyed by the 1-based page number.
    pub pages: BTreeMap<u32, PageActions>,
}

impl DocumentActions {
    pub fn is_empty(&self) -> bool {
        self.open.is_none() && self.events.is_empty() && self.pages.is_empty()
    }
}

/// Collect the document- and page-level JavaScript actions.
pub fn document_actions(document: &Document) -> DocumentActions {
    let mut actions = DocumentActions::default();
    if let Ok(catalog) = document.catalog() {
        actions.open = action_script(document, catalog.get_opt(b"OpenAction"));
        if let Ok(aa) = catalog.get_deref(b"AA", document).and_then(Object::as_dict) {
            for key in [b"WC".as_slice(), b"WS", b"DS", b"WP", b"DP"] {
                let name = String::from_utf8_lossy(key).into_owned();
                if let Some(script) = action_script(document, aa.get_opt(key)) {
                    actions.events.insert(name, script);
                }
            }
        }
    }
    for (number, id) in document.get_pages() {
        let Ok(page) = document.get_dictionary(id) else {
            continue;
        };
        let Ok(aa) = page.get_deref(b"AA", document).and_then(Object::as_dict) else {
            continue;
        };
        let page_actions = PageActions {
            open: action_script(document, aa.get_opt(b"O")),
            close: action_script(document, aa.get_opt(b"C")),
        };
        if page_actions.open.is_some() || page_actions.close.is_some() {
            actions.pages.insert(number, page_actions);
        }
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Object, StringFormat};

    fn script(text: &str) -> Object {
        Object::String(text.as_bytes().to_vec().into(), StringFormat::Literal)
    }

    #[test]
    fn collects_open_and_page_actions() {
        let mut document = Document::with_version("1.7");
        let action = document.add_object(dictionary! {
            "S" => "JavaScript",
            "JS" => script("app.alert('opened');"),
        });
        let page_aa = document.add_object(dictionary! {
            "O" => Object::Reference(action),
        });
        let page = document.add_object(dictionary! {
            "Type" => "Page",
            "AA" => Object::Reference(page_aa),
        });
        let pages = document.add_object(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page)],
            "Count" => 1,
        });
        let catalog = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages),
            "OpenAction" => Object::Reference(action),
        });
        document.trailer.set("Root", catalog);
        let actions = document_actions(&document);
        assert_eq!(actions.open.as_deref(), Some("app.alert('opened');"));
        assert_eq!(
            actions.pages.get(&1).and_then(|page| page.open.as_deref()),
            Some("app.alert('opened');")
        );
    }
}
