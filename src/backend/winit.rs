use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::mem;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use anyhow::Context as _;
use niri_config::{Config, OutputName};
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::drm::DrmNode;
use smithay::backend::egl::EGLDevice;
use smithay::backend::input::InputTime;
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::{Color32F, DebugFlags, ImportDma, ImportEgl, Renderer};
use smithay::backend::winit::{self, WinitEvent, WinitGraphicsBackend};
use smithay::input::keyboard::KeyboardSource;
use smithay::output::{Mode, Output, PhysicalProperties, Subpixel};
use smithay::reexports::calloop::LoopHandle;
use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback;
use smithay::reexports::winit::dpi::LogicalSize;
use smithay::reexports::winit::platform::wayland::WindowAttributesWayland;
use smithay::reexports::winit::window::WindowAttributes;
use smithay::wayland::dmabuf::{DmabufFeedbackBuilder, DmabufGlobal};
use smithay::wayland::presentation::Refresh;

use super::{IpcOutputMap, OutputId, RenderResult};
use crate::niri::{Niri, OutputRenderElements, RedrawState, State};
use crate::render_helpers::debug::draw_damage;
use crate::render_helpers::{resources, shaders, RenderCtx, RenderTarget};
use crate::utils::{get_monotonic_time, logical_output, WinitScale};

pub struct Winit {
    config: Rc<RefCell<Config>>,
    output: Output,
    backend: WinitGraphicsBackend<GlesRenderer>,
    damage_tracker: OutputDamageTracker,
    render_node: Option<DrmNode>,
    dmabuf_global: Option<DmabufGlobal>,
    #[cfg(feature = "xdp-gnome-screencast")]
    gbm_device: Option<smithay::backend::allocator::gbm::GbmDevice<smithay::utils::DeviceFd>>,
    ipc_outputs: Arc<Mutex<IpcOutputMap>>,
}

impl Winit {
    pub fn new(
        config: Rc<RefCell<Config>>,
        event_loop: LoopHandle<State>,
    ) -> Result<Self, winit::Error> {
        let _span = tracy_client::span!("Winit::new");

        let builder = WindowAttributes::default()
            .with_surface_size(LogicalSize::new(1280.0, 800.0))
            // .with_resizable(false)
            .with_title("niri")
            .with_platform_attributes(Box::new(
                WindowAttributesWayland::default().with_name("niri", ""),
            ));
        let (backend, winit) = winit::init_from_attributes(builder)?;

        // unless debug option is set, we dont show cursor in nested mode
        if !config.borrow().debug.nested_show_host_cursor {
            backend.window().set_cursor_visible(false);
        }

        let output = Output::new(
            "winit".to_string(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "Smithay".into(),
                model: "Winit".into(),
                serial_number: "Unknown".into(),
            },
        );

        let mode = Mode {
            size: backend.window_size(),
            refresh: 60_000,
        };
        output.change_current_state(Some(mode), None, None, None);
        output.set_preferred(mode);

        output.user_data().insert_if_missing(|| OutputName {
            connector: "winit".to_string(),
            make: Some("Smithay".to_string()),
            model: Some("Winit".to_string()),
            serial: None,
        });

        output
            .user_data()
            .insert_if_missing(|| WinitScale(Cell::new(backend.scale_factor())));

        let physical_properties = output.physical_properties();
        let ipc_outputs = Arc::new(Mutex::new(HashMap::from([(
            OutputId::next(),
            niri_ipc::Output {
                name: output.name(),
                make: physical_properties.make,
                model: physical_properties.model,
                serial: None,
                physical_size: None,
                modes: vec![niri_ipc::Mode {
                    width: backend.window_size().w.clamp(0, u16::MAX as i32) as u16,
                    height: backend.window_size().h.clamp(0, u16::MAX as i32) as u16,
                    refresh_rate: 60_000,
                    is_preferred: true,
                }],
                current_mode: Some(0),
                is_custom_mode: true,
                vrr_supported: false,
                vrr_enabled: false,
                logical: Some(logical_output(&output)),
                max_bpc: None,
            },
        )])));

        let damage_tracker = OutputDamageTracker::from_output(&output);

        event_loop
            .insert_source(winit, move |event, _, state| match event {
                WinitEvent::Resized { size, scale_factor } => {
                    let winit = state.backend.winit();
                    let output = winit.output.clone();
                    output.change_current_state(
                        Some(Mode {
                            size,
                            refresh: 60_000,
                        }),
                        None,
                        None,
                        None,
                    );

                    {
                        let scale = output.user_data().get_or_insert(WinitScale::default);
                        scale.0.set(scale_factor);
                    }

                    {
                        let mut ipc_outputs = winit.ipc_outputs.lock().unwrap();
                        let output = ipc_outputs.values_mut().next().unwrap();
                        let mode = &mut output.modes[0];
                        mode.width = size.w.clamp(0, u16::MAX as i32) as u16;
                        mode.height = size.h.clamp(0, u16::MAX as i32) as u16;
                        state.niri.ipc_outputs_changed = true;
                    }

                    state.reload_output_config();

                    // reload_output_config() will call output_resized() for scale changes,
                    // but not for size-only changes. Even if this is the second call, it's fine.
                    state.niri.output_resized(&output);
                }
                WinitEvent::Input(event) => state.process_input_event(event),
                WinitEvent::Focus(false) => {
                    // Lost focus. Reset key pressed (like alt or windows key)
                    state.release_held_inputs(InputTime::now());

                    if let Some(keyboard) = state.niri.seat.get_keyboard() {
                        keyboard.release_source(state, KeyboardSource::MAIN);
                    }
                }
                WinitEvent::Focus(true) => (),
                WinitEvent::Redraw => {
                    state.niri.queue_redraw(&state.backend.winit().output);

                    // See if we need to submit a frame with the new size if the rendering
                    // is otherwise paused,to keep the niri window from looking broken when resizing
                    // while the monitors are "powered off".
                    if !state.niri.monitors_active {
                        state.backend.set_monitors_active(false);
                    }
                }
                WinitEvent::CloseRequested => state.niri.stop_signal.stop(),
            })
            .unwrap();

        Ok(Self {
            config,
            output,
            backend,
            damage_tracker,
            render_node: None,
            dmabuf_global: None,
            #[cfg(feature = "xdp-gnome-screencast")]
            gbm_device: None,
            ipc_outputs,
        })
    }

