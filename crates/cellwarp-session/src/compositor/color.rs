//! `wp_color_management_v1` (version 1) plus the colour pipeline of the
//! headless compositor.
//!
//! * Clients (Mesa's Vulkan WSI under Wine's Wayland driver, gamescope, mpv,
//!   …) learn which transfer functions / primaries the compositor accepts,
//!   tag their surfaces with an image description, and read the output's
//!   preferred description (HDR10 when the stream is HDR).
//! * At render time every surface is converted from its own description to
//!   the output's with one texture shader: sRGB / gamma 2.2 / BT.1886 /
//!   extended-linear (scRGB) / PQ input, any primaries (3x3 matrix computed on
//!   the CPU), to either BT.2100 PQ (HDR output, BT.2020 primaries) or sRGB
//!   (SDR output, BT.709 primaries, with an extended-Reinhard roll-off for
//!   HDR content). Surfaces that already match the output skip the shader.
//!
//! Untagged surfaces (all X11/Xwayland windows, plain Wayland apps) are sRGB:
//! in HDR mode they are placed at the SDR reference white (203 cd/m² by
//! default, BT.2408), so SDR games look the same in an HDR stream.

use std::collections::HashMap;
use std::sync::Mutex;

use smithay::backend::renderer::element::Id;
use smithay::backend::renderer::gles::{
    GlesRenderer, GlesTexProgram, Uniform, UniformName, UniformType, UniformValue,
};
use smithay::reexports::wayland_protocols::wp::color_management::v1::server::{
    wp_color_management_output_v1::{self, WpColorManagementOutputV1},
    wp_color_management_surface_feedback_v1::{self, WpColorManagementSurfaceFeedbackV1},
    wp_color_management_surface_v1::{self, WpColorManagementSurfaceV1},
    wp_color_manager_v1::{self, Feature, Primaries, RenderIntent, TransferFunction, WpColorManagerV1},
    wp_image_description_creator_icc_v1::WpImageDescriptionCreatorIccV1,
    wp_image_description_creator_params_v1::{self, WpImageDescriptionCreatorParamsV1},
    wp_image_description_info_v1::WpImageDescriptionInfoV1,
    wp_image_description_v1::{self, WpImageDescriptionV1},
};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum, Weak,
};
use smithay::wayland::compositor::{with_states, with_surface_tree_downward, TraversalAction};

use super::state::HeadlessState;

/// Protocol version served. v1 is what Mesa's WSI, gamescope and mpv need;
/// v2's `ready2`/`get_image_description` are not required by any of them.
const MANAGER_VERSION: u32 = 1;

/// Default SDR reference white inside an HDR stream (ITU-R BT.2408).
pub const DEFAULT_SDR_WHITE_NITS: f32 = 203.0;
/// Default peak luminance advertised for the HDR output (phone OLEDs reach it).
pub const DEFAULT_HDR_PEAK_NITS: f32 = 1000.0;

/// CIE 1931 xy chromaticities: red, green, blue, white.
pub type Chromaticities = [f64; 8];

pub const BT709: Chromaticities = [0.640, 0.330, 0.300, 0.600, 0.150, 0.060, 0.3127, 0.3290];
pub const BT2020: Chromaticities = [0.708, 0.292, 0.170, 0.797, 0.131, 0.046, 0.3127, 0.3290];
pub const DISPLAY_P3: Chromaticities = [0.680, 0.320, 0.265, 0.690, 0.150, 0.060, 0.3127, 0.3290];
pub const DCI_P3: Chromaticities = [0.680, 0.320, 0.265, 0.690, 0.150, 0.060, 0.314, 0.351];

/// Transfer functions this compositor decodes.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum Tf {
    Srgb,
    Gamma22,
    Bt1886,
    ExtLinear,
    Pq,
}

impl Tf {
    fn shader_id(self) -> f32 {
        match self {
            Tf::Srgb => 0.0,
            Tf::Gamma22 => 1.0,
            Tf::ExtLinear => 2.0,
            Tf::Pq => 3.0,
            Tf::Bt1886 => 4.0,
        }
    }

    fn from_named(tf: TransferFunction) -> Option<Self> {
        Some(match tf {
            TransferFunction::Srgb | TransferFunction::ExtSrgb => Tf::Srgb,
            TransferFunction::Gamma22 => Tf::Gamma22,
            TransferFunction::Bt1886 => Tf::Bt1886,
            TransferFunction::ExtLinear => Tf::ExtLinear,
            TransferFunction::St2084Pq => Tf::Pq,
            _ => return None,
        })
    }

