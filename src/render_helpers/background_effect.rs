use std::sync::{Arc, Mutex, Once};

use glam::{Mat3, Vec2};
use niri_config::CornerRadius;
use smithay::backend::allocator::Buffer as _;
use smithay::backend::renderer::gles::{ffi, GlesError, GlesFrame, GlesRenderer, GlesTexture};
use smithay::backend::renderer::utils::{import_surface, RendererSurfaceStateUserData};
use smithay::backend::renderer::{buffer_has_alpha, Renderer as _, Texture as _};
use smithay::utils::{Buffer, Logical, Point, Rectangle, Scale, Size, Transform};
use smithay::wayland::compositor::{with_states, SurfaceData};
use smithay::wayland::dmabuf::get_dmabuf;
use smithay::wayland::single_pixel_buffer::get_single_pixel_buffer;
use wayland_server::protocol::wl_surface::WlSurface;

use crate::handlers::background_effect::get_cached_blur_region;
use crate::niri_render_elements;
use crate::render_helpers::blur::BlurOptions;
use crate::render_helpers::damage::ExtraDamage;
use crate::render_helpers::framebuffer_effect::{FramebufferEffect, FramebufferEffectElement};
use crate::render_helpers::xray::{XrayElement, XrayPos};
use crate::render_helpers::RenderCtx;
use crate::utils::region::TransformedRegion;
use crate::utils::surface_geo;

#[derive(Debug)]
pub struct BackgroundEffect {
    nonxray: FramebufferEffect,
    /// Damage when options change.
    damage: ExtraDamage,
    /// Corner radius for clipping.
    ///
    /// Stored here in addition to `RenderParams` to damage when it changes.
    // FIXME: would be good to remove this duplication of radius.
    corner_radius: CornerRadius,
    blur_config: niri_config::Blur,
    options: Options,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Options {
    pub blur: bool,
    pub xray: bool,
    pub ignore_alpha: Option<f64>,
    pub noise: Option<f64>,
    pub saturation: Option<f64>,
}

impl Options {
    fn is_visible(&self) -> bool {
        self.xray
            || self.blur
            || self.noise.is_some_and(|x| x > 0.)
            || self.saturation.is_some_and(|x| x != 1.)
    }
}

/// Render-time parameters.
#[derive(Debug)]
pub struct RenderParams {
    /// Geometry of the background effect.
    pub geometry: Rectangle<f64, Logical>,
    /// Effect subregion, will be clipped to `geometry`.
    ///
    /// `subregion.iter()` should return `geometry`-relative rectangles.
    pub subregion: Option<TransformedRegion>,
    /// Geometry and radius for clipping in the same coordinate space as `geometry`.
    pub clip: Option<(Rectangle<f64, Logical>, CornerRadius)>,
    /// Scale to use for rounding to physical pixels.
    pub scale: f64,
}

impl RenderParams {
    fn fit_clip_radius(&mut self) {
        if let Some((geo, radius)) = &mut self.clip {
            // HACK: increase radius to avoid slight bleed on rounded corners.
            *radius = radius.expanded_by(1.);

            *radius = radius.fit_to(geo.size.w as f32, geo.size.h as f32);
        }
    }
}

niri_render_elements! {
    BackgroundEffectElement => {
        FramebufferEffect = FramebufferEffectElement,
        Xray = XrayElement,
        ExtraDamage = ExtraDamage,
    }
}

impl BackgroundEffect {
    pub fn new() -> Self {
        Self {
            nonxray: FramebufferEffect::new(),
            damage: ExtraDamage::new(),
            corner_radius: CornerRadius::default(),
            blur_config: niri_config::Blur::default(),
            options: Options::default(),
        }
    }

    /// Damage the background effect, for example when a blur subregion changes.
    pub fn damage(&mut self) {
        self.damage.damage_all();
        self.nonxray.damage();
    }

    pub fn update_config(&mut self, config: niri_config::Blur) {
        if self.blur_config == config {
            return;
        }

        self.blur_config = config;
        self.damage.damage_all();
        self.nonxray.damage();
    }

