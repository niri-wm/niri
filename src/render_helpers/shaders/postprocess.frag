uniform float noise;
uniform float saturation;
uniform vec4 bg_color;

uniform sampler2D surface_tex;
uniform int alpha_mask_enabled;
uniform float alpha_threshold;
uniform mat3 input_to_surface;
uniform vec4 surface_uv_bounds;
uniform vec2 surface_texel_size;

// Sin-less white noise by David Hoskins (MIT License).
// https://www.shadertoy.com/view/4djSRW
float hash12(vec2 p) {
    vec3 p3 = fract(vec3(p.xyx) * 0.1031);
    p3 += dot(p3, p3.yzx + 33.33);
    return fract((p3.x + p3.y) * p3.z);
}

vec3 saturate(vec3 color, float sat) {
    const vec3 w = vec3(0.2126, 0.7152, 0.0722);
    return mix(vec3(dot(color, w)), color, sat);
}

float sample_surface_alpha_clamped(vec2 uv) {
    vec2 center = 0.5 * (surface_uv_bounds.xy + surface_uv_bounds.zw);
    vec2 half_texel = 0.5 * surface_texel_size;
    vec2 lo = min(surface_uv_bounds.xy + half_texel, center);
    vec2 hi = max(surface_uv_bounds.zw - half_texel, center);
    return texture2D(surface_tex, clamp(uv, lo, hi)).a;
}

vec4 postprocess(vec4 color) {
    // Alpha-mask the background effect by the surface's own alpha. Fragments outside the surface
    // or at/below alpha_threshold are zeroed so the unblurred backdrop shows through; fragments on
    // anti-aliased edges above alpha_threshold are smoothly feathered using the 1-pixel
    // neighborhood without attenuating low-opacity interiors or creating halos around interior
    // opaque content (such as text over a translucent panel).
    float alpha_mask = 1.0;
    if (alpha_mask_enabled == 1) {
        vec2 surface_uv = (input_to_surface * vec3(v_coords, 1.0)).xy;

        // Compute screen-space UV derivatives before any non-uniform early return.
#ifdef GL_OES_standard_derivatives
        vec2 dx = dFdx(surface_uv);
        vec2 dy = dFdy(surface_uv);
#else
        vec2 dx = vec2(surface_texel_size.x, 0.0);
        vec2 dy = vec2(0.0, surface_texel_size.y);
#endif

        if (surface_uv.x < surface_uv_bounds.x || surface_uv.x > surface_uv_bounds.z
            || surface_uv.y < surface_uv_bounds.y || surface_uv.y > surface_uv_bounds.w) {
            return vec4(0.0);
        }

        float surface_a = sample_surface_alpha_clamped(surface_uv);
        if (surface_a <= alpha_threshold) {
            return vec4(0.0);
        }

        float a_px = sample_surface_alpha_clamped(surface_uv + dx);
        float a_nx = sample_surface_alpha_clamped(surface_uv - dx);
        float a_py = sample_surface_alpha_clamped(surface_uv + dy);
        float a_ny = sample_surface_alpha_clamped(surface_uv - dy);

        float a_min = min(surface_a, min(min(a_px, a_nx), min(a_py, a_ny)));
        float a_max = max(surface_a, max(max(a_px, a_nx), max(a_py, a_ny)));

        float d = surface_a - alpha_threshold;
        float edge_t = clamp(d / max(a_max - alpha_threshold, 1e-6), 0.0, 1.0);
        float interior_t = clamp((a_min - alpha_threshold) / max(d, 1e-6), 0.0, 1.0);
        alpha_mask = mix(edge_t, 1.0, interior_t);
    }

    if (saturation != 1.0) {
        color.rgb = saturate(color.rgb, saturation);
    }

    if (noise > 0.0) {
        vec2 uv = gl_FragCoord.xy;
        color.rgb += (hash12(uv) - 0.5) * noise;
    }

    // Mix bg_color behind the texture (both premultiplied alpha).
    color = color + bg_color * (1.0 - color.a);

    return color * alpha_mask;
}