    pub fn init(&mut self, niri: &mut Niri) {
        let renderer = self.backend.renderer();
        if let Err(err) = renderer.bind_wl_display(&niri.display_handle) {
            // wl_drm is on its way out so this is expected on most modern distros.
            trace!("error binding legacy EGL to wl_display: {err}");
        } else {
            debug!("bound legacy EGL to wl_display");
        }

        resources::init(renderer);
        shaders::init(renderer);

        let config = self.config.borrow();
        if let Some(src) = config.animations.window_resize.custom_shader.as_deref() {
            shaders::set_custom_resize_program(renderer, Some(src));
        }
        if let Some(src) = config.animations.window_close.custom_shader.as_deref() {
            shaders::set_custom_close_program(renderer, Some(src));
        }
        if let Some(src) = config.animations.window_open.custom_shader.as_deref() {
            shaders::set_custom_open_program(renderer, Some(src));
        }
        if let Some(src) = config.animations.screen_transition.custom_shader.as_deref() {
            shaders::set_custom_screen_transition_program(renderer, Some(src));
        }
        drop(config);

        niri.update_shaders();

        // Winit creates a single EGL display, so its render node cannot change.
        self.render_node = match self.fetch_render_node() {
            Ok(node) => {
                if let Some(path) = node.dev_path() {
                    debug!("using as the render node: {path:?}");
                } else {
                    debug!("using as the render node: {node}");
                }

                Some(node)
            }
            Err(err) => {
                debug!("failed querying render node: {err:?}");
                None
            }
        };

        self.create_dmabuf_global(niri);

        #[cfg(feature = "xdp-gnome-screencast")]
        if let Err(err) = self.create_gbm_device() {
            debug!("couldn't create GBM device for screencasting: {err:?}");
        };

        niri.add_output(self.output.clone(), None, false);
    }

    fn fetch_render_node(&mut self) -> anyhow::Result<DrmNode> {
        let display = self.backend.renderer().egl_context().display();
        EGLDevice::device_for_display(display)
            .context("error getting EGL device")?
            .try_get_render_node()
            .context("error getting EGL device render node")?
            .context("failed to query EGL device render node")
    }

    pub fn create_dmabuf_global(&mut self, niri: &mut Niri) {
        let renderer = self.backend.renderer();

        let default_feedback = || {
            let node = self
                .render_node
                .as_ref()
                .context("no render node available")?;
            let primary_formats = renderer.dmabuf_formats();
            DmabufFeedbackBuilder::new(node.dev_id(), primary_formats)
                .build()
                .context("error building dmabuf feedback")
        };

        // Fallback to dmabuf v3 if we failed to build feedback.
        let dmabuf_global = match default_feedback() {
            Ok(feedback) => niri
                .dmabuf_state
                .create_global_with_default_feedback::<State>(&niri.display_handle, &feedback),
            Err(err) => {
                debug!("failed building default dmabuf feedback, falling back to v3: {err:?}");
                let primary_formats = renderer.dmabuf_formats();
                niri.dmabuf_state
                    .create_global::<State>(&niri.display_handle, primary_formats)
            }
        };
        assert!(self.dmabuf_global.replace(dmabuf_global).is_none());
    }

    #[cfg(feature = "xdp-gnome-screencast")]
    fn create_gbm_device(&mut self) -> anyhow::Result<()> {
        use std::os::fd::OwnedFd;

        use smithay::backend::allocator::gbm::GbmDevice;
        use smithay::utils::DeviceFd;

        let node = self
            .render_node
            .as_ref()
            .context("no render node available")?;
        let path = node.dev_path().context("render node has no device path")?;
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .open(path)
            .context("error opening render node")?;

        let gbm_device = GbmDevice::new(DeviceFd::from(OwnedFd::from(file)))
            .context("error creating GBM device")?;

        self.gbm_device = Some(gbm_device);
        Ok(())
    }

