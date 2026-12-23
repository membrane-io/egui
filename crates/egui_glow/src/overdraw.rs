//! Overdraw measurement for a debug build.
//!
//! The painter counts the fragments of each pixel in the stencil buffer. Each draw of a frame
//! increments the stencil value of each pixel that it shades. At the end of the frame, the painter
//! can paint the counts as a heatmap over the frame, and it can read the counts back to the CPU.
//!
//! The default framebuffer must have a stencil buffer. The integration must ask for one only in a
//! build that enables the `overdraw` feature.
//!
//! A draw into a render target that has no stencil attachment does not increment the count.
//! The painter counts only the composite of that render target into the frame.

use glow::HasContext as _;

use super::Painter;
use crate::check_for_gl_error;
use crate::misc_util::{compile_shader, link_program};
use crate::vao;

/// What the painter does with the fragment counts of the next frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OverdrawRequest {
    /// Paint the fragment count of each pixel as a color over the frame.
    pub heatmap: bool,

    /// Read the fragment counts back to the CPU. The read stops the CPU until the GPU completes
    /// the frame, so request it for one frame at a time.
    pub measure: bool,
}

impl OverdrawRequest {
    fn is_off(self) -> bool {
        !self.heatmap && !self.measure
    }
}

/// The fragment counts of one frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OverdrawStats {
    /// The number of pixels in the frame.
    pub screen_px: u64,

    /// The number of pixels that one draw or more shaded.
    pub covered_px: u64,

    /// The sum of the fragment counts of all pixels.
    pub shaded_px: u64,

    /// The largest fragment count of a pixel. The stencil stops the count at 255.
    pub max: u8,

    /// `histogram[n]` is the number of pixels with the fragment count `n`. The last entry also
    /// counts each pixel with a larger count.
    pub histogram: [u64; Self::HISTOGRAM_LEN],
}

impl OverdrawStats {
    pub const HISTOGRAM_LEN: usize = 9;

    /// The mean fragment count over all the pixels of the frame.
    pub fn mean_per_screen_px(&self) -> f32 {
        self.shaded_px as f32 / self.screen_px.max(1) as f32
    }

    /// The mean fragment count over the pixels that one draw or more shaded.
    pub fn mean_per_covered_px(&self) -> f32 {
        self.shaded_px as f32 / self.covered_px.max(1) as f32
    }
}

/// The color of the heatmap for each fragment count from 2 up. The colors use premultiplied alpha.
/// The heatmap does not paint a pixel with one fragment. The last color is for 8 fragments or more.
pub const HEATMAP_COLORS: [[f32; 4]; 7] = [
    [0.0, 0.15, 0.5, 0.5],   // 2: blue
    [0.0, 0.4, 0.4, 0.5],    // 3: cyan
    [0.0, 0.45, 0.0, 0.5],   // 4: green
    [0.45, 0.45, 0.0, 0.5],  // 5: yellow
    [0.5, 0.25, 0.0, 0.5],   // 6: orange
    [0.5, 0.0, 0.0, 0.5],    // 7: red
    [0.5, 0.0, 0.5, 0.5],    // 8 or more: magenta
];

/// The GL objects of the overdraw passes.
pub(super) struct OverdrawGl {
    program: glow::Program,
    u_color: glow::UniformLocation,
    u_mode: glow::UniformLocation,
    u_texture: glow::UniformLocation,
    vbo: glow::Buffer,
    vao: vao::VertexArrayObject,

    /// A copy of the color buffer. The measure overwrites the color buffer with the counts, and
    /// then the painter puts this copy back.
    color_copy: glow::Texture,
}

const VERT_SRC: &str = r"
#if NEW_SHADER_INTERFACE
    #define I in
    #define O out
#else
    #define I attribute
    #define O varying
#endif
I vec2 a_pos;
O vec2 v_uv;
void main() {
    v_uv = a_pos * 0.5 + 0.5;
    gl_Position = vec4(a_pos, 0.0, 1.0);
}
";

