precision highp float;

#if defined(DEBUG_FLAGS)
uniform float niri_tint;
#endif

varying vec2 niri_v_coords;

// Maps the normalized, box-local `niri_v_coords` directly to the cursor texture's UV space,
// already baking in the centering, rotation and anisotropic stretch for this trail copy (see
// `niri.rs`'s trail rendering). Points outside [0, 1] fall off the actual sprite and are left
// transparent, rather than relying on implicit sampler clamping.
uniform mat3 niri_v_to_tex;
uniform sampler2D niri_tex;

uniform float niri_alpha;

void main() {
    vec3 coords_tex = niri_v_to_tex * vec3(niri_v_coords, 1.0);

    vec4 color = vec4(0.0);
    if (0.0 <= coords_tex.x && coords_tex.x <= 1.0
            && 0.0 <= coords_tex.y && coords_tex.y <= 1.0) {
        color = texture2D(niri_tex, coords_tex.xy);
    }

    color = color * niri_alpha;

#if defined(DEBUG_FLAGS)
    if (niri_tint == 1.0)
        color = vec4(0.0, 0.2, 0.0, 0.2) + color * 0.8;
#endif

    gl_FragColor = color;
}
