use niri_config::utils::MergeWith as _;
use niri_config::{
    Screenshot, ScreenshotBackground, ScreenshotPadding, WindowCapture, WindowScreenshotRule,
};

use super::*;
use crate::layout::LayoutElementRenderElement;
use crate::render_helpers::shadow::ShadowRenderElement;

impl Niri {
    fn render_desktop_background<R: NiriRenderer>(
        &self,
        mut ctx: RenderCtx<R>,
        output: &Output,
        mapped: &Mapped,
        push: &mut dyn FnMut(OutputRenderElements<R>),
    ) {
        let layer_map = layer_map_for_output(output);
        self.render_layer_normal(
            ctx.r(),
            None,
            &layer_map,
            Layer::Background,
            XrayPos::default(),
            false,
            &mut |elem| push(elem.into()),
        );

        let ws = self
            .layout
            .workspaces()
            .find_map(|(_, _, ws)| ws.windows().any(|w| w.id() == mapped.id()).then_some(ws))
            .or_else(|| {
                self.layout
                    .monitors()
                    .find(|m| m.output() == output)
                    .and_then(|mon| mon.workspaces_with_render_geo().next().map(|(ws, _)| ws))
            });

        if let Some(ws) = ws {
            push(ws.render_background().into());
        }

        self.render_layer_normal(
            ctx.r(),
            None,
            &layer_map,
            Layer::Background,
            XrayPos::default(),
            true,
            &mut |elem| push(elem.into()),
        );

        let state = self.output_state.get(output).unwrap();
        let backdrop = SolidColorRenderElement::from_buffer(
            &state.backdrop_buffer,
            Point::new(0., 0.),
            1.,
            Kind::Unspecified,
        );
        push(backdrop.into());
    }

    fn render_screenshot_shadow(
        &self,
        renderer: &mut GlesRenderer,
        mapped: &Mapped,
        win_loc: Point<f64, Logical>,
        style: Screenshot,
        push: &mut dyn FnMut(ShadowRenderElement),
    ) {
        if !style.include_shadows {
            return;
        }
        let Some(tile) = self.layout.find_tile_for_window(&mapped.window) else {
            return;
        };
        let draw_behind_window = match style.window_background {
            ScreenshotBackground::Transparent => false,
            ScreenshotBackground::Color(color) => color.a > 0.,
            ScreenshotBackground::Desktop => true,
        };
        let is_active = self.layout.window_has_active_decorations(&mapped.window);
        tile.render_shadow(renderer, win_loc, is_active, draw_behind_window, push);
    }

    pub(crate) fn screenshot_window(
        &self,
        renderer: &mut GlesRenderer,
        output: &Output,
        mapped: &Mapped,
        capture: WindowCapture,
    ) -> anyhow::Result<Option<ScreenshotWrite>> {
        let (size, pixels) = self.render_window_screenshot(
            renderer,
            output,
            mapped,
            capture.show_pointer,
            capture.style,
        )?;
        self.save_screenshot(size, pixels, capture.write_to_disk, capture.path)
            .context("error saving screenshot")
    }

    pub(crate) fn render_window_screenshot(
        &self,
        renderer: &mut GlesRenderer,
        output: &Output,
        mapped: &Mapped,
        show_pointer: bool,
        options: WindowScreenshotRule,
    ) -> anyhow::Result<(Size<i32, Physical>, Vec<u8>)> {
        let target = RenderTarget::ScreenCapture;
        if target.should_hide(mapped.rules().block_out_from) {
            bail!("window is hidden from screen capture");
        }

        let _span = tracy_client::span!("Niri::render_window_screenshot");

        // An interactive move may still refer to an output that was unplugged.
        ensure!(
            self.output_exists(output),
            "cannot capture a window on a disconnected output"
        );

        let mut resolved = self.config.borrow().screenshot;
        resolved.merge_with(&mapped.rules().screenshot);
        resolved.merge_with(&options);

        let scale = Scale::from(output.current_scale().fractional_scale());
        let alpha =
            if mapped.sizing_mode().is_fullscreen() || mapped.is_ignoring_opacity_window_rule() {
                1.
            } else {
                mapped.rules().opacity.unwrap_or(1.).clamp(0., 1.)
            };

        // The pointer must not expand the capture bounds.
        let mut pointer_elements: Vec<WindowScreenshotRenderElement> = Vec::new();
        if show_pointer {
            if let Some((_, win_pos)) = self.pointer_pos_for_window_cast(mapped) {
                // Pointer coordinates are relative to the output.
                let pos = win_pos.to_physical_precise_round(scale).upscale(-1);
                self.render_pointer(renderer, output, &mut |elem| {
                    let elem = RelocateRenderElement::from_element(elem, pos, Relocate::Relative);
                    pointer_elements.push(elem.into());
                });
            }
        }

        let mut ctx = RenderCtx {
            renderer,
            target,
            xray: None,
        };
        let win_geo = mapped.window.geometry();
        let win_size = win_geo.size.to_f64();
        let win_loc = win_geo.loc.to_f64();
        let win_geo_phys = Rectangle::new(win_loc, win_size).to_physical_precise_round(scale);

        let mut window_elements: Vec<WindowScreenshotRenderElement> = Vec::new();
        mapped.render_popups(
            ctx.r(),
            win_loc,
            scale,
            alpha,
            XrayPos::default(),
            &mut |elem| window_elements.push(elem.into()),
        );
        mapped.render_normal(ctx.r(), win_loc, scale, alpha, &mut |elem| {
            if resolved.include_shadows {
                window_elements.push(elem.into());
            } else if let Some(elem) = CropRenderElement::from_element(elem, scale, win_geo_phys) {
                window_elements.push(elem.into());
            }
        });

        let mut backdrop = Vec::new();
        self.render_screenshot_shadow(ctx.renderer, mapped, win_loc, resolved, &mut |elem| {
            backdrop.push(elem.into());
        });
        let base_geo = encompassing_geo(scale, window_elements.iter().chain(backdrop.iter()));
        let canvas = screenshot_canvas(base_geo, resolved.padding, scale)?;
        let padding = if resolved.padding_background == ScreenshotBackground::Transparent {
            Vec::new()
        } else {
            canvas.subtract_rects([win_geo_phys])
        };

        let mut desktop = Vec::new();
        if resolved.window_background == ScreenshotBackground::Desktop
            || (!padding.is_empty() && resolved.padding_background == ScreenshotBackground::Desktop)
        {
            let pos = self
                .layout
                .window_pos_in_wallpaper(output, &mapped.window)
                .context("cannot locate the window in its desktop wallpaper")?;
            let shift = win_geo_phys.loc - pos.to_physical_precise_round(scale);
            self.render_desktop_background(ctx.r(), output, mapped, &mut |elem| {
                desktop.push(RelocateRenderElement::from_element(
                    elem,
                    shift,
                    Relocate::Relative,
                ));
            });
        }
        if resolved.window_background == ScreenshotBackground::Desktop {
            mapped.render_screenshot_background_effect(ctx.r(), scale.x, &mut |elem| {
                window_elements.push(LayoutElementRenderElement::from(elem).into());
            });
        }
        push_background(
            &mut window_elements,
            resolved.window_background,
            win_geo_phys,
            scale,
            &desktop,
        );
        for rect in padding {
            push_background(
                &mut backdrop,
                resolved.padding_background,
                rect,
                scale,
                &desktop,
            );
        }

        let mut elements = pointer_elements;
        elements.extend(window_elements);
        elements.extend(backdrop);

        let elements = elements.iter().rev().map(|elem| {
            RelocateRenderElement::from_element(elem, canvas.loc.upscale(-1), Relocate::Relative)
        });
        let pixels = render_to_vec(
            ctx.renderer,
            canvas.size,
            scale,
            Transform::Normal,
            Fourcc::Abgr8888,
            elements,
        )?;
        Ok((canvas.size, pixels))
    }
}

