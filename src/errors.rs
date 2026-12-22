//! Layer errors convert into the engine boundary type (ARCH-TODO A1).

use torcular_syntax::{EngineError, ErrorKind};

use crate::images::{ImageDecodeError, ImageError};
use crate::page::PageTreeError;

impl From<PageTreeError> for EngineError {
    fn from(error: PageTreeError) -> Self {
        let kind = match &error {
            PageTreeError::MissingCatalog | PageTreeError::MissingPageTree => ErrorKind::NotFound,
        };
        EngineError::new(kind)
            .with_context("page tree")
            .with_source(error)
    }
}

impl From<ImageError> for EngineError {
    fn from(error: ImageError) -> Self {
        let kind = match &error {
            ImageError::PageTree(_) => ErrorKind::NotFound,
            ImageError::PageNotFound(_) => ErrorKind::NotFound,
        };
        EngineError::new(kind)
            .with_context("image extraction")
            .with_source(error)
    }
}

impl From<ImageDecodeError> for EngineError {
    fn from(error: ImageDecodeError) -> Self {
        let kind = match &error {
            ImageDecodeError::Metadata(_) => ErrorKind::InvalidInput,
            ImageDecodeError::Codec(_) => ErrorKind::Unsupported,
        };
        EngineError::new(kind)
            .with_context("image decode")
            .with_source(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_tree_and_image_errors_map_to_stable_kinds() {
        assert_eq!(
            EngineError::from(PageTreeError::MissingCatalog).kind(),
            ErrorKind::NotFound
        );
        assert_eq!(
            EngineError::from(ImageError::PageNotFound(3)).kind(),
            ErrorKind::NotFound
        );
        assert_eq!(
            EngineError::from(ImageDecodeError::Metadata("width".into())).kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            EngineError::from(ImageDecodeError::Codec("jpx".into())).kind(),
            ErrorKind::Unsupported
        );
    }
}