const FRAG_SRC: &str = r"
#ifdef GL_ES
    precision mediump float;
#endif
uniform vec4 u_color;
uniform float u_mode; // 0: paint u_color. 1: paint u_texture.
uniform sampler2D u_texture;
#if NEW_SHADER_INTERFACE
    in vec2 v_uv;
    out vec4 f_color;
    #define F f_color
    #define TEX texture
#else
    varying vec2 v_uv;
    #define F gl_FragColor
    #define TEX texture2D
#endif
void main() {
    F = u_mode > 0.5 ? TEX(u_texture, v_uv) : u_color;
}
";

impl OverdrawGl {
    unsafe fn new(painter: &Painter) -> Result<Self, String> {
        let gl = &painter.gl;
        let header = format!(
            "{}\n#define NEW_SHADER_INTERFACE {}\n",
            painter.shader_version.version_declaration(),
            painter.shader_version.is_new_shader_interface() as i32,
        );
        unsafe {
            let vert = compile_shader(gl, glow::VERTEX_SHADER, &format!("{header}{VERT_SRC}"))?;
            let frag = compile_shader(gl, glow::FRAGMENT_SHADER, &format!("{header}{FRAG_SRC}"))?;
            let program = link_program(gl, [vert, frag].iter())?;
            gl.detach_shader(program, vert);
            gl.detach_shader(program, frag);
            gl.delete_shader(vert);
            gl.delete_shader(frag);

            let uniform = |name: &str| {
                gl.get_uniform_location(program, name)
                    .ok_or_else(|| format!("The overdraw shader has no uniform {name}"))
            };
            let u_color = uniform("u_color")?;
            let u_mode = uniform("u_mode")?;
            let u_texture = uniform("u_texture")?;
            let a_pos = gl
                .get_attrib_location(program, "a_pos")
                .ok_or("The overdraw shader has no attribute a_pos")?;

            // One triangle that covers the whole viewport.
            let triangle: [f32; 6] = [-1.0, -1.0, 3.0, -1.0, -1.0, 3.0];
            let vbo = gl.create_buffer()?;
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
            gl.buffer_data_u8_slice(
                glow::ARRAY_BUFFER,
                bytemuck::cast_slice(&triangle),
                glow::STATIC_DRAW,
            );
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
            let vao = vao::VertexArrayObject::new(
                gl,
                vbo,
                vec![vao::BufferInfo {
                    location: a_pos,
                    vector_size: 2,
                    data_type: glow::FLOAT,
                    normalized: false,
                    stride: 8,
                    offset: 0,
                }],
            );

            let color_copy = gl.create_texture()?;
            gl.bind_texture(glow::TEXTURE_2D, Some(color_copy));
            for (param, value) in [
                (glow::TEXTURE_MIN_FILTER, glow::NEAREST),
                (glow::TEXTURE_MAG_FILTER, glow::NEAREST),
                (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
            ] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, param, value as i32);
            }
            gl.bind_texture(glow::TEXTURE_2D, None);

            check_for_gl_error!(gl, "OverdrawGl::new");
            Ok(Self {
                program,
                u_color,
                u_mode,
                u_texture,
                vbo,
                vao,
                color_copy,
            })
        }
    }

    pub(super) unsafe fn destroy(&self, gl: &glow::Context) {
        unsafe {
            gl.delete_program(self.program);
            gl.delete_buffer(self.vbo);
            gl.delete_texture(self.color_copy);
        }
    }

    unsafe fn fill(&self, gl: &glow::Context, color: [f32; 4]) {
        unsafe {
            gl.uniform_1_f32(Some(&self.u_mode), 0.0);
            gl.uniform_4_f32(Some(&self.u_color), color[0], color[1], color[2], color[3]);
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
        }
    }
}