    pub fn update_render_elements(
        &mut self,
        corner_radius: CornerRadius,
        effect: niri_config::BackgroundEffect,
        has_blur_region: bool,
    ) {
        // If the surface explicitly requests a blur region, default blur to true.
        let blur = if has_blur_region {
            effect.blur != Some(false)
        } else {
            effect.blur == Some(true)
        };

        let mut options = Options {
            blur,
            xray: effect.xray == Some(true),
            ignore_alpha: effect.ignore_alpha,
            noise: effect.noise,
            saturation: effect.saturation,
        };

        // If we have some background effect but xray wasn't explicitly set, default it to true
        // since it's cheaper.
        if options.is_visible() && effect.xray.is_none() {
            options.xray = true;
        }

        if self.options == options && self.corner_radius == corner_radius {
            return;
        }

        self.options = options;
        self.corner_radius = corner_radius;
        self.damage.damage_all();
        self.nonxray.damage();
    }

    pub fn is_visible(&self) -> bool {
        self.options.is_visible()
    }

    pub fn render(
        &self,
        ctx: RenderCtx<GlesRenderer>,
        ns: Option<usize>,
        mut params: RenderParams,
        xray_pos: XrayPos,
        alpha_mask: Option<AlphaMask>,
        push: &mut dyn FnMut(BackgroundEffectElement),
    ) {
        if !self.is_visible() {
            return;
        }

        if let Some(clip) = &mut params.clip {
            clip.1 = self.corner_radius;
        }
        params.fit_clip_radius();

        let damage = self.damage.render(params.geometry);

        // Use noise/saturation from options, falling back to blur defaults if blurred, and
        // to no effect if not blurred.
        let blur = self.options.blur && !self.blur_config.off;
        let blur_options = blur.then_some(BlurOptions::from(self.blur_config));
        let noise = if blur { self.blur_config.noise } else { 0. };
        let noise = self.options.noise.unwrap_or(noise) as f32;
        let saturation = if blur {
            self.blur_config.saturation
        } else {
            1.
        };
        let saturation = self.options.saturation.unwrap_or(saturation) as f32;

        let alpha_mask = match (self.options.ignore_alpha, alpha_mask) {
            (Some(threshold), Some(mut m)) => {
                m.threshold = threshold as f32;
                Some(m)
            }
            _ => None,
        };

        if self.options.xray {
            let Some(xray) = ctx.xray else {
                return;
            };

            push(damage.into());
            xray.render(
                ctx,
                params,
                xray_pos,
                blur,
                noise,
                saturation,
                alpha_mask,
                &mut |elem| push(elem.into()),
            );
        } else {
            // Render non-xray effect.
            let elem = self
                .nonxray
                .render(ns, params, blur_options, noise, saturation, alpha_mask);
            push(elem.into());
        }
    }
}

#[derive(Debug, Clone)]
pub struct AlphaMask {
    pub surface_tex: GlesTexture,
    pub surface_geo: Rectangle<f64, Logical>,
    /// Maps normalized surface coordinates `[0, 1]^2` to `surface_tex` UV coordinates,
    /// accounting for `wp_viewporter`, `buffer_scale`, `buffer_transform`, and `y_inverted`.
    pub surface_to_tex: Mat3,
    /// Valid UV rectangle `[min_u, min_v, max_u, max_v]` of the surface in `surface_tex`.
    pub uv_bounds: [f32; 4],
    /// Size of one texel `[1.0 / tex_w, 1.0 / tex_h]` in `surface_tex`.
    pub texel_size: [f32; 2],
    pub threshold: f32,
}

/// Computes the matrix mapping normalized surface coordinates `[0, 1]^2` to `surface_tex` UV
/// coordinates, together with the valid UV bounds `[min_u, min_v, max_u, max_v]`.
///
/// Mirrors Smithay's `WaylandSurfaceRenderElement::src()` + `build_texture_mat()` + `y_inverted`
/// so the alpha mask aligns pixel-for-pixel with the rendered surface regardless of
/// `wp_viewporter`, `buffer_scale`, `buffer_transform`, or `y_inverted`.
pub fn surface_uv_to_tex_uv(
    view_src: Rectangle<f64, Logical>,
    buffer_scale: i32,
    buffer_transform: Transform,
    buffer_size: Size<i32, Logical>,
    tex_size: Size<i32, Buffer>,
    y_inverted: bool,
) -> (Mat3, [f32; 4]) {
    let src = view_src.to_buffer(
        f64::from(buffer_scale),
        buffer_transform,
        &buffer_size.to_f64(),
    );

    let dst_src_size = buffer_transform.transform_size(src.size);
    let mut mat = Mat3::from_scale(Vec2::new(dst_src_size.w as f32, dst_src_size.h as f32));

    let translation = match buffer_transform {
        Transform::Normal => Vec2::ZERO,
        Transform::_90 => Vec2::new(0., dst_src_size.w as f32),
        Transform::_180 => Vec2::new(dst_src_size.w as f32, dst_src_size.h as f32),
        Transform::_270 => Vec2::new(dst_src_size.h as f32, 0.),
        Transform::Flipped => Vec2::new(dst_src_size.w as f32, 0.),
        Transform::Flipped90 => Vec2::ZERO,
        Transform::Flipped180 => Vec2::new(0., dst_src_size.h as f32),
        Transform::Flipped270 => Vec2::new(dst_src_size.h as f32, dst_src_size.w as f32),
    };
    mat = Mat3::from_translation(translation) * buffer_transform.matrix() * mat;
    mat = Mat3::from_translation(Vec2::new(src.loc.x as f32, src.loc.y as f32)) * mat;
    mat = Mat3::from_scale(Vec2::new(
        (1.0 / f64::from(tex_size.w)) as f32,
        (1.0 / f64::from(tex_size.h)) as f32,
    )) * mat;

    if y_inverted {
        mat =
            Mat3::from_translation(Vec2::new(0., 1.)) * Mat3::from_scale(Vec2::new(1., -1.)) * mat;
    }

    let p0 = mat.transform_point2(Vec2::ZERO);
    let p1 = mat.transform_point2(Vec2::ONE);
    let uv_bounds = [
        p0.x.min(p1.x),
        p0.y.min(p1.y),
        p0.x.max(p1.x),
        p0.y.max(p1.y),
    ];

    (mat, uv_bounds)
}

/// Binds `surface_tex` to texture unit 1 for the duration of `f`, then restores unit 1 to 0.
pub fn with_bound_alpha_mask<T>(
    frame: &mut GlesFrame<'_, '_>,
    surface_tex: Option<&GlesTexture>,
    f: impl FnOnce(&mut GlesFrame<'_, '_>) -> Result<T, GlesError>,
) -> Result<T, GlesError> {
    if let Some(tex) = surface_tex {
        let tex_id = tex.tex_id();
        frame.with_context(|gl| unsafe {
            gl.ActiveTexture(ffi::TEXTURE1);
            gl.BindTexture(ffi::TEXTURE_2D, tex_id);
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MIN_FILTER, ffi::LINEAR as i32);
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MAG_FILTER, ffi::LINEAR as i32);
            gl.TexParameteri(
                ffi::TEXTURE_2D,
                ffi::TEXTURE_WRAP_S,
                ffi::CLAMP_TO_EDGE as i32,
            );
            gl.TexParameteri(
                ffi::TEXTURE_2D,
                ffi::TEXTURE_WRAP_T,
                ffi::CLAMP_TO_EDGE as i32,
            );
            gl.ActiveTexture(ffi::TEXTURE0);
        })?;
    }

    let result = f(frame);

    if surface_tex.is_some() {
        let unbind_res = frame.with_context(|gl| unsafe {
            gl.ActiveTexture(ffi::TEXTURE1);
            gl.BindTexture(ffi::TEXTURE_2D, 0);
            gl.ActiveTexture(ffi::TEXTURE0);
        });
        if result.is_ok() {
            unbind_res?;
        }
    }

    result
}