    fn named(self) -> TransferFunction {
        match self {
            Tf::Srgb => TransferFunction::Srgb,
            Tf::Gamma22 => TransferFunction::Gamma22,
            Tf::Bt1886 => TransferFunction::Bt1886,
            Tf::ExtLinear => TransferFunction::ExtLinear,
            Tf::Pq => TransferFunction::St2084Pq,
        }
    }
}

const SUPPORTED_TFS: [TransferFunction; 5] = [
    TransferFunction::Srgb,
    TransferFunction::Gamma22,
    TransferFunction::Bt1886,
    TransferFunction::ExtLinear,
    TransferFunction::St2084Pq,
];

const SUPPORTED_PRIMARIES: [Primaries; 4] =
    [Primaries::Srgb, Primaries::Bt2020, Primaries::DisplayP3, Primaries::DciP3];

fn named_primaries(p: Primaries) -> Option<Chromaticities> {
    Some(match p {
        Primaries::Srgb => BT709,
        Primaries::Bt2020 => BT2020,
        Primaries::DisplayP3 => DISPLAY_P3,
        Primaries::DciP3 => DCI_P3,
        _ => return None,
    })
}

/// A complete, immutable image description.
#[derive(Clone, Debug, PartialEq)]
pub struct ImageDesc {
    pub tf: Tf,
    pub primaries: Chromaticities,
    pub primaries_named: Option<Primaries>,
    /// (min ×10⁻⁴ cd/m², max cd/m², reference white cd/m²).
    pub luminances: Option<(u32, u32, u32)>,
    pub mastering_primaries: Option<Chromaticities>,
    /// (min ×10⁻⁴ cd/m², max cd/m²).
    pub mastering_luminance: Option<(u32, u32)>,
    pub max_cll: Option<u32>,
    pub max_fall: Option<u32>,
}

impl ImageDesc {
    /// Plain sRGB, the description of every untagged surface.
    pub fn srgb() -> Self {
        Self {
            tf: Tf::Srgb,
            primaries: BT709,
            primaries_named: Some(Primaries::Srgb),
            luminances: None,
            mastering_primaries: None,
            mastering_luminance: None,
            max_cll: None,
            max_fall: None,
        }
    }

    /// Windows-scRGB (`create_windows_scrgb`): BT.709, extended linear, 1.0 = 80 cd/m².
    pub fn windows_scrgb() -> Self {
        Self {
            tf: Tf::ExtLinear,
            luminances: Some((0, 10_000, 203)),
            ..Self::srgb()
        }
    }

    /// The HDR10 output: BT.2020 + PQ, `peak` cd/m² target, `sdr_white` reference.
    pub fn hdr10_output(sdr_white: f32, peak: f32) -> Self {
        let peak = peak.round() as u32;
        Self {
            tf: Tf::Pq,
            primaries: BT2020,
            primaries_named: Some(Primaries::Bt2020),
            luminances: Some((50, 10_000, sdr_white.round() as u32)),
            mastering_primaries: Some(DISPLAY_P3),
            mastering_luminance: Some((50, peak)),
            max_cll: Some(peak),
            max_fall: Some((peak / 2).max(1)),
        }
    }

    /// cd/m² represented by 1.0 for relative (non-PQ) encodings.
    fn relative_scale(&self, sdr_white: f32) -> f32 {
        match self.tf {
            Tf::ExtLinear => 80.0,
            _ => self.luminances.map(|(_, _, r)| r as f32).unwrap_or(sdr_white),
        }
    }
}

/// Per-surface colour state (stored in the surface's data map).
#[derive(Default)]
struct SurfaceColor {
    /// A `wp_color_management_surface_v1` exists for this surface.
    has_object: bool,
    /// `Some(desc)` set / `Some(None)` unset, waiting for the next commit.
    pending: Option<Option<ImageDesc>>,
    current: Option<ImageDesc>,
}

type SurfaceColorCell = Mutex<SurfaceColor>;

fn with_surface_color<T>(surface: &WlSurface, f: impl FnOnce(&mut SurfaceColor) -> T) -> T {
    with_states(surface, |states| {
        states.data_map.insert_if_missing_threadsafe(SurfaceColorCell::default);
        let cell = states.data_map.get::<SurfaceColorCell>().expect("just inserted");
        let mut guard = cell.lock().unwrap_or_else(|p| p.into_inner());
        f(&mut guard)
    })
}

/// Apply a pending image description on `wl_surface.commit`.
pub fn on_commit(surface: &WlSurface) {
    with_surface_color(surface, |c| {
        if let Some(next) = c.pending.take() {
            c.current = next;
        }
    });
}

/// User data of a `wp_image_description_v1`.
pub struct DescData {
    /// `None` = failed (never usable for `set_image_description`).
    desc: Option<ImageDesc>,
}

/// User data of a `wp_image_description_creator_params_v1`.
#[derive(Default)]
pub struct ParamsData(Mutex<ParamsBuilder>);

