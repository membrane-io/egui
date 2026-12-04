use alloc::sync::Arc;

use emath::OrderedFloat;
use nohash_hasher::IntMap;

use crate::text::{
    ByteIndex, Galley, LayoutJob, LayoutSection,
    fonts::FontsImpl,
    text_layout::{Paragraph, layout_shaped, shape_paragraphs},
};

/// A laid-out [`Galley`], and what we need to know to evict it.
struct CachedGalley {
    /// When it was last used
    last_used: u32,

    /// Hashes of all other entries this one depends on for quick re-layout.
    /// Their `last_used`s should be updated alongside this one to make sure they're
    /// not evicted.
    children: Option<Arc<[u64]>>,

    galley: Arc<Galley>,
}

/// MEMBRANE: the shaped paragraphs of a job, and what we need to know to evict them.
struct CachedShape {
    /// When it was last used
    last_used: u32,

    paragraphs: Arc<[Paragraph]>,
}

/// MEMBRANE: the use of the galley that a layout makes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LayoutPurpose {
    /// The caller paints the galley.
    ///
    /// The layout uses a shape from the shape cache, but it adds no shape to that cache.
    /// The layout adds the galley to the galley cache.
    Paint,

    /// The caller reads only the size and the rows of the galley.
    ///
    /// The layout adds the shape to the shape cache, so that a later layout of the same text at
    /// another wrap width does not shape the text again. The galley has no mesh, so the layout
    /// does not add it to the galley cache.
    Measure,
}

/// Memoizes [`LayoutJob`] → [`Galley`], so that repeated layout of the same text is cheap.
///
/// Entries not used during a frame are evicted in [`Self::flush_cache`].
#[derive(Default)]
pub(super) struct GalleyCache {
    /// Frame counter used to do garbage collection on the cache
    generation: u32,
    cache: IntMap<u64, CachedGalley>,

    /// MEMBRANE: the shaped paragraphs for each [`shape_hash`].
    ///
    /// Only a [`LayoutPurpose::Measure`] layout adds a shape. A text that the application only
    /// paints thus keeps no second copy of its glyphs. The glyphs contain atlas positions, and
    /// the shapes are in the same struct as the galleys, so the atlas resets clear both.
    shapes: IntMap<u64, CachedShape>,
}

impl GalleyCache {
    fn layout_internal(
        &mut self,
        fonts: &mut FontsImpl,
        mut job: LayoutJob,
        pixels_per_point: f32,
        allow_split_paragraphs: bool,
        purpose: LayoutPurpose,
    ) -> (u64, Arc<Galley>) {
        if job.wrap.max_width.is_finite() {
            // Protect against rounding errors in egui layout code.

            // Say the user asks to wrap at width 200.0.
            // The text layout wraps, and reports that the final width was 196.0 points.
            // This then trickles up the `Ui` chain and gets stored as the width for a tooltip (say).
            // On the next frame, this is then set as the max width for the tooltip,
            // and we end up calling the text layout code again, this time with a wrap width of 196.0.
            // Except, somewhere in the `Ui` chain with added margins etc, a rounding error was introduced,
            // so that we actually set a wrap-width of 195.9997 instead.
            // Now the text that fit perfrectly at 196.0 needs to wrap one word earlier,
            // and so the text re-wraps and reports a new width of 185.0 points.
            // And then the cycle continues.

            // So we limit max_width to integers.

            // Related issues:
            // * https://github.com/emilk/egui/issues/4927
            // * https://github.com/emilk/egui/issues/4928
            // * https://github.com/emilk/egui/issues/5084
            // * https://github.com/emilk/egui/issues/5163

            job.wrap.max_width = job.wrap.max_width.round();
        }

        let hash = crate::util::hash((&job, OrderedFloat(pixels_per_point))); // TODO(emilk): even faster hasher?

        let galley = match self.cache.entry(hash) {
            std::collections::hash_map::Entry::Occupied(entry) => {
                // The job was found in cache - no need to re-layout.
                let cached = entry.into_mut();
                cached.last_used = self.generation;

                let galley = Arc::clone(&cached.galley);
                if let Some(children) = &cached.children {
                    // The point of `allow_split_paragraphs` is to split large jobs into paragraph,
                    // and then cache each paragraph individually.
                    // That way, if we edit a single paragraph, only that paragraph will be re-layouted.
                    // For that to work we need to keep all the child/paragraph
                    // galleys alive while the parent galley is alive:
                    for child_hash in Arc::clone(children).iter() {
                        if let Some(cached_child) = self.cache.get_mut(child_hash) {
                            cached_child.last_used = self.generation;
                        }
                    }
                }

                galley
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                let job = Arc::new(job);
                if allow_split_paragraphs && should_cache_each_paragraph_individually(&job) {
                    let (child_galleys, child_hashes) = self.layout_each_paragraph_individually(
                        fonts,
                        &job,
                        pixels_per_point,
                        purpose,
                    );
                    debug_assert_eq!(
                        child_hashes.len(),
                        child_galleys.len(),
                        "Bug in `layout_each_paragraph_individually`"
                    );
                    let galley = Arc::new(Galley::concat(job, &child_galleys, pixels_per_point));

                    if purpose == LayoutPurpose::Paint {
                        self.cache.insert(
                            hash,
                            CachedGalley {
                                last_used: self.generation,
                                children: Some(child_hashes.into()),
                                galley: Arc::clone(&galley),
                            },
                        );
                    }
                    galley
                } else {
                    let paragraphs = Self::shaped_paragraphs(
                        &mut self.shapes,
                        self.generation,
                        fonts,
                        pixels_per_point,
                        &job,
                        purpose,
                    );
                    let tessellate = purpose == LayoutPurpose::Paint;
                    let galley =
                        layout_shaped(fonts, pixels_per_point, job, paragraphs, tessellate);
                    let galley = Arc::new(galley);
                    if purpose == LayoutPurpose::Paint {
                        entry.insert(CachedGalley {
                            last_used: self.generation,
                            children: None,
                            galley: Arc::clone(&galley),
                        });
                    }
                    galley
                }
            }
        };

        (hash, galley)
    }