    #[cfg(feature = "xdp-gnome-screencast")]
    pub fn gbm_device(
        &self,
    ) -> Option<smithay::backend::allocator::gbm::GbmDevice<smithay::utils::DeviceFd>> {
        self.gbm_device.clone()
    }

    pub fn seat_name(&self) -> String {
        "winit".to_owned()
    }

    pub fn with_primary_renderer<T>(
        &mut self,
        f: impl FnOnce(&mut GlesRenderer) -> T,
    ) -> Option<T> {
        Some(f(self.backend.renderer()))
    }

    pub fn primary_render_node(&mut self) -> Option<DrmNode> {
        self.render_node
    }

    pub fn render(&mut self, niri: &mut Niri, output: &Output) -> RenderResult {
        let _span = tracy_client::span!("Winit::render");

        // Render the elements.
        let ctx = RenderCtx {
            renderer: self.backend.renderer(),
            target: RenderTarget::Output,
            xray: None,
        };
        let mut elements = niri.render_to_vec(ctx, output, true);

        // Visualize the damage, if enabled.
        if niri.debug_draw_damage {
            let output_state = niri.output_state.get_mut(output).unwrap();
            draw_damage(&mut output_state.debug_damage_tracker, &mut elements);
        }

        // Hand them over to winit.
        let res = {
            let (renderer, mut framebuffer) = self.backend.bind().unwrap();
            // FIXME: currently impossible to call due to a mutable borrow.
            //
            // let age = self.backend.buffer_age().unwrap();
            let age = 0;
            self.damage_tracker
                .render_output(renderer, &mut framebuffer, age, &elements, Color32F::BLACK)
                .unwrap()
        };

        niri.update_primary_scanout_output(output, &res.states);

        if let Some(damage) = res.damage {
            if self
                .config
                .borrow()
                .debug
                .wait_for_frame_completion_before_queueing
            {
                let _span = tracy_client::span!("wait for completion");
                if let Err(err) = res.sync.wait() {
                    warn!("error waiting for frame completion: {err:?}");
                }
            }

            self.backend.submit(Some(damage)).unwrap();

            let mut presentation_feedbacks = niri.take_presentation_feedbacks(output, &res.states);
            presentation_feedbacks.presented::<_, smithay::utils::Monotonic>(
                get_monotonic_time(),
                Refresh::Unknown,
                0,
                wp_presentation_feedback::Kind::empty(),
            );

            let output_state = niri.output_state.get_mut(output).unwrap();
            match mem::replace(&mut output_state.redraw_state, RedrawState::Idle) {
                RedrawState::Idle => unreachable!(),
                RedrawState::Queued => (),
                RedrawState::WaitingForVBlank { .. } => unreachable!(),
                RedrawState::WaitingForEstimatedVBlank(_) => unreachable!(),
                RedrawState::WaitingForEstimatedVBlankAndQueued(token) => {
                    niri.event_loop.remove(token);
                }
            }

            output_state.frame_callback_sequence =
                output_state.frame_callback_sequence.wrapping_add(1);

            // FIXME: this should wait until a frame callback from the host compositor, but it
            // redraws right away instead.
            if output_state.unfinished_animations_remain {
                self.backend.window().request_redraw();
            }

            RenderResult::Submitted
        } else {
            RenderResult::NoDamage
        }
    }

    pub fn toggle_debug_tint(&mut self) {
        let renderer = self.backend.renderer();
        renderer.set_debug_flags(renderer.debug_flags() ^ DebugFlags::TINT);
    }

    pub fn set_monitors_active(&mut self, active: bool) {
        if active {
            // Nothing special needed.
            return;
        }

        // Simulate monitors powering off by cleaing the display to black.
        let res = {
            let (renderer, mut framebuffer) = self.backend.bind().unwrap();
            self.damage_tracker
                .render_output::<OutputRenderElements<_>, _>(
                    renderer,
                    &mut framebuffer,
                    0,
                    &[],
                    Color32F::BLACK,
                )
                .unwrap()
        };

        if let Some(damage) = res.damage {
            if let Err(err) = self.backend.submit(Some(damage)) {
                warn!("error submitting cleared frame: {err:?}");
            }
        }
    }

    pub fn import_dmabuf(&mut self, dmabuf: &Dmabuf) -> bool {
        match self.backend.renderer().import_dmabuf(dmabuf, None) {
            Ok(_texture) => true,
            Err(err) => {
                debug!("error importing dmabuf: {err:?}");
                false
            }
        }
    }

    pub fn cleanup_texture_cache(&mut self) {
        if let Err(err) = self.backend.renderer().cleanup_texture_cache() {
            warn!("error cleaning up renderer cache: {err:?}");
        }
    }

    pub fn ipc_outputs(&self) -> Arc<Mutex<IpcOutputMap>> {
        self.ipc_outputs.clone()
    }

    pub fn set_cursor_visible(&self, visible: bool) {
        self.backend.window().set_cursor_visible(visible);
    }
}