#[derive(Default)]
struct ParamsBuilder {
    tf: Option<Tf>,
    primaries: Option<(Chromaticities, Option<Primaries>)>,
    luminances: Option<(u32, u32, u32)>,
    mastering_primaries: Option<Chromaticities>,
    mastering_luminance: Option<(u32, u32)>,
    max_cll: Option<u32>,
    max_fall: Option<u32>,
}

/// User data of a `wp_color_management_surface_v1` / feedback object.
pub struct SurfaceRef(Weak<WlSurface>);

/// Compositor-wide colour state.
pub struct ColorState {
    hdr: bool,
    sdr_white_nits: f32,
    peak_nits: f32,
    /// Bumped whenever the output description changes.
    output_identity: u32,
    outputs: Vec<WpColorManagementOutputV1>,
    feedbacks: Vec<WpColorManagementSurfaceFeedbackV1>,
    next_identity: u32,
    program: Option<GlesTexProgram>,
    /// `wp_image_description_info_v1` events to send after dispatch: `done`
    /// is a destructor, and destroying the object inside the request that
    /// created it panics wayland-backend.
    deferred_info: Vec<(WpImageDescriptionInfoV1, ImageDesc)>,
}

impl ColorState {
    /// Send queued image-description information (call after dispatching clients).
    pub fn flush_deferred(&mut self) {
        for (info, desc) in self.deferred_info.drain(..) {
            if info.is_alive() {
                send_information(&info, &desc);
            }
        }
    }

    /// Register the global and compile the conversion shader.
    pub fn new(dh: &DisplayHandle, renderer: &mut GlesRenderer) -> Self {
        dh.create_global::<HeadlessState, WpColorManagerV1, ()>(MANAGER_VERSION, ());
        let program = match renderer.compile_custom_texture_shader(CONVERT_SHADER, &uniform_names()) {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::warn!("colour conversion shader failed to compile; HDR disabled: {e}");
                None
            }
        };
        Self {
            hdr: false,
            sdr_white_nits: DEFAULT_SDR_WHITE_NITS,
            peak_nits: DEFAULT_HDR_PEAK_NITS,
            output_identity: 1,
            outputs: Vec::new(),
            feedbacks: Vec::new(),
            next_identity: 2,
            program,
            deferred_info: Vec::new(),
        }
    }

    /// Whether HDR output can be produced (the shader compiled).
    pub fn hdr_capable(&self) -> bool {
        self.program.is_some()
    }

    pub fn is_hdr(&self) -> bool {
        self.hdr
    }

    /// Switch the output between SDR and HDR10. Returns `true` if anything changed.
    pub fn set_output(&mut self, hdr: bool, sdr_white_nits: f32, peak_nits: f32) -> bool {
        let hdr = hdr && self.hdr_capable();
        let sdr_white_nits = sdr_white_nits.clamp(80.0, 1000.0);
        let peak_nits = peak_nits.clamp(sdr_white_nits, 10_000.0);
        if hdr == self.hdr && sdr_white_nits == self.sdr_white_nits && peak_nits == self.peak_nits {
            return false;
        }
        self.hdr = hdr;
        self.sdr_white_nits = sdr_white_nits;
        self.peak_nits = peak_nits;
        self.output_identity = self.alloc_identity();
        self.outputs.retain(|o| o.is_alive());
        for o in &self.outputs {
            o.image_description_changed();
        }
        self.feedbacks.retain(|f| f.is_alive());
        for f in &self.feedbacks {
            f.preferred_changed(self.output_identity);
        }
        true
    }

    pub fn output_desc(&self) -> ImageDesc {
        if self.hdr {
            ImageDesc::hdr10_output(self.sdr_white_nits, self.peak_nits)
        } else {
            ImageDesc::srgb()
        }
    }

    fn alloc_identity(&mut self) -> u32 {
        let id = self.next_identity;
        self.next_identity = self.next_identity.wrapping_add(1).max(2);
        id
    }

    /// Map every surface in the given trees to its shader selection, keyed by
    /// the render-element id smithay derives from the `wl_surface`.
    pub fn selections_for(&self, roots: &[WlSurface]) -> HashMap<Id, Option<ShaderSel>> {
        let mut out = HashMap::new();
        for root in roots {
            with_surface_tree_downward(
                root,
                (),
                |_, _, _| TraversalAction::DoChildren(()),
                |surface, states, _| {
                    // Use the already-locked `states`: `with_states` here would
                    // re-lock the surface and deadlock the compositor.
                    let desc = states
                        .data_map
                        .get::<SurfaceColorCell>()
                        .and_then(|cell| cell.lock().ok().and_then(|c| c.current.clone()))
                        .unwrap_or_else(ImageDesc::srgb);
                    out.insert(Id::from_wayland_resource(surface), self.selection(&desc));
                },
                |_, _, _| true,
            );
        }
        out
    }

    /// `None` = the default (identity) shader is exact for this surface.
    pub fn selection(&self, desc: &ImageDesc) -> Option<ShaderSel> {
        self.program.as_ref()?;
        let (out_primaries, out_hdr) = if self.hdr { (BT2020, true) } else { (BT709, false) };
        let mat = primaries_conversion(&desc.primaries, &out_primaries);
        let identity_mat = is_identity(&mat);
        let passthrough = if out_hdr {
            desc.tf == Tf::Pq && identity_mat
        } else {
            matches!(desc.tf, Tf::Srgb | Tf::Gamma22 | Tf::Bt1886) && identity_mat
        };
        if passthrough {
            return None;
        }
        let content_peak = desc
            .max_cll
            .or(desc.mastering_luminance.map(|(_, max)| max))
            .map(|v| v as f32)
            .unwrap_or(self.peak_nits);
        Some(ShaderSel {
            tf: desc.tf,
            in_scale: desc.relative_scale(self.sdr_white_nits),
            out_hdr,
            sdr_white: self.sdr_white_nits,
            content_peak,
            mat,
        })
    }

    /// The conversion program plus its uniforms for one selection.
    pub fn program_for(&self, sel: &ShaderSel) -> Option<(GlesTexProgram, Vec<Uniform<'static>>)> {
        let program = self.program.clone()?;
        // GL takes column-major; `mat` is row-major.
        let m = sel.mat;
        let col_major = [
            m[0][0] as f32, m[1][0] as f32, m[2][0] as f32,
            m[0][1] as f32, m[1][1] as f32, m[2][1] as f32,
            m[0][2] as f32, m[1][2] as f32, m[2][2] as f32,
        ];
        let uniforms = vec![
            Uniform::new("cw_tf_in", sel.tf.shader_id()),
            Uniform::new("cw_out_hdr", if sel.out_hdr { 1.0f32 } else { 0.0 }),
            Uniform::new("cw_in_scale", sel.in_scale),
            Uniform::new("cw_sdr_white", sel.sdr_white),
            Uniform::new("cw_content_peak", sel.content_peak),
            Uniform::new(
                "cw_mat",
                UniformValue::Matrix3x3 { matrices: vec![col_major], transpose: false },
            ),
        ];
        Some((program, uniforms))
    }
}