    /// MEMBRANE: the shaped paragraphs of `job`.
    ///
    /// The function uses the cached shape if there is one. Only a [`LayoutPurpose::Measure`]
    /// layout adds a new shape to the cache. The galley cache holds a borrow of its own map when
    /// it calls this function, so the function takes the map of the shapes and not `self`.
    fn shaped_paragraphs(
        shapes: &mut IntMap<u64, CachedShape>,
        generation: u32,
        fonts: &mut FontsImpl,
        pixels_per_point: f32,
        job: &LayoutJob,
        purpose: LayoutPurpose,
    ) -> Vec<Paragraph> {
        if job.wrap.max_rows == 0 || (purpose == LayoutPurpose::Paint && shapes.is_empty()) {
            return shape_paragraphs(fonts, pixels_per_point, job);
        }
        match shapes.entry(shape_hash(job, pixels_per_point)) {
            std::collections::hash_map::Entry::Occupied(entry) => {
                let cached = entry.into_mut();
                cached.last_used = generation;
                cached.paragraphs.to_vec()
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                let paragraphs = shape_paragraphs(fonts, pixels_per_point, job);
                if purpose == LayoutPurpose::Measure {
                    entry.insert(CachedShape {
                        last_used: generation,
                        paragraphs: paragraphs.as_slice().into(),
                    });
                }
                paragraphs
            }
        }
    }

    pub(super) fn layout(
        &mut self,
        fonts: &mut FontsImpl,
        pixels_per_point: f32,
        job: LayoutJob,
        allow_split_paragraphs: bool,
        purpose: LayoutPurpose,
    ) -> Arc<Galley> {
        self.layout_internal(
            fonts,
            job,
            pixels_per_point,
            allow_split_paragraphs,
            purpose,
        )
        .1
    }