fn render_params_for_tile(
    geometry: Rectangle<f64, Logical>,
    scale: f64,
    clip_to_geometry: bool,
    block_out: bool,
    blur_region: Option<Arc<Vec<Rectangle<i32, Logical>>>>,
    surface_geo: Rectangle<f64, Logical>,
    surface_anim_scale: Scale<f64>,
) -> Option<RenderParams> {
    // Effects not requested by the surface itself are drawn to match the geometry.
    let mut clip = true;

    let mut effect_geometry = geometry;
    let mut subregion = None;
    if let Some(rects) = blur_region {
        if rects.is_empty() {
            // Surface has a set, but empty blur region.
            return None;
        } else {
            // If the surface itself requests the effects, apply different defaults.
            clip = clip_to_geometry;

            // Use geometry-shaped blur for blocked-out windows to avoid unintentionally
            // leaking any surface shapes. We render those windows as geometry-shaped solid
            // rectangles anyway.
            if block_out {
                clip = true;
            } else {
                let mut surface_geo = surface_geo.upscale(surface_anim_scale);
                surface_geo.loc += geometry.loc;

                subregion = Some(TransformedRegion {
                    rects,
                    scale: surface_anim_scale,
                    offset: surface_geo.loc,
                });

                surface_geo = surface_geo
                    .to_physical_precise_round(scale)
                    .to_logical(scale);
                effect_geometry = surface_geo;
            }
        }
    }

    // This corner radius is reset to self.corner_radius in render().
    let clip = clip.then_some((geometry, CornerRadius::default()));

    Some(RenderParams {
        geometry: effect_geometry,
        subregion,
        clip,
        scale,
    })
}