/// How one surface is converted to the output.
#[derive(Clone, Debug, PartialEq)]
pub struct ShaderSel {
    tf: Tf,
    in_scale: f32,
    out_hdr: bool,
    sdr_white: f32,
    content_peak: f32,
    mat: [[f64; 3]; 3],
}

fn uniform_names() -> Vec<UniformName<'static>> {
    vec![
        UniformName::new("cw_tf_in", UniformType::_1f),
        UniformName::new("cw_out_hdr", UniformType::_1f),
        UniformName::new("cw_in_scale", UniformType::_1f),
        UniformName::new("cw_sdr_white", UniformType::_1f),
        UniformName::new("cw_content_peak", UniformType::_1f),
        UniformName::new("cw_mat", UniformType::Matrix3x3),
    ]
}

/// smithay texture-shader template with colour conversion. `//_DEFINES_`
/// receives EXTERNAL / NO_ALPHA / DEBUG_FLAGS from the renderer.
const CONVERT_SHADER: &str = r#"#version 100

//_DEFINES_

#if defined(EXTERNAL)
#extension GL_OES_EGL_image_external : require
#endif

#ifdef GL_FRAGMENT_PRECISION_HIGH
precision highp float;
#else
precision mediump float;
#endif

#if defined(EXTERNAL)
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif

uniform float alpha;
varying vec2 v_coords;

#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

uniform float cw_tf_in;        // 0 sRGB, 1 gamma 2.2, 2 extended linear, 3 PQ, 4 BT.1886
uniform float cw_out_hdr;      // 1: BT.2100 PQ out, 0: sRGB out
uniform float cw_in_scale;     // cd/m2 of 1.0 for relative input encodings
uniform float cw_sdr_white;    // cd/m2 of SDR reference white on the output
uniform float cw_content_peak; // cd/m2 the SDR roll-off maps to white
uniform mat3 cw_mat;           // linear input primaries -> output primaries

const float PQ_M1 = 0.1593017578125;
const float PQ_M2 = 78.84375;
const float PQ_C1 = 0.8359375;
const float PQ_C2 = 18.8515625;
const float PQ_C3 = 18.6875;

vec3 srgb_eotf(vec3 c) {
    vec3 lo = c / 12.92;
    vec3 hi = pow((c + 0.055) / 1.055, vec3(2.4));
    return mix(lo, hi, step(vec3(0.04045), c));
}