/// Reads the number of stencil bits of the framebuffer that is bound.
pub(super) unsafe fn stencil_bits(gl: &glow::Context) -> i32 {
    unsafe {
        if cfg!(target_arch = "wasm32") {
            gl.get_parameter_i32(glow::STENCIL_BITS)
        } else {
            // A core profile does not have `STENCIL_BITS`.
            gl.get_framebuffer_attachment_parameter_i32(
                glow::FRAMEBUFFER,
                glow::STENCIL,
                glow::FRAMEBUFFER_ATTACHMENT_STENCIL_SIZE,
            )
        }
    }
}

impl Painter {
    /// Sets what the painter does with the fragment counts of the next frame.
    ///
    /// The painter forgets the request after that frame, so ask again in each frame. A paint
    /// callback ([`crate::CallbackFn`]) can call this, because it receives the painter.
    /// The painter ignores the request when the framebuffer has no stencil buffer.
    pub fn request_overdraw(&self, request: OverdrawRequest) {
        if let Ok(mut next) = self.overdraw.request.lock() {
            *next = request;
        }
    }

    /// The fragment counts of the last frame that had a measure request.
    pub fn overdraw_stats(&self) -> Option<OverdrawStats> {
        self.overdraw.stats.lock().ok().and_then(|stats| *stats)
    }

    /// True if the default framebuffer has a stencil buffer, so that the painter can count
    /// the fragments.
    pub fn overdraw_supported(&self) -> bool {
        self.overdraw.stencil_bits >= 8
    }

    /// Starts the fragment count, if the last request asks for it. Call this before the first
    /// draw of the frame, with the root framebuffer bound.
    pub(super) unsafe fn begin_overdraw(&mut self) -> OverdrawRequest {
        let request = self
            .overdraw
            .request
            .lock()
            .map(|mut next| core::mem::take(&mut *next))
            .unwrap_or_default();
        if request.is_off() || !self.overdraw_supported() {
            return OverdrawRequest::default();
        }
        if self.overdraw.gl.is_none() {
            match unsafe { OverdrawGl::new(self) } {
                Ok(gl) => self.overdraw.gl = Some(gl),
                Err(err) => {
                    log::warn!("The overdraw shader failed: {err}");
                    // Do not try again in each frame.
                    self.overdraw.stencil_bits = 0;
                    return OverdrawRequest::default();
                }
            }
        }
        let gl = &self.gl;
        unsafe {
            gl.disable(glow::SCISSOR_TEST);
            gl.stencil_mask(0xff);
            gl.clear_stencil(0);
            gl.clear(glow::STENCIL_BUFFER_BIT);
            gl.enable(glow::STENCIL_TEST);
            gl.stencil_func(glow::ALWAYS, 0, 0xff);
            // INCR stops at 255.
            gl.stencil_op(glow::KEEP, glow::KEEP, glow::INCR);
        }
        request
    }

    /// Paints the heatmap and measures the counts. Call this after the last draw of the frame,
    /// after the painter closes each render target.
    pub(super) unsafe fn end_overdraw(&self, screen_size_px: [u32; 2], request: OverdrawRequest) {
        let Some(od) = &self.overdraw.gl else {
            return;
        };
        if request.is_off() {
            return;
        }
        let gl = &self.gl;
        let [w, h] = screen_size_px.map(|v| v as i32);
        unsafe {
            self.bind_intermediate_fbo();
            gl.disable(glow::SCISSOR_TEST);
            gl.viewport(0, 0, w, h);
            gl.color_mask(true, true, true, true);
            gl.stencil_op(glow::KEEP, glow::KEEP, glow::KEEP);
            gl.use_program(Some(od.program));
            gl.uniform_1_i32(Some(&od.u_texture), 0);
            gl.active_texture(glow::TEXTURE0);
            od.vao.bind(gl);

            if request.measure {
                let stats = self.measure_overdraw(od, w, h);
                if let Ok(mut last) = self.overdraw.stats.lock() {
                    *last = stats;
                }
            }

            if request.heatmap {
                gl.enable(glow::STENCIL_TEST);
                gl.enable(glow::BLEND);
                gl.blend_equation(glow::FUNC_ADD);
                gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
                for (i, color) in HEATMAP_COLORS.iter().enumerate() {
                    let count = i as i32 + 2;
                    let last = i + 1 == HEATMAP_COLORS.len();
                    // LEQUAL passes when `count <= stencil`.
                    let func = if last { glow::LEQUAL } else { glow::EQUAL };
                    gl.stencil_func(func, count, 0xff);
                    od.fill(gl, *color);
                }
            }

            gl.disable(glow::STENCIL_TEST);
            gl.stencil_func(glow::ALWAYS, 0, 0xff);
            od.vao.unbind(gl);
            gl.bind_texture(glow::TEXTURE_2D, None);
            check_for_gl_error!(gl, "end_overdraw");
        }
    }