/// Per-surface background effect stored in its data map.
struct SurfaceBackgroundEffect(Mutex<BackgroundEffect>);

impl SurfaceBackgroundEffect {
    fn get(states: &SurfaceData) -> &Self {
        states
            .data_map
            .get_or_insert(|| SurfaceBackgroundEffect(Mutex::new(BackgroundEffect::new())))
    }
}

pub fn damage_surface(states: &SurfaceData) {
    if let Some(effect) = states.data_map.get::<SurfaceBackgroundEffect>() {
        effect.0.lock().unwrap().damage();
    }
}

pub fn render_for_tile(
    ctx: RenderCtx<GlesRenderer>,
    ns: Option<usize>,
    geometry: Rectangle<f64, Logical>,
    scale: f64,
    clip_to_geometry: bool,
    surface: &WlSurface,
    surface_off: Point<f64, Logical>,
    surface_anim_scale: Scale<f64>,
    blur_config: niri_config::Blur,
    radius: CornerRadius,
    effect: niri_config::BackgroundEffect,
    should_block_out: bool,
    xray_pos: XrayPos,
    push: &mut dyn FnMut(BackgroundEffectElement),
) {
    with_states(surface, |states| {
        let background_effect = SurfaceBackgroundEffect::get(states);
        let mut background_effect = background_effect.0.lock().unwrap();

        let blur_region = get_cached_blur_region(states);
        let has_blur_region = blur_region.as_ref().is_some_and(|r| !r.is_empty());

        background_effect.update_config(blur_config);
        background_effect.update_render_elements(radius, effect, has_blur_region);

        if !background_effect.is_visible() {
            return;
        }

        let mut surface_geo_logical = surface_geo(states).unwrap_or_default().to_f64();
        surface_geo_logical.loc += surface_off;

        enum MaskResolution {
            None,
            SkipEffect,
            Mask(AlphaMask),
        }

        let mask_resolution = match background_effect.options.ignore_alpha {
            Some(threshold) if !should_block_out => {
                if threshold >= 1.0
                    || surface_geo_logical.size.w <= 0.
                    || surface_geo_logical.size.h <= 0.
                {
                    MaskResolution::SkipEffect
                } else {
                    let _ = import_surface(ctx.renderer, states);
                    let data = states.data_map.get::<RendererSurfaceStateUserData>();
                    data.map_or(MaskResolution::SkipEffect, |data| {
                        let data = data.lock().unwrap();
                        let Some(buffer) = data.buffer() else {
                            return MaskResolution::SkipEffect;
                        };

                        if let Ok(spb) = get_single_pixel_buffer(buffer) {
                            let alpha = spb.rgba32f()[3];
                            return if alpha <= threshold as f32 {
                                MaskResolution::SkipEffect
                            } else {
                                MaskResolution::None
                            };
                        }

                        if buffer_has_alpha(buffer) == Some(false) {
                            // Opaque buffers have effective alpha 1.0 everywhere (and their A
                            // channel in memory may be uninitialized/zero), so do not sample `.a`.
                            return MaskResolution::None;
                        }

                        let Some(texture) = data.texture(ctx.renderer.context_id()).cloned() else {
                            return MaskResolution::SkipEffect;
                        };

                        let is_external = if let Ok(dmabuf) = get_dmabuf(buffer) {
                            !ctx.renderer
                                .egl_context()
                                .dmabuf_render_formats()
                                .contains(&dmabuf.format())
                        } else {
                            texture.format().is_none()
                        };
                        if is_external {
                            static WARN: Once = Once::new();
                            WARN.call_once(|| {
                                warn!(
                                    "background-effect ignore-alpha is not supported for \
                                     external-only DMA-BUF/EGL surface textures"
                                );
                            });
                            return MaskResolution::None;
                        }

                        let (Some(view), Some(buffer_size)) = (data.view(), data.buffer_size())
                        else {
                            return MaskResolution::SkipEffect;
                        };
                        let tex_size = texture.size();
                        if tex_size.w <= 0 || tex_size.h <= 0 {
                            return MaskResolution::SkipEffect;
                        }

                        let (surface_to_tex, uv_bounds) = surface_uv_to_tex_uv(
                            view.src,
                            data.buffer_scale(),
                            data.buffer_transform(),
                            buffer_size,
                            tex_size,
                            texture.is_y_inverted(),
                        );

                        let mut mask_geo = surface_geo_logical.upscale(surface_anim_scale);
                        mask_geo.loc += geometry.loc;
                        // Align to physical pixels to match WaylandSurfaceRenderElement and
                        // effect_geometry, avoiding edge clipping at fractional scales.
                        mask_geo = mask_geo.to_physical_precise_round(scale).to_logical(scale);

                        MaskResolution::Mask(AlphaMask {
                            surface_tex: texture,
                            surface_geo: mask_geo,
                            surface_to_tex,
                            uv_bounds,
                            texel_size: [1.0 / tex_size.w as f32, 1.0 / tex_size.h as f32],
                            threshold: threshold as f32,
                        })
                    })
                }
            }
            _ => MaskResolution::None,
        };

        let alpha_mask = match mask_resolution {
            MaskResolution::None => None,
            MaskResolution::SkipEffect => return,
            MaskResolution::Mask(mask) => Some(mask),
        };

        let Some(params) = render_params_for_tile(
            geometry,
            scale,
            clip_to_geometry,
            should_block_out,
            blur_region,
            surface_geo_logical,
            surface_anim_scale,
        ) else {
            return;
        };

        let xray_pos = xray_pos.offset(params.geometry.loc - geometry.loc);
        background_effect.render(ctx, ns, params, xray_pos, alpha_mask, push);
    });
}