vec3 srgb_oetf(vec3 c) {
    vec3 lo = c * 12.92;
    vec3 hi = 1.055 * pow(c, vec3(1.0 / 2.4)) - 0.055;
    return mix(lo, hi, step(vec3(0.0031308), c));
}

// PQ signal -> linear, 1.0 = 10000 cd/m2.
vec3 pq_eotf(vec3 e) {
    vec3 p = pow(clamp(e, 0.0, 1.0), vec3(1.0 / PQ_M2));
    return pow(max(p - PQ_C1, 0.0) / (PQ_C2 - PQ_C3 * p), vec3(1.0 / PQ_M1));
}

// Linear (1.0 = 10000 cd/m2) -> PQ signal.
vec3 pq_oetf(vec3 y) {
    vec3 p = pow(clamp(y, 0.0, 1.0), vec3(PQ_M1));
    return pow((PQ_C1 + PQ_C2 * p) / (1.0 + PQ_C3 * p), vec3(PQ_M2));
}

void main() {
    vec4 color = texture2D(tex, v_coords);
#if defined(NO_ALPHA)
    color.a = 1.0;
#endif
    // Textures are premultiplied; convert the straight colour.
    vec3 rgb = color.a > 0.0 ? color.rgb / color.a : vec3(0.0);

    vec3 nits;
    if (cw_tf_in < 0.5) {
        nits = srgb_eotf(clamp(rgb, 0.0, 1.0)) * cw_in_scale;
    } else if (cw_tf_in < 1.5) {
        nits = pow(clamp(rgb, 0.0, 1.0), vec3(2.2)) * cw_in_scale;
    } else if (cw_tf_in < 2.5) {
        nits = rgb * cw_in_scale;
    } else if (cw_tf_in < 3.5) {
        nits = pq_eotf(rgb) * 10000.0;
    } else {
        nits = pow(clamp(rgb, 0.0, 1.0), vec3(2.4)) * cw_in_scale;
    }
    nits = max(cw_mat * nits, 0.0);

    vec3 outc;
    if (cw_out_hdr > 0.5) {
        outc = pq_oetf(nits / 10000.0);
    } else {
        vec3 rel = nits / cw_sdr_white;
        float w = max(cw_content_peak / cw_sdr_white, 1.0);
        float m = max(max(rel.r, rel.g), rel.b);
        if (w > 1.0 && m > 0.0) {
            // Extended Reinhard on the max channel: content peak -> SDR white.
            float t = m * (1.0 + m / (w * w)) / (1.0 + m);
            rel *= t / m;
        }
        outc = srgb_oetf(clamp(rel, 0.0, 1.0));
    }

    color = vec4(outc * color.a, color.a) * alpha;

#if defined(DEBUG_FLAGS)
    if (tint == 1.0)
        color = vec4(0.0, 0.2, 0.0, 0.2) + color * 0.8;
#endif

    gl_FragColor = color;
}
"#;

// ---------------------------------------------------------------------------
// Colour math

fn rgb_to_xyz(c: &Chromaticities) -> [[f64; 3]; 3] {
    let xyz = |x: f64, y: f64| [x / y, 1.0, (1.0 - x - y) / y];
    let (r, g, b, w) = (xyz(c[0], c[1]), xyz(c[2], c[3]), xyz(c[4], c[5]), xyz(c[6], c[7]));
    let m = [[r[0], g[0], b[0]], [r[1], g[1], b[1]], [r[2], g[2], b[2]]];
    let inv = invert3(&m);
    let s = mul_vec(&inv, &w);
    [
        [m[0][0] * s[0], m[0][1] * s[1], m[0][2] * s[2]],
        [m[1][0] * s[0], m[1][1] * s[1], m[1][2] * s[2]],
        [m[2][0] * s[0], m[2][1] * s[1], m[2][2] * s[2]],
    ]
}

/// Linear RGB in `from` primaries -> linear RGB in `to` primaries (no
/// chromatic adaptation; every supported white point is D65 except DCI's).
pub fn primaries_conversion(from: &Chromaticities, to: &Chromaticities) -> [[f64; 3]; 3] {
    mul3(&invert3(&rgb_to_xyz(to)), &rgb_to_xyz(from))
}

fn is_identity(m: &[[f64; 3]; 3]) -> bool {
    (0..3).all(|i| (0..3).all(|j| (m[i][j] - if i == j { 1.0 } else { 0.0 }).abs() < 1e-3))
}

