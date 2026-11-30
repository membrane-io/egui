use crate::*;

/// How a closed [`PathShape`] is filled.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub enum PathFill {
    /// A single color. [`Color32::TRANSPARENT`] means no fill.
    Solid(Color32),
    /// A linear gradient. The tessellator samples it at each fill vertex.
    ///
    /// [`LinearGradient::start`] and [`LinearGradient::end`] use the same coordinate space as
    /// [`PathShape::points`] (egui logical points in paint / layer space).
    ///
    /// Two stops are exact on any mesh. Three or more stops clip the fill into one band per stop
    /// pair so a triangle never crosses a stop.
    Linear(crate::LinearGradient),
}

impl Default for PathFill {
    #[inline]
    fn default() -> Self {
        Self::Solid(Color32::TRANSPARENT)
    }
}

impl From<Color32> for PathFill {
    #[inline]
    fn from(color: Color32) -> Self {
        Self::Solid(color)
    }
}

impl From<crate::LinearGradient> for PathFill {
    #[inline]
    fn from(gradient: crate::LinearGradient) -> Self {
        Self::Linear(gradient)
    }
}

impl PathFill {
    /// Whether this fill paints anything.
    #[inline]
    pub fn is_active(&self) -> bool {
        match self {
            Self::Solid(color) => *color != Color32::TRANSPARENT,
            Self::Linear(_) => true,
        }
    }

    /// A mutable borrow of the linear gradient, when this fill is linear.
    #[inline]
    pub fn as_linear_mut(&mut self) -> Option<&mut crate::LinearGradient> {
        match self {
            Self::Linear(gradient) => Some(gradient),
            Self::Solid(_) => None,
        }
    }
}

/// A path which can be stroked and/or filled (if closed).
///
/// If you want a path of varying width, use [`BandShape`] instead.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub struct PathShape {
    /// Filled paths should prefer clockwise order.
    pub points: Vec<Pos2>,

    /// If true, connect the first and last of the points together.
    /// This is required when [`Self::fill`] is active.
    pub closed: bool,

    /// Fill for closed paths. Use [`PathFill::Solid`] or [`PathFill::Linear`].
    /// A solid [`Color32`] converts with [`From`].
    pub fill: PathFill,

    /// Color and thickness of the line.
    pub stroke: PathStroke,

    /// If `true`, the polygon is assumed convex and a fast triangle fan is used for fill.
    /// If `false`, ear-clipping triangulation is used (slower but correct for concave shapes).
    /// Default: `true` (for backwards compatibility).
    pub convex: bool,
    // TODO(emilk): Add texture support either by supplying uv for each point,
    // or by some transform from points to uv (e.g. a callback or a linear transform matrix).
}

impl PathShape {
    /// A line through many points.
    ///
    /// Use [`Shape::line_segment`] instead if your line only connects two points.
    #[inline]
    pub fn line(points: Vec<Pos2>, stroke: impl Into<PathStroke>) -> Self {
        Self {
            points,
            closed: false,
            fill: PathFill::default(),
            stroke: stroke.into(),
            convex: true,
        }
    }

    /// A line that closes back to the start point again.
    #[inline]
    pub fn closed_line(points: Vec<Pos2>, stroke: impl Into<PathStroke>) -> Self {
        Self {
            points,
            closed: true,
            fill: PathFill::default(),
            stroke: stroke.into(),
            convex: true,
        }
    }

    /// A convex polygon with a fill and optional stroke.
    ///
    /// The most performant winding order is clockwise.
    #[inline]
    pub fn convex_polygon(
        points: Vec<Pos2>,
        fill: impl Into<PathFill>,
        stroke: impl Into<PathStroke>,
    ) -> Self {
        Self {
            points,
            closed: true,
            fill: fill.into(),
            stroke: stroke.into(),
            convex: true,
        }
    }

    /// A closed polygon that may be concave (non-convex).
    ///
    /// Uses ear-clipping triangulation for the fill, which is slower than
    /// the triangle fan used for convex polygons but produces correct results
    /// for any simple (non-self-intersecting) polygon.
    #[inline]
    pub fn polygon(
        points: Vec<Pos2>,
        fill: impl Into<PathFill>,
        stroke: impl Into<PathStroke>,
    ) -> Self {
        Self {
            points,
            closed: true,
            fill: fill.into(),
            stroke: stroke.into(),
            convex: false,
        }
    }

    /// Sets a linear gradient fill.
    #[inline]
    pub fn with_fill_gradient(mut self, gradient: crate::LinearGradient) -> Self {
        self.fill = PathFill::Linear(gradient);
        self
    }

    /// Whether this path paints a fill (solid or gradient).
    #[inline]
    pub fn has_fill(&self) -> bool {
        self.fill.is_active()
    }

    /// The visual bounding rectangle (includes stroke width)
    #[inline]
    pub fn visual_bounding_rect(&self) -> Rect {
        if !self.has_fill() && self.stroke.is_empty() {
            Rect::NOTHING
        } else {
            Rect::from_points(&self.points).expand(self.stroke.width * 0.5)
        }
    }
}

impl From<PathShape> for Shape {
    #[inline(always)]
    fn from(shape: PathShape) -> Self {
        Self::Path(shape)
    }
}
