precision highp float;

uniform float niri_scale;
uniform vec2 niri_size;
varying vec2 niri_v_coords;

uniform sampler2D window_tex;
uniform sampler2D background_tex;
uniform vec4 window_rect;
uniform vec4 corner_radius;

float niri_rounding_alpha(vec2 coords, vec2 size, vec4 corner_radius);

void main() {
    vec2 pos = niri_v_coords * niri_size - window_rect.xy;
    vec2 size = window_rect.zw;
    vec4 background = texture2D(background_tex, niri_v_coords);
    if (pos.x < 0.0 || pos.y < 0.0 || pos.x >= size.x || pos.y >= size.y) {
        gl_FragColor = background;
        return;
    }

    // Mix once so padding never shows through translucent window pixels.
    float coverage = niri_rounding_alpha(pos / niri_scale, size / niri_scale, corner_radius);
    gl_FragColor = mix(background, texture2D(window_tex, pos / size), coverage);
}