#[cfg(test)]
mod tests {
    use approx::assert_relative_eq;

    use super::*;

    fn assert_vec2_eq(actual: Vec2, expected: Vec2) {
        assert_relative_eq!(actual.x, expected.x, epsilon = 1e-5);
        assert_relative_eq!(actual.y, expected.y, epsilon = 1e-5);
    }

    #[test]
    fn surface_uv_to_tex_uv_all_transforms_and_y_invert() {
        // Non-square buffer so 90/270 rotations catch axis-swap bugs.
        let tex_size: Size<i32, Buffer> = Size::from((400, 200));

        // Expected buffer UV for surface corners (TL=(0,0), TR=(1,0), BL=(0,1), BR=(1,1))
        // matching Smithay's build_texture_mat.
        let cases: &[(Transform, [Vec2; 4])] = &[
            (
                Transform::Normal,
                [
                    Vec2::new(0., 0.),
                    Vec2::new(1., 0.),
                    Vec2::new(0., 1.),
                    Vec2::new(1., 1.),
                ],
            ),
            (
                Transform::_90,
                [
                    Vec2::new(0., 1.),
                    Vec2::new(0., 0.),
                    Vec2::new(1., 1.),
                    Vec2::new(1., 0.),
                ],
            ),
            (
                Transform::_180,
                [
                    Vec2::new(1., 1.),
                    Vec2::new(0., 1.),
                    Vec2::new(1., 0.),
                    Vec2::new(0., 0.),
                ],
            ),
            (
                Transform::_270,
                [
                    Vec2::new(1., 0.),
                    Vec2::new(1., 1.),
                    Vec2::new(0., 0.),
                    Vec2::new(0., 1.),
                ],
            ),
            (
                Transform::Flipped,
                [
                    Vec2::new(1., 0.),
                    Vec2::new(0., 0.),
                    Vec2::new(1., 1.),
                    Vec2::new(0., 1.),
                ],
            ),
            (
                Transform::Flipped90,
                [
                    Vec2::new(0., 0.),
                    Vec2::new(0., 1.),
                    Vec2::new(1., 0.),
                    Vec2::new(1., 1.),
                ],
            ),
            (
                Transform::Flipped180,
                [
                    Vec2::new(0., 1.),
                    Vec2::new(1., 1.),
                    Vec2::new(0., 0.),
                    Vec2::new(1., 0.),
                ],
            ),
            (
                Transform::Flipped270,
                [
                    Vec2::new(1., 1.),
                    Vec2::new(1., 0.),
                    Vec2::new(0., 1.),
                    Vec2::new(0., 0.),
                ],
            ),
        ];

        let corners = [
            Vec2::new(0., 0.),
            Vec2::new(1., 0.),
            Vec2::new(0., 1.),
            Vec2::new(1., 1.),
        ];

        for &(transform, expected) in cases {
            let buffer_scale = 2;
            let buffer_size = tex_size.to_logical(buffer_scale, transform);
            let view_src = Rectangle::from_size(buffer_size.to_f64());

            for y_inverted in [false, true] {
                let (mat, uv_bounds) = surface_uv_to_tex_uv(
                    view_src,
                    buffer_scale,
                    transform,
                    buffer_size,
                    tex_size,
                    y_inverted,
                );

                assert_relative_eq!(uv_bounds[0], 0.0, epsilon = 1e-5);
                assert_relative_eq!(uv_bounds[1], 0.0, epsilon = 1e-5);
                assert_relative_eq!(uv_bounds[2], 1.0, epsilon = 1e-5);
                assert_relative_eq!(uv_bounds[3], 1.0, epsilon = 1e-5);

                for (corner, exp) in corners.iter().zip(expected.iter()) {
                    let exp = if y_inverted {
                        Vec2::new(exp.x, 1.0 - exp.y)
                    } else {
                        *exp
                    };
                    assert_vec2_eq(mat.transform_point2(*corner), exp);
                }
            }
        }
    }

