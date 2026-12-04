//! MEMBRANE: the size of a text without a mesh.

use alloc::sync::Arc;

use emath::{Rect, Vec2};

use crate::text::{Galley, PlacedRow};

/// The layout of a text without a mesh, from [`crate::FontsView::measure_text`].
///
/// The rect and the rows are equal to those of the galley that [`crate::FontsView::layout_job`]
/// gives for the same job, because both functions run the same layout code.
/// The type gives no access to the galley, because the galley has no mesh and cannot be painted.
#[derive(Clone)]
pub struct MeasuredText {
    galley: Arc<Galley>,
}

impl MeasuredText {
    pub(super) fn new(galley: Arc<Galley>) -> Self {
        Self { galley }
    }

    /// See [`Galley::rect`].
    #[inline]
    pub fn rect(&self) -> Rect {
        self.galley.rect
    }

    /// See [`Galley::size`].
    #[inline]
    pub fn size(&self) -> Vec2 {
        self.galley.size()
    }

    /// See [`Galley::intrinsic_size`].
    #[inline]
    pub fn intrinsic_size(&self) -> Vec2 {
        self.galley.intrinsic_size()
    }

    /// The rows of the galley, with the glyph positions. The rows have no mesh.
    #[inline]
    pub fn rows(&self) -> &[PlacedRow] {
        &self.galley.rows
    }
}