fn check_capture_size(size: Size<i32, Physical>) -> anyhow::Result<()> {
    // Limit both the final RGBA readback and intermediate textures.
    ensure!(
        i64::from(size.w) * i64::from(size.h) <= 64 * 1024 * 1024,
        "window screenshot exceeds 64 megapixels"
    );
    Ok(())
}

fn screenshot_canvas(
    base_geo: Rectangle<i32, Physical>,
    pad: ScreenshotPadding,
    scale: Scale<f64>,
) -> anyhow::Result<Rectangle<i32, Physical>> {
    let pad_l = (pad.left.max(0.0) * scale.x).round() as i32;
    let pad_r = (pad.right.max(0.0) * scale.x).round() as i32;
    let pad_t = (pad.top.max(0.0) * scale.y).round() as i32;
    let pad_b = (pad.bottom.max(0.0) * scale.y).round() as i32;

    let padded = |size: i32, before, after| {
        size.checked_add(before)
            .and_then(|n| n.checked_add(after))
            .context("screenshot dimensions overflow")
    };
    let canvas_size = Size::new(
        padded(base_geo.size.w, pad_l, pad_r)?,
        padded(base_geo.size.h, pad_t, pad_b)?,
    );
    check_capture_size(canvas_size)?;
    let canvas_loc = Point::new(
        base_geo
            .loc
            .x
            .checked_sub(pad_l)
            .context("screenshot x offset overflow")?,
        base_geo
            .loc
            .y
            .checked_sub(pad_t)
            .context("screenshot y offset overflow")?,
    );
    Ok(Rectangle::new(canvas_loc, canvas_size))
}

type DesktopElement = RelocateRenderElement<OutputRenderElements<GlesRenderer>>;

fn push_background<'a>(
    elements: &mut Vec<WindowScreenshotRenderElement<'a>>,
    background: ScreenshotBackground,
    rect: Rectangle<i32, Physical>,
    scale: Scale<f64>,
    desktop: &'a [DesktopElement],
) {
    match background {
        ScreenshotBackground::Transparent => (),
        ScreenshotBackground::Color(color) => {
            let rect = rect.to_f64().to_logical(scale);
            let buffer = SolidColorBuffer::new(rect.size, color);
            elements.push(
                SolidColorRenderElement::from_buffer(&buffer, rect.loc, 1., Kind::Unspecified)
                    .into(),
            );
        }
        ScreenshotBackground::Desktop => elements.extend(desktop.iter().filter_map(|elem| {
            CropRenderElement::from_element(elem, scale, rect)
                .map(WindowScreenshotRenderElement::from)
        })),
    }
}

smithay::backend::renderer::element::render_elements! {
    WindowScreenshotRenderElement<='a, GlesRenderer>;
    Layout = LayoutElementRenderElement<GlesRenderer>,
    ClippedWindow = CropRenderElement<LayoutElementRenderElement<GlesRenderer>>,
    Pointer = RelocateRenderElement<PointerRenderElements<GlesRenderer>>,
    Shadow = ShadowRenderElement,
    SolidColor = SolidColorRenderElement,
    Desktop = CropRenderElement<&'a DesktopElement>,
}