fn mul3(a: &[[f64; 3]; 3], b: &[[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let mut out = [[0.0; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            out[i][j] = (0..3).map(|k| a[i][k] * b[k][j]).sum();
        }
    }
    out
}

fn mul_vec(a: &[[f64; 3]; 3], v: &[f64; 3]) -> [f64; 3] {
    [
        a[0][0] * v[0] + a[0][1] * v[1] + a[0][2] * v[2],
        a[1][0] * v[0] + a[1][1] * v[1] + a[1][2] * v[2],
        a[2][0] * v[0] + a[2][1] * v[1] + a[2][2] * v[2],
    ]
}

fn invert3(m: &[[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let det = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
    let d = if det.abs() < 1e-12 { 1e-12 } else { det };
    [
        [
            (m[1][1] * m[2][2] - m[1][2] * m[2][1]) / d,
            (m[0][2] * m[2][1] - m[0][1] * m[2][2]) / d,
            (m[0][1] * m[1][2] - m[0][2] * m[1][1]) / d,
        ],
        [
            (m[1][2] * m[2][0] - m[1][0] * m[2][2]) / d,
            (m[0][0] * m[2][2] - m[0][2] * m[2][0]) / d,
            (m[0][2] * m[1][0] - m[0][0] * m[1][2]) / d,
        ],
        [
            (m[1][0] * m[2][1] - m[1][1] * m[2][0]) / d,
            (m[0][1] * m[2][0] - m[0][0] * m[2][1]) / d,
            (m[0][0] * m[1][1] - m[0][1] * m[1][0]) / d,
        ],
    ]
}

fn to_chroma(v: [i32; 8]) -> Chromaticities {
    v.map(|x| f64::from(x) / 1_000_000.0)
}

fn from_chroma(c: &Chromaticities) -> [i32; 8] {
    c.map(|x| (x * 1_000_000.0).round() as i32)
}

// ---------------------------------------------------------------------------
// Protocol

fn send_ready(desc: &WpImageDescriptionV1, identity: u32) {
    desc.ready(identity);
}

impl GlobalDispatch<WpColorManagerV1, ()> for HeadlessState {
    fn bind(
        _state: &mut Self,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<WpColorManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let mgr = data_init.init(resource, ());
        mgr.supported_intent(RenderIntent::Perceptual);
        for feature in [
            Feature::Parametric,
            Feature::SetPrimaries,
            Feature::SetLuminances,
            Feature::SetMasteringDisplayPrimaries,
            Feature::ExtendedTargetVolume,
            Feature::WindowsScrgb,
        ] {
            mgr.supported_feature(feature);
        }
        for tf in SUPPORTED_TFS {
            mgr.supported_tf_named(tf);
        }
        for p in SUPPORTED_PRIMARIES {
            mgr.supported_primaries_named(p);
        }
        mgr.done();
    }
}

impl Dispatch<WpColorManagerV1, ()> for HeadlessState {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &WpColorManagerV1,
        request: wp_color_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use wp_color_manager_v1::Request;
        match request {
            Request::Destroy => {}
            Request::GetOutput { id, .. } => {
                let output = data_init.init(id, ());
                state.color.outputs.push(output);
            }
            Request::GetSurface { id, surface } => {
                let exists = with_surface_color(&surface, |c| std::mem::replace(&mut c.has_object, true));
                if exists {
                    resource.post_error(
                        wp_color_manager_v1::Error::SurfaceExists,
                        "wl_surface already has a color management surface",
                    );
                }
                data_init.init(id, SurfaceRef(surface.downgrade()));
            }
            Request::GetSurfaceFeedback { id, surface } => {
                let fb = data_init.init(id, SurfaceRef(surface.downgrade()));
                state.color.feedbacks.push(fb);
            }
            Request::CreateIccCreator { obj } => {
                data_init.init(obj, ());
                resource.post_error(
                    wp_color_manager_v1::Error::UnsupportedFeature,
                    "ICC image descriptions are not supported",
                );
            }
            Request::CreateParametricCreator { obj } => {
                data_init.init(obj, ParamsData::default());
            }
            Request::CreateWindowsScrgb { image_description } => {
                let identity = state.color.alloc_identity();
                let desc = data_init.init(
                    image_description,
                    DescData { desc: Some(ImageDesc::windows_scrgb()) },
                );
                send_ready(&desc, identity);
            }
            _ => {}
        }
    }
}

impl Dispatch<WpColorManagementOutputV1, ()> for HeadlessState {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &WpColorManagementOutputV1,
        request: wp_color_management_output_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use wp_color_management_output_v1::Request;
        match request {
            Request::GetImageDescription { image_description } => {
                let desc = data_init.init(
                    image_description,
                    DescData { desc: Some(state.color.output_desc()) },
                );
                send_ready(&desc, state.color.output_identity);
            }
            Request::Destroy => state.color.outputs.retain(|o| o != resource),
            _ => {}
        }
    }
}

impl Dispatch<WpColorManagementSurfaceV1, SurfaceRef> for HeadlessState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        resource: &WpColorManagementSurfaceV1,
        request: wp_color_management_surface_v1::Request,
        data: &SurfaceRef,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        use wp_color_management_surface_v1::Request;
        let Ok(surface) = data.0.upgrade() else {
            // The wl_surface is gone: the object is inert.
            return;
        };
        match request {
            Request::SetImageDescription { image_description, render_intent } => {
                if !matches!(render_intent, WEnum::Value(RenderIntent::Perceptual)) {
                    resource.post_error(
                        wp_color_management_surface_v1::Error::RenderIntent,
                        "only the perceptual render intent is supported",
                    );
                    return;
                }
                let desc = image_description.data::<DescData>().and_then(|d| d.desc.clone());
                match desc {
                    Some(desc) => with_surface_color(&surface, |c| c.pending = Some(Some(desc))),
                    None => resource.post_error(
                        wp_color_management_surface_v1::Error::ImageDescription,
                        "image description is not ready",
                    ),
                }
            }
            Request::UnsetImageDescription => with_surface_color(&surface, |c| c.pending = Some(None)),
            Request::Destroy => with_surface_color(&surface, |c| {
                c.has_object = false;
                c.pending = Some(None);
            }),
            _ => {}
        }
    }
}