    #[test]
    fn surface_uv_to_tex_uv_viewporter_crop_and_y_invert() {
        // 400x200 buffer at buffer_scale=2 -> 200x100 logical buffer size.
        // Viewport crops [20, 10, 100, 50] logical -> [40, 20, 200, 100] buffer pixels
        // -> UV x in [0.1, 0.6], y in [0.1, 0.6].
        let tex_size: Size<i32, Buffer> = Size::from((400, 200));
        let buffer_size = tex_size.to_logical(2, Transform::Normal);
        let view_src = Rectangle::new(Point::new(20., 10.), Size::new(100., 50.));

        let (mat, bounds) =
            surface_uv_to_tex_uv(view_src, 2, Transform::Normal, buffer_size, tex_size, false);
        assert_relative_eq!(bounds[0], 0.1, epsilon = 1e-5);
        assert_relative_eq!(bounds[1], 0.1, epsilon = 1e-5);
        assert_relative_eq!(bounds[2], 0.6, epsilon = 1e-5);
        assert_relative_eq!(bounds[3], 0.6, epsilon = 1e-5);
        assert_vec2_eq(mat.transform_point2(Vec2::new(0., 0.)), Vec2::new(0.1, 0.1));
        assert_vec2_eq(mat.transform_point2(Vec2::new(1., 1.)), Vec2::new(0.6, 0.6));
        assert_vec2_eq(
            mat.transform_point2(Vec2::new(0.5, 0.5)),
            Vec2::new(0.35, 0.35),
        );

        // With y_inverted: y in [1 - 0.6, 1 - 0.1] = [0.4, 0.9], TL maps to (0.1, 0.9).
        let (mat_inv, bounds_inv) =
            surface_uv_to_tex_uv(view_src, 2, Transform::Normal, buffer_size, tex_size, true);
        assert_relative_eq!(bounds_inv[0], 0.1, epsilon = 1e-5);
        assert_relative_eq!(bounds_inv[1], 0.4, epsilon = 1e-5);
        assert_relative_eq!(bounds_inv[2], 0.6, epsilon = 1e-5);
        assert_relative_eq!(bounds_inv[3], 0.9, epsilon = 1e-5);
        assert_vec2_eq(
            mat_inv.transform_point2(Vec2::new(0., 0.)),
            Vec2::new(0.1, 0.9),
        );
        assert_vec2_eq(
            mat_inv.transform_point2(Vec2::new(1., 1.)),
            Vec2::new(0.6, 0.4),
        );
    }