    /// Split on `\n` and lay out (and cache) each paragraph individually.
    fn layout_each_paragraph_individually(
        &mut self,
        fonts: &mut FontsImpl,
        job: &LayoutJob,
        pixels_per_point: f32,
        purpose: LayoutPurpose,
    ) -> (Vec<Arc<Galley>>, Vec<u64>) {
        profiling::function_scope!();

        let mut current_section = 0;
        let mut start = 0;
        let mut max_rows_remaining = job.wrap.max_rows;
        let mut child_galleys = Vec::new();
        let mut child_hashes = Vec::new();

        while start < job.text.len() {
            let is_first_paragraph = start == 0;
            // `end` will not include the `\n` since we don't want to create an empty row in our
            // split galley
            let mut end = job.text[start..]
                .find('\n')
                .map_or(job.text.len(), |i| start + i);
            if end == job.text.len() - 1 && job.text.ends_with('\n') {
                end += 1; // If the text ends with a newline, we include it in the last paragraph.
            }

            let mut paragraph_job = LayoutJob {
                text: job.text[start..end].to_owned(),
                wrap: crate::text::TextWrapping {
                    max_rows: max_rows_remaining,
                    ..job.wrap
                },
                sections: Vec::new(),
                break_on_newline: job.break_on_newline,
                halign: job.halign,
                justify: job.justify,
                first_row_min_height: if is_first_paragraph {
                    job.first_row_min_height
                } else {
                    0.0
                },
                round_output_to_gui: job.round_output_to_gui,
                keep_trailing_whitespace: job.keep_trailing_whitespace,
            };

            // Add overlapping sections:
            for section in &job.sections[current_section..job.sections.len()] {
                let LayoutSection {
                    leading_space,
                    wrap_indent,
                    byte_range: section_range,
                    format,
                } = section;

                // `start` and `end` are the byte range of the current paragraph.
                // How does the current section overlap with the paragraph range?

                if section_range.end <= ByteIndex(start) {
                    // The section is behind us
                    current_section += 1;
                } else if ByteIndex(end) < section_range.start {
                    break; // Haven't reached this one yet.
                } else {
                    // Section range overlaps with paragraph range
                    debug_assert!(
                        section_range.start <= section_range.end,
                        "Bad byte_range: {section_range:?}"
                    );
                    let new_range = section_range.start.saturating_sub(start)
                        ..(section_range.end.min(ByteIndex(end))).saturating_sub(start);
                    debug_assert!(
                        new_range.start <= new_range.end,
                        "Bad new section range: {new_range:?}"
                    );
                    paragraph_job.sections.push(LayoutSection {
                        leading_space: if ByteIndex(start) <= section_range.start {
                            *leading_space
                        } else {
                            0.0
                        },
                        wrap_indent: *wrap_indent,
                        byte_range: new_range,
                        format: format.clone(),
                    });
                }
            }

            // TODO(emilk): we could lay out each paragraph in parallel to get a nice speedup on multicore machines.
            let (hash, galley) =
                self.layout_internal(fonts, paragraph_job, pixels_per_point, false, purpose);
            child_hashes.push(hash);

            // This will prevent us from invalidating cache entries unnecessarily:
            if max_rows_remaining != usize::MAX {
                max_rows_remaining -= galley.rows.len();
            }

            let elided = galley.elided;
            child_galleys.push(galley);
            if elided {
                break;
            }

            start = end + 1;
        }

        (child_galleys, child_hashes)
    }

    pub fn num_galleys_in_cache(&self) -> usize {
        self.cache.len()
    }

    /// Must be called once per frame to clear the [`Galley`] cache.
    pub fn flush_cache(&mut self) {
        let current_generation = self.generation;
        self.cache.retain(|_key, cached| {
            cached.last_used == current_generation // only keep those that were used this frame
        });
        self.shapes
            .retain(|_key, cached| cached.last_used == current_generation);
        self.generation = self.generation.wrapping_add(1);
    }
}

/// MEMBRANE: the cache key of the shaped paragraphs of `job`.
///
/// The key contains only the fields that the shape step reads. The wrap settings, the alignment
/// and the colors are not in the key, so one shape serves all the wrap widths and all the colors.
/// The cache compares only this hash and not the jobs, the same as the galley cache does.
fn shape_hash(job: &LayoutJob, pixels_per_point: f32) -> u64 {
    struct ShapeKey<'a> {
        job: &'a LayoutJob,
        pixels_per_point: f32,
    }

    impl core::hash::Hash for ShapeKey<'_> {
        fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
            // The destructure gives a compile error when a new field is added. Then decide if the
            // shape step reads the new field.
            let LayoutJob {
                text,
                sections,
                wrap: _,
                first_row_min_height: _,
                break_on_newline,
                halign: _,
                justify: _,
                round_output_to_gui: _,
                keep_trailing_whitespace: _,
            } = self.job;
            text.hash(state);
            break_on_newline.hash(state);
            sections.len().hash(state);
            for section in sections {
                let LayoutSection {
                    leading_space,
                    wrap_indent,
                    byte_range,
                    format,
                } = section;
                OrderedFloat(*leading_space).hash(state);
                OrderedFloat(*wrap_indent).hash(state);
                byte_range.hash(state);
                let crate::text::TextFormat {
                    font_id,
                    extra_letter_spacing,
                    line_height,
                    color: _,
                    background: _,
                    expand_bg: _,
                    background_margin,
                    background_corner_radius: _,
                    background_stroke: _,
                    coords,
                    italics: _,
                    underline: _,
                    strikethrough: _,
                    valign: _,
                } = format;
                font_id.hash(state);
                OrderedFloat(*extra_letter_spacing).hash(state);
                line_height.map(OrderedFloat).hash(state);
                background_margin.hash(state);
                coords.hash(state);
            }
            OrderedFloat(self.pixels_per_point).hash(state);
        }
    }

    crate::util::hash(ShapeKey {
        job,
        pixels_per_point,
    })
}