impl Dispatch<WpColorManagementSurfaceFeedbackV1, SurfaceRef> for HeadlessState {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &WpColorManagementSurfaceFeedbackV1,
        request: wp_color_management_surface_feedback_v1::Request,
        _data: &SurfaceRef,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use wp_color_management_surface_feedback_v1::Request;
        match request {
            Request::GetPreferred { image_description }
            | Request::GetPreferredParametric { image_description } => {
                let desc = data_init.init(
                    image_description,
                    DescData { desc: Some(state.color.output_desc()) },
                );
                send_ready(&desc, state.color.output_identity);
            }
            Request::Destroy => state.color.feedbacks.retain(|f| f != resource),
            _ => {}
        }
    }
}

impl Dispatch<WpImageDescriptionCreatorIccV1, ()> for HeadlessState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &WpImageDescriptionCreatorIccV1,
        _request: <WpImageDescriptionCreatorIccV1 as Resource>::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        // Never reachable: creating one is a protocol error (unsupported feature).
    }
}

impl Dispatch<WpImageDescriptionCreatorParamsV1, ParamsData> for HeadlessState {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &WpImageDescriptionCreatorParamsV1,
        request: wp_image_description_creator_params_v1::Request,
        data: &ParamsData,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use wp_image_description_creator_params_v1::{Error, Request};
        let mut b = data.0.lock().unwrap_or_else(|p| p.into_inner());
        let already = |set: bool, res: &WpImageDescriptionCreatorParamsV1| {
            if set {
                res.post_error(Error::AlreadySet, "property already set");
            }
            set
        };
        match request {
            Request::SetTfNamed { tf } => {
                if already(b.tf.is_some(), resource) {
                    return;
                }
                match tf.into_result().ok().and_then(Tf::from_named) {
                    Some(tf) => b.tf = Some(tf),
                    None => resource.post_error(Error::InvalidTf, "unsupported transfer function"),
                }
            }
            Request::SetTfPower { eexp } => {
                if already(b.tf.is_some(), resource) {
                    return;
                }
                // Not advertised (set_tf_power), but map the common gammas.
                b.tf = Some(if eexp >= 23_000 { Tf::Bt1886 } else { Tf::Gamma22 });
            }
            Request::SetPrimariesNamed { primaries } => {
                if already(b.primaries.is_some(), resource) {
                    return;
                }
                match primaries.into_result().ok().and_then(|p| named_primaries(p).map(|c| (c, p))) {
                    Some((c, p)) => b.primaries = Some((c, Some(p))),
                    None => resource.post_error(Error::InvalidPrimariesNamed, "unsupported primaries"),
                }
            }
            Request::SetPrimaries { r_x, r_y, g_x, g_y, b_x, b_y, w_x, w_y } => {
                if already(b.primaries.is_some(), resource) {
                    return;
                }
                b.primaries = Some((to_chroma([r_x, r_y, g_x, g_y, b_x, b_y, w_x, w_y]), None));
            }
            Request::SetLuminances { min_lum, max_lum, reference_lum } => {
                if already(b.luminances.is_some(), resource) {
                    return;
                }
                if max_lum <= min_lum / 10_000 || reference_lum <= min_lum / 10_000 {
                    resource.post_error(Error::InvalidLuminance, "invalid luminances");
                    return;
                }
                b.luminances = Some((min_lum, max_lum, reference_lum));
            }
            Request::SetMasteringDisplayPrimaries { r_x, r_y, g_x, g_y, b_x, b_y, w_x, w_y } => {
                if already(b.mastering_primaries.is_some(), resource) {
                    return;
                }
                b.mastering_primaries = Some(to_chroma([r_x, r_y, g_x, g_y, b_x, b_y, w_x, w_y]));
            }
            Request::SetMasteringLuminance { min_lum, max_lum } => {
                if already(b.mastering_luminance.is_some(), resource) {
                    return;
                }
                b.mastering_luminance = Some((min_lum, max_lum));
            }
            Request::SetMaxCll { max_cll } => {
                if !already(b.max_cll.is_some(), resource) {
                    b.max_cll = Some(max_cll);
                }
            }
            Request::SetMaxFall { max_fall } => {
                if !already(b.max_fall.is_some(), resource) {
                    b.max_fall = Some(max_fall);
                }
            }
            Request::Create { image_description } => {
                let (Some(tf), Some((primaries, primaries_named))) = (b.tf, b.primaries) else {
                    resource.post_error(Error::IncompleteSet, "transfer function and primaries are required");
                    data_init.init(image_description, DescData { desc: None });
                    return;
                };
                let desc = ImageDesc {
                    tf,
                    primaries,
                    primaries_named,
                    luminances: b.luminances,
                    mastering_primaries: b.mastering_primaries,
                    mastering_luminance: b.mastering_luminance,
                    max_cll: b.max_cll,
                    max_fall: b.max_fall,
                };
                let identity = state.color.alloc_identity();
                let obj = data_init.init(image_description, DescData { desc: Some(desc) });
                send_ready(&obj, identity);
            }
            _ => {}
        }
    }
}