    /// Writes the count of each pixel into the red channel, reads it, and puts the color buffer
    /// back.
    unsafe fn measure_overdraw(&self, od: &OverdrawGl, w: i32, h: i32) -> Option<OverdrawStats> {
        let gl = &self.gl;
        let mut pixels = vec![0_u8; (w.max(0) as usize) * (h.max(0) as usize) * 4];
        unsafe {
            gl.bind_texture(glow::TEXTURE_2D, Some(od.color_copy));
            gl.copy_tex_image_2d(glow::TEXTURE_2D, 0, glow::RGBA, 0, 0, w, h, 0);

            gl.disable(glow::STENCIL_TEST);
            gl.clear_color(0.0, 0.0, 0.0, 0.0);
            gl.clear(glow::COLOR_BUFFER_BIT);

            // Each pass adds one bit of the count. The sum of the passes is the count.
            gl.enable(glow::STENCIL_TEST);
            gl.enable(glow::BLEND);
            gl.blend_equation(glow::FUNC_ADD);
            gl.blend_func(glow::ONE, glow::ONE);
            for bit in 0..8 {
                let mask = 1_u32 << bit;
                gl.stencil_func(glow::EQUAL, mask as i32, mask);
                od.fill(gl, [mask as f32 / 255.0, 0.0, 0.0, 0.0]);
            }
            gl.disable(glow::STENCIL_TEST);

            gl.read_pixels(
                0,
                0,
                w,
                h,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(&mut pixels)),
            );

            gl.disable(glow::BLEND);
            gl.uniform_1_f32(Some(&od.u_mode), 1.0);
            gl.draw_arrays(glow::TRIANGLES, 0, 3);

            if check_gl_error(gl) {
                return None;
            }
        }

        let mut stats = OverdrawStats {
            screen_px: (w.max(0) as u64) * (h.max(0) as u64),
            ..Default::default()
        };
        for count in pixels.chunks_exact(4).map(|px| px[0]) {
            if count > 0 {
                stats.covered_px += 1;
            }
            stats.shaded_px += count as u64;
            stats.max = stats.max.max(count);
            stats.histogram[(count as usize).min(OverdrawStats::HISTOGRAM_LEN - 1)] += 1;
        }
        Some(stats)
    }
}

unsafe fn check_gl_error(gl: &glow::Context) -> bool {
    let error = unsafe { gl.get_error() };
    if error != glow::NO_ERROR {
        log::warn!("The overdraw measure failed with GL error 0x{error:x}");
    }
    error != glow::NO_ERROR
}

/// The overdraw state of the painter.
#[derive(Default)]
pub(super) struct OverdrawState {
    request: std::sync::Mutex<OverdrawRequest>,
    stats: std::sync::Mutex<Option<OverdrawStats>>,
    stencil_bits: i32,
    gl: Option<OverdrawGl>,
}

impl OverdrawState {
    pub(super) fn new(stencil_bits: i32) -> Self {
        Self {
            stencil_bits,
            ..Default::default()
        }
    }

    pub(super) unsafe fn destroy(&self, gl: &glow::Context) {
        if let Some(od) = &self.gl {
            unsafe { od.destroy(gl) };
        }
    }
}
