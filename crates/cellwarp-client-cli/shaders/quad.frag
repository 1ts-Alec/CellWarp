#version 450

layout(location = 0) in vec2 v_uv;
layout(location = 0) out vec4 o_color;

layout(set = 0, binding = 0) uniform sampler2D u_video_tex;
// Sampled with VK_FILTER_NEAREST so dilated tile boundaries keep UI text & crosshairs razor-sharp.
layout(set = 0, binding = 1) uniform sampler2D u_hud_mask;

// Phase 4 right-stick perspective homography, overscan crop, & HUD masking parameters.
layout(push_constant) uniform WarpParams {
    vec4 h_col0;
    vec4 h_col1;
    vec4 h_col2;
    vec2 overscan_min;
    vec2 overscan_max;
    float hud_mask_enabled;
    float _pad;
} pc;

void main() {
    vec2 uv_span = pc.overscan_max - pc.overscan_min;
    vec2 uv_base = pc.overscan_min + v_uv * uv_span;

    if (pc.hud_mask_enabled > 0.5) {
        float mask_val = texture(u_hud_mask, v_uv).r;
        if (mask_val > 0.5) {
            o_color = texture(u_video_tex, clamp(uv_base, vec2(0.0), vec2(1.0)));
            return;
        }
    }

    vec3 h_p = pc.h_col0.xyz * v_uv.x + pc.h_col1.xyz * v_uv.y + pc.h_col2.xyz;
    vec2 uv_nom = h_p.xy / max(h_p.z, 1e-4);
    vec2 uv_tex = pc.overscan_min + uv_nom * uv_span;

    // Fade gently only if warp angle exceeds the host overscan border.
    vec2 clamped = clamp(uv_tex, vec2(0.0), vec2(1.0));
    vec2 oob = abs(uv_tex - clamped);
    float vignette = 1.0 - clamp(max(oob.x, oob.y) * 28.0, 0.0, 1.0);

    // Prevent warped background pixels from pulling texels out of an unwarped static HUD tile.
    if (pc.hud_mask_enabled > 0.5) {
        float src_mask = texture(u_hud_mask, clamp(uv_nom, vec2(0.0), vec2(1.0))).r;
        if (src_mask > 0.5) {
            uv_tex = uv_base;
            vignette = 1.0;
        }
    }

    vec4 col = texture(u_video_tex, clamp(uv_tex, vec2(0.0), vec2(1.0)));
    o_color = vec4(col.rgb * vignette, 1.0);
}