impl Dispatch<WpImageDescriptionV1, DescData> for HeadlessState {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &WpImageDescriptionV1,
        request: wp_image_description_v1::Request,
        data: &DescData,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use wp_image_description_v1::Request;
        if let Request::GetInformation { information } = request {
            let info = data_init.init(information, ());
            let Some(desc) = &data.desc else {
                resource.post_error(wp_image_description_v1::Error::NotReady, "image description failed");
                return;
            };
            state.color.deferred_info.push((info, desc.clone()));
        }
    }
}

impl Dispatch<WpImageDescriptionInfoV1, ()> for HeadlessState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &WpImageDescriptionInfoV1,
        _request: <WpImageDescriptionInfoV1 as Resource>::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}

fn send_information(info: &WpImageDescriptionInfoV1, desc: &ImageDesc) {
    let p = from_chroma(&desc.primaries);
    info.primaries(p[0], p[1], p[2], p[3], p[4], p[5], p[6], p[7]);
    if let Some(named) = desc.primaries_named {
        info.primaries_named(named);
    }
    info.tf_named(desc.tf.named());
    let (min, max, reference) = desc.luminances.unwrap_or(match desc.tf {
        Tf::Pq => (50, 10_000, 203),
        Tf::ExtLinear => (0, 10_000, 203),
        _ => (2_000, 80, 80),
    });
    info.luminances(min, max, reference);
    let tp = from_chroma(desc.mastering_primaries.as_ref().unwrap_or(&desc.primaries));
    info.target_primaries(tp[0], tp[1], tp[2], tp[3], tp[4], tp[5], tp[6], tp[7]);
    let (tmin, tmax) = desc.mastering_luminance.unwrap_or((min, max));
    info.target_luminance(tmin, tmax);
    if let Some(cll) = desc.max_cll {
        info.target_max_cll(cll);
    }
    if let Some(fall) = desc.max_fall {
        info.target_max_fall(fall);
    }
    info.done();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bt709_to_bt2020_matches_bt2087() {
        let m = primaries_conversion(&BT709, &BT2020);
        let expect = [
            [0.6274, 0.3293, 0.0433],
            [0.0691, 0.9195, 0.0114],
            [0.0164, 0.0880, 0.8956],
        ];
        for i in 0..3 {
            for j in 0..3 {
                assert!((m[i][j] - expect[i][j]).abs() < 2e-4, "{i},{j}: {}", m[i][j]);
            }
        }
        assert!(is_identity(&primaries_conversion(&BT2020, &BT2020)));
    }

    #[test]
    fn passthrough_selection() {
        let mut cs = ColorState {
            hdr: false,
            sdr_white_nits: 203.0,
            peak_nits: 1000.0,
            output_identity: 1,
            outputs: Vec::new(),
            feedbacks: Vec::new(),
            next_identity: 2,
            program: None,
            deferred_info: Vec::new(),
        };
        // No program: everything passes through (HDR unsupported).
        assert!(cs.selection(&ImageDesc::srgb()).is_none());
        cs.hdr = true;
        assert!(!cs.hdr_capable());
    }
}