/// If true, lay out and cache each paragraph (sections separated by newlines) individually.
///
/// This makes it much faster to re-layout the full text when only a portion of it has changed since last frame, i.e. when editing somewhere in a file with thousands of lines/paragraphs.
fn should_cache_each_paragraph_individually(job: &LayoutJob) -> bool {
    // We currently don't support this elided text, i.e. when `max_rows` is set.
    // Most often, elided text is elided to one row,
    // and so will always be fast to lay out.
    job.break_on_newline && job.wrap.max_rows == usize::MAX && job.text.contains('\n')
}

#[cfg(feature = "default_fonts")]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::{
        FontDefinitions, FontFamily, FontId, TextOptions, TextWrapping, text_layout::layout,
    };
    use crate::{Stroke, text::TextFormat};
    use ecolor::Color32;
    use emath::Align;

    fn jobs() -> Vec<LayoutJob> {
        vec![
            LayoutJob::simple(
                String::default(),
                FontId::new(14.0, FontFamily::Monospace),
                Color32::WHITE,
                f32::INFINITY,
            ),
            LayoutJob::simple(
                "ends with newlines\n\n".to_owned(),
                FontId::new(14.0, FontFamily::Monospace),
                Color32::WHITE,
                f32::INFINITY,
            ),
            LayoutJob::simple(
                "Simple test.".to_owned(),
                FontId::new(14.0, FontFamily::Monospace),
                Color32::WHITE,
                f32::INFINITY,
            ),
            {
                let mut job = LayoutJob::simple(
                    "hi".to_owned(),
                    FontId::default(),
                    Color32::WHITE,
                    f32::INFINITY,
                );
                job.append("\n", 0.0, TextFormat::default());
                job.append("\n", 0.0, TextFormat::default());
                job.append("world", 0.0, TextFormat::default());
                job.wrap.max_rows = 2;
                job
            },
            {
                let mut job = LayoutJob::simple(
                    "Test text with a lot of words\n and a newline.".to_owned(),
                    FontId::new(14.0, FontFamily::Monospace),
                    Color32::WHITE,
                    40.0,
                );
                job.first_row_min_height = 30.0;
                job
            },
            LayoutJob::simple(
                "This some text that may be long.\nDet kanske också finns lite ÅÄÖ här.".to_owned(),
                FontId::new(14.0, FontFamily::Proportional),
                Color32::WHITE,
                50.0,
            ),
            {
                let mut job = LayoutJob {
                    first_row_min_height: 20.0,
                    ..Default::default()
                };
                job.append(
                    "1st paragraph has underline and strikethrough, and has some non-ASCII characters:\n ÅÄÖ.",
                    0.0,
                    TextFormat {
                        font_id: FontId::new(15.0, FontFamily::Monospace),
                        underline: Stroke::new(1.0, Color32::RED),
                        strikethrough: Stroke::new(1.0, Color32::GREEN),
                        ..Default::default()
                    },
                );
                job.append(
                    "2nd paragraph has some leading space.\n",
                    16.0,
                    TextFormat {
                        font_id: FontId::new(14.0, FontFamily::Proportional),
                        ..Default::default()
                    },
                );
                job.append(
                    "3rd paragraph is kind of boring, but has italics.\nAnd a newline",
                    0.0,
                    TextFormat {
                        font_id: FontId::new(10.0, FontFamily::Proportional),
                        italics: true,
                        ..Default::default()
                    },
                );

                job
            },
            {
                // Regression test for <https://github.com/emilk/egui/issues/7378>
                let mut job = LayoutJob::default();
                job.append("\n", 0.0, TextFormat::default());
                job.append("", 0.0, TextFormat::default());
                job
            },
        ]
    }

    #[expect(clippy::print_stdout)]
    #[test]
    fn test_split_paragraphs() {
        for pixels_per_point in [1.0, 2.0_f32.sqrt(), 2.0] {
            let mut fonts = FontsImpl::new(TextOptions::default(), FontDefinitions::default());

            for halign in [Align::Min, Align::Center, Align::Max] {
                for justify in [false, true] {
                    for mut job in jobs() {
                        job.halign = halign;
                        job.justify = justify;

                        let whole = GalleyCache::default().layout(
                            &mut fonts,
                            pixels_per_point,
                            job.clone(),
                            false,
                            LayoutPurpose::Paint,
                        );

                        let split = GalleyCache::default().layout(
                            &mut fonts,
                            pixels_per_point,
                            job.clone(),
                            true,
                            LayoutPurpose::Paint,
                        );

                        for (i, row) in whole.rows.iter().enumerate() {
                            println!(
                                "Whole row {i}: section_index_at_start={}, first glyph section_index: {:?}",
                                row.row.section_index_at_start,
                                row.row.glyphs.first().map(|g| g.section_index)
                            );
                        }
                        for (i, row) in split.rows.iter().enumerate() {
                            println!(
                                "Split row {i}: section_index_at_start={}, first glyph section_index: {:?}",
                                row.row.section_index_at_start,
                                row.row.glyphs.first().map(|g| g.section_index)
                            );
                        }

                        // Don't compare for equaliity; but format with a specific precision and make sure we hit that.
                        // NOTE: we use a rather low precision, because as long as we're within a pixel I think it's good enough.
                        similar_asserts::assert_eq!(
                            format!("{:#.1?}", split),
                            format!("{:#.1?}", whole),
                            "pixels_per_point: {pixels_per_point:.2}, input text: '{}'",
                            job.text
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn test_intrinsic_size() {
        let pixels_per_point = [1.0, 1.3, 2.0, 0.867];
        let max_widths = [40.0, 80.0, 133.0, 200.0];
        let rounded_output_to_gui = [false, true];

        for pixels_per_point in pixels_per_point {
            let mut fonts = FontsImpl::new(TextOptions::default(), FontDefinitions::default());

            for &max_width in &max_widths {
                for round_output_to_gui in rounded_output_to_gui {
                    for mut job in jobs() {
                        job.wrap = TextWrapping::wrap_at_width(max_width);

                        job.round_output_to_gui = round_output_to_gui;

                        let galley_wrapped =
                            layout(&mut fonts, pixels_per_point, job.clone().into());

                        job.wrap = TextWrapping::no_max_width();

                        let text = job.text.clone();
                        let galley_unwrapped = layout(&mut fonts, pixels_per_point, job.into());

                        let intrinsic_size = galley_wrapped.intrinsic_size();
                        let unwrapped_size = galley_unwrapped.size();

                        let difference = (intrinsic_size - unwrapped_size).length().abs();
                        similar_asserts::assert_eq!(
                            format!("{intrinsic_size:.4?}"),
                            format!("{unwrapped_size:.4?}"),
                            "Wrapped intrinsic size should almost match unwrapped size. Intrinsic: {intrinsic_size:.8?} vs unwrapped: {unwrapped_size:.8?}
                                Difference: {difference:.8?}
                                wrapped rows: {}, unwrapped rows: {}
                                pixels_per_point: {pixels_per_point}, text: {text:?}, max_width: {max_width}, round_output_to_gui: {round_output_to_gui}",
                            galley_wrapped.rows.len(),
                            galley_unwrapped.rows.len()
                            );
                        similar_asserts::assert_eq!(
                            format!("{intrinsic_size:.4?}"),
                            format!("{unwrapped_size:.4?}"),
                            "Unwrapped galley intrinsic size should exactly match its size. \
                                {:.8?} vs {:8?}",
                            galley_unwrapped.intrinsic_size(),
                            galley_unwrapped.size(),
                        );
                    }
                }
            }
        }
    }

    /// MEMBRANE: more jobs for the tests of the shape cache, in addition to [`jobs`].
    fn shape_cache_jobs() -> Vec<LayoutJob> {
        let font = FontId::new(14.0, FontFamily::Proportional);
        let mut jobs = jobs();
        jobs.push(LayoutJob::simple(
            "One line of text".to_owned(),
            font.clone(),
            Color32::WHITE,
            f32::INFINITY,
        ));
        jobs.push(LayoutJob::simple(
            "A text with many words that wraps onto more than one row at a small width".to_owned(),
            font.clone(),
            Color32::WHITE,
            f32::INFINITY,
        ));
        jobs.push(LayoutJob::simple(
            "First paragraph with words\nSecond paragraph\n\nFourth paragraph, the last one\n"
                .to_owned(),
            font.clone(),
            Color32::WHITE,
            f32::INFINITY,
        ));
        jobs.push({
            let mut job = LayoutJob::default();
            job.append(
                "A first section with a leading space and a wrap indent, ",
                12.0,
                TextFormat {
                    font_id: font.clone(),
                    line_height: Some(22.0),
                    ..Default::default()
                },
            );
            job.sections[0].wrap_indent = 8.0;
            job.append(
                "a second section with letter spacing, ",
                0.0,
                TextFormat {
                    font_id: FontId::new(11.0, FontFamily::Monospace),
                    extra_letter_spacing: 1.5,
                    background: Color32::BLUE,
                    ..Default::default()
                },
            );
            job.append(
                "and a third section.",
                0.0,
                TextFormat {
                    font_id: FontId::new(18.0, FontFamily::Proportional),
                    valign: Align::Center,
                    ..Default::default()
                },
            );
            job.first_row_min_height = 30.0;
            job
        });
        jobs
    }

    /// MEMBRANE: the variants of the wrap settings and the alignment for each job.
    fn job_variants(base_job: &LayoutJob) -> Vec<LayoutJob> {
        let max_widths = [f32::INFINITY, 200.0, 133.3, 80.0, 40.5, 13.0, 1.0, 0.0];
        let mut variants = Vec::new();
        for max_width in max_widths {
            for (max_rows, break_anywhere) in [(usize::MAX, false), (2, false), (1, true)] {
                for (halign, justify) in [
                    (Align::Min, false),
                    (Align::Center, false),
                    (Align::Max, false),
                    (Align::Min, true),
                ] {
                    let mut job = base_job.clone();
                    job.wrap.max_width = max_width;
                    job.wrap.max_rows = max_rows;
                    job.wrap.break_anywhere = break_anywhere;
                    job.halign = halign;
                    job.justify = justify;
                    variants.push(job);
                }
            }
        }
        variants
    }

    /// MEMBRANE: the parts of a galley that do not depend on the mesh are equal.
    fn assert_equal_without_mesh(measured: &Galley, painted: &Galley, job: &LayoutJob) {
        let context = format!(
            "text: {:?}, max_width: {}, max_rows: {}, halign: {:?}, justify: {}",
            job.text, job.wrap.max_width, job.wrap.max_rows, job.halign, job.justify
        );
        assert_eq!(measured.rect, painted.rect, "{context}");
        assert_eq!(measured.size(), painted.size(), "{context}");
        assert_eq!(measured.intrinsic_size, painted.intrinsic_size, "{context}");
        assert_eq!(measured.elided, painted.elided, "{context}");
        assert_eq!(measured.rows.len(), painted.rows.len(), "{context}");
        for (measured_row, painted_row) in measured.rows.iter().zip(&painted.rows) {
            assert_eq!(measured_row.pos, painted_row.pos, "{context}");
            assert_eq!(
                measured_row.ends_with_newline, painted_row.ends_with_newline,
                "{context}"
            );
            assert_eq!(measured_row.row.size, painted_row.row.size, "{context}");
            // The tessellation sets `first_vertex`, so a measured glyph has 0.
            let without_mesh = |glyphs: &[crate::text::Glyph]| {
                glyphs
                    .iter()
                    .map(|glyph| crate::text::Glyph {
                        first_vertex: 0,
                        ..*glyph
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                without_mesh(&measured_row.row.glyphs),
                without_mesh(&painted_row.row.glyphs),
                "{context}"
            );
            assert_eq!(
                measured_row.row.section_index_at_start, painted_row.row.section_index_at_start,
                "{context}"
            );
        }
    }

    /// MEMBRANE: a measurement gives the same rect and rows as the paint of the same job. A paint
    /// that uses the shape of a measurement gives the same galley as a paint without a cache.
    #[test]
    fn measure_and_paint_give_equal_galleys() {
        for pixels_per_point in [1.0, 1.5, 2.0] {
            let mut fonts = FontsImpl::new(TextOptions::default(), FontDefinitions::default());
            let mut cache = GalleyCache::default();

            for base_job in shape_cache_jobs() {
                for job in job_variants(&base_job) {
                    let measured = cache.layout(
                        &mut fonts,
                        pixels_per_point,
                        job.clone(),
                        true,
                        LayoutPurpose::Measure,
                    );
                    let painted = cache.layout(
                        &mut fonts,
                        pixels_per_point,
                        job.clone(),
                        true,
                        LayoutPurpose::Paint,
                    );
                    let uncached = GalleyCache::default().layout(
                        &mut fonts,
                        pixels_per_point,
                        job.clone(),
                        true,
                        LayoutPurpose::Paint,
                    );

                    assert_equal_without_mesh(&measured, &painted, &job);
                    assert!(
                        *painted == *uncached,
                        "text: {:?}, max_width: {}, pixels_per_point: {pixels_per_point}",
                        job.text,
                        job.wrap.max_width,
                    );
                    // A measurement after the paint gets the painted galley from the cache.
                    let measured_again = cache.layout(
                        &mut fonts,
                        pixels_per_point,
                        job.clone(),
                        true,
                        LayoutPurpose::Measure,
                    );
                    assert!(Arc::ptr_eq(&measured_again, &painted));
                }
                cache.flush_cache();
            }
        }
    }

    /// MEMBRANE: a paint adds no shape to the cache. A measurement adds the shape one time, for
    /// all the wrap widths.
    #[test]
    fn only_a_measurement_adds_a_shape() {
        let pixels_per_point = 1.5;
        let mut fonts = FontsImpl::new(TextOptions::default(), FontDefinitions::default());

        let mut cache = GalleyCache::default();
        for base_job in shape_cache_jobs() {
            for job in job_variants(&base_job) {
                cache.layout(
                    &mut fonts,
                    pixels_per_point,
                    job,
                    true,
                    LayoutPurpose::Paint,
                );
            }
        }
        assert_eq!(cache.shapes.len(), 0);

        for base_job in shape_cache_jobs() {
            let mut cache = GalleyCache::default();
            let mut num_shapes = None;
            for max_width in [f32::INFINITY, 200.0, 80.0, 13.0] {
                let mut job = base_job.clone();
                job.wrap.max_width = max_width;
                cache.layout(
                    &mut fonts,
                    pixels_per_point,
                    job,
                    true,
                    LayoutPurpose::Measure,
                );
                let num_shapes = *num_shapes.get_or_insert(cache.shapes.len());
                assert_eq!(cache.shapes.len(), num_shapes, "text: {:?}", base_job.text);
            }
        }
    }

    /// MEMBRANE: a shape that no layout used in a frame leaves the cache at the end of the frame.
    #[test]
    fn an_unused_shape_leaves_the_cache() {
        let mut fonts = FontsImpl::new(TextOptions::default(), FontDefinitions::default());
        let mut cache = GalleyCache::default();
        let job = LayoutJob::simple(
            "Some text".to_owned(),
            FontId::default(),
            Color32::WHITE,
            100.0,
        );

        cache.layout(&mut fonts, 1.0, job.clone(), true, LayoutPurpose::Measure);
        assert_eq!(cache.shapes.len(), 1);
        cache.flush_cache();
        assert_eq!(
            cache.shapes.len(),
            1,
            "The shape was used in the last frame"
        );

        let mut job_at_new_width = job;
        job_at_new_width.wrap.max_width = 50.0;
        cache.layout(
            &mut fonts,
            1.0,
            job_at_new_width,
            true,
            LayoutPurpose::Paint,
        );
        cache.flush_cache();
        assert_eq!(
            cache.shapes.len(),
            1,
            "The paint used the shape in the last frame"
        );

        cache.flush_cache();
        assert_eq!(cache.shapes.len(), 0);
    }
}