    #[test]
    fn fractional_scale_mask_geo_does_not_clip_rightmost_pixel() {
        // At scale=1.5, a 101-logical-px surface renders across round(101 * 1.5) = 152 physical px.
        // Without physical rounding of mask_geo, the rightmost physical pixel center (151.5 px =
        // 101.0 logical) lands right at u = 1.0 and can exceed 1.0 due to float precision.
        let scale = 1.5;
        let surface_geo_logical = Rectangle::new(Point::new(0., 0.), Size::new(101., 51.));
        let mask_geo = surface_geo_logical
            .to_physical_precise_round(scale)
            .to_logical(scale);

        let phys = surface_geo_logical.to_physical_precise_round(scale);
        assert_eq!(phys.size, Size::from((152, 77)));

        // Rightmost and bottommost physical pixel centers in logical space:
        let last_x = (phys.size.w as f64 - 0.5) / scale;
        let last_y = (phys.size.h as f64 - 0.5) / scale;

        let u = (last_x - mask_geo.loc.x) / mask_geo.size.w;
        let v = (last_y - mask_geo.loc.y) / mask_geo.size.h;
        assert!(u > 0.0 && u < 1.0, "expected u strictly in (0, 1), got {u}");
        assert!(v > 0.0 && v < 1.0, "expected v strictly in (0, 1), got {v}");
        assert_relative_eq!(u, 151.5 / 152.0, epsilon = 1e-6);
        assert_relative_eq!(v, 76.5 / 77.0, epsilon = 1e-6);
    }

    #[test]
    fn render_params_for_tile_respects_blur_region_and_block_out() {
        let geometry = Rectangle::new(Point::new(10., 20.), Size::new(200., 100.));
        let surface_geo = Rectangle::new(Point::new(-5., -5.), Size::new(210., 110.));
        let anim_scale = Scale::from(1.0);

        // No blur region -> clip to geometry, no subregion.
        let params =
            render_params_for_tile(geometry, 1.5, false, false, None, surface_geo, anim_scale)
                .unwrap();
        assert_eq!(params.geometry, geometry);
        assert!(params.subregion.is_none());
        assert!(params.clip.is_some());

        // Empty blur region -> skip rendering.
        let empty = Some(Arc::new(Vec::new()));
        assert!(render_params_for_tile(
            geometry,
            1.5,
            false,
            false,
            empty,
            surface_geo,
            anim_scale
        )
        .is_none());

        // Non-empty blur region -> preserved verbatim as subregion, not expanded.
        let rects = Arc::new(vec![Rectangle::new(Point::new(10, 10), Size::new(50, 40))]);
        let params = render_params_for_tile(
            geometry,
            1.0,
            false,
            false,
            Some(rects.clone()),
            surface_geo,
            anim_scale,
        )
        .unwrap();
        assert_eq!(
            params.geometry,
            Rectangle::new(Point::new(5., 15.), Size::new(210., 110.))
        );
        assert!(params.clip.is_none());
        let sub = params.subregion.unwrap();
        assert_eq!(&*sub.rects, &*rects);
        assert_eq!(sub.offset, Point::new(5., 15.));

        // Blocked-out surface -> geometry-shaped clip, no subregion leak.
        let params = render_params_for_tile(
            geometry,
            1.0,
            false,
            true,
            Some(rects),
            surface_geo,
            anim_scale,
        )
        .unwrap();
        assert_eq!(params.geometry, geometry);
        assert!(params.subregion.is_none());
        assert!(params.clip.is_some());
    }
}
