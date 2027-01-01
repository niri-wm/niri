use std::collections::HashMap;
use std::io;
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context as _;
use niri_config::OutputName;
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::allocator::format::FormatSet;
#[cfg(feature = "xdp-gnome-screencast")]
use smithay::backend::allocator::gbm::GbmDevice;
use smithay::backend::allocator::Buffer;
use smithay::backend::drm::DrmNode;
use smithay::backend::egl::native::EGLSurfacelessDisplay;
use smithay::backend::egl::{EGLContext, EGLDevice, EGLDisplay};
use smithay::backend::libinput::LibinputInputBackend;
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::{ImportDma, ImportEgl, Renderer as _};
use smithay::output::{Mode, Output, PhysicalProperties, Subpixel};
use smithay::reexports::calloop::LoopHandle;
use smithay::reexports::input;
use smithay::reexports::input::Libinput;
#[cfg(feature = "xdp-gnome-screencast")]
use smithay::utils::DeviceFd;
use smithay::utils::Size;
use smithay::wayland::dmabuf::{DmabufFeedbackBuilder, DmabufGlobal};

use super::{virtual_output, IpcOutputMap, OutputId, RenderResult, VirtualOutputMarker};
use crate::niri::{Niri, State};
use crate::render_helpers::{resources, shaders};
use crate::utils::logical_output;

pub struct Headless {
    init_runtime: bool,
    renderer: Option<GlesRenderer>,
    dmabuf_global: Option<DmabufGlobal>,
    render_node: Option<DrmNode>,
    #[cfg(feature = "xdp-gnome-screencast")]
    gbm: Option<GbmDevice<DeviceFd>>,
    ipc_outputs: Arc<Mutex<IpcOutputMap>>,
    udev_seat: String,
    output_counter: u32,
    outputs: HashMap<String, (Output, OutputId)>,
}

impl Headless {
    pub fn new() -> Self {
        Self {
            init_runtime: false,
            renderer: None,
            dmabuf_global: None,
            render_node: None,
            #[cfg(feature = "xdp-gnome-screencast")]
            gbm: None,
            ipc_outputs: Default::default(),
            udev_seat: "headless".to_owned(),
            output_counter: 0,
            outputs: HashMap::new(),
        }
    }

    pub fn new_with_runtime(event_loop: LoopHandle<'static, State>) -> Self {
        let udev_seat = std::env::var("XDG_SEAT").unwrap_or_else(|_| "seat0".to_owned());
        init_headless_libinput(event_loop, &udev_seat);

        Self {
            init_runtime: true,
            renderer: None,
            dmabuf_global: None,
            render_node: None,
            #[cfg(feature = "xdp-gnome-screencast")]
            gbm: None,
            ipc_outputs: Default::default(),
            udev_seat,
            output_counter: 0,
            outputs: HashMap::new(),
        }
    }

    #[cfg(feature = "xdp-gnome-screencast")]
    pub fn gbm_device(&self) -> Option<GbmDevice<DeviceFd>> {
        self.gbm.clone()
    }

    pub fn init(&mut self, niri: &mut Niri) {
        if !self.init_runtime {
            return;
        }

        if let Err(err) = self.add_renderer() {
            warn!("failed to create headless renderer: {err:?}");
        } else if let Some(renderer) = self.renderer.as_mut() {
            if let Err(err) = renderer.bind_wl_display(&niri.display_handle) {
                warn!("error binding renderer wl_display: {err:?}");
            }

            let config = niri.config.borrow();
            if let Some(src) = config.animations.window_resize.custom_shader.as_deref() {
                shaders::set_custom_resize_program(renderer, Some(src));
            }
            if let Some(src) = config.animations.window_close.custom_shader.as_deref() {
                shaders::set_custom_close_program(renderer, Some(src));
            }
            if let Some(src) = config.animations.window_open.custom_shader.as_deref() {
                shaders::set_custom_open_program(renderer, Some(src));
            }
            drop(config);

            niri.update_shaders();

            if self.dmabuf_global.is_none() {
                let render_formats = renderer.egl_context().dmabuf_render_formats();
                let import_formats: FormatSet = renderer.dmabuf_formats().into_iter().collect();
                let formats: FormatSet = render_formats
                    .intersection(&import_formats)
                    .copied()
                    .collect();

                if formats.iter().next().is_none() {
                    warn!(
                        "headless: renderer reports no compatible dmabuf render formats; dmabuf screencopy will be unavailable"
                    );
                } else if let Some(render_node) = self.render_node {
                    match DmabufFeedbackBuilder::new(render_node.dev_id(), formats.clone())
                        .build()
                        .context("error building default dmabuf feedback")
                    {
                        Ok(default_feedback) => {
                            let global = niri
                                .dmabuf_state
                                .create_global_with_default_feedback::<State>(
                                    &niri.display_handle,
                                    &default_feedback,
                                );
                            self.dmabuf_global = Some(global);
                        }
                        Err(err) => {
                            warn!(
                                "headless: failed to build dmabuf feedback ({err:?}); falling back to format-list-only dmabuf global"
                            );
                            let formats_vec = formats.into_iter().collect::<Vec<_>>();
                            let global = niri
                                .dmabuf_state
                                .create_global::<State>(&niri.display_handle, formats_vec);
                            self.dmabuf_global = Some(global);
                        }
                    }
                } else {
                    let formats_vec = formats.into_iter().collect::<Vec<_>>();
                    let global = niri
                        .dmabuf_state
                        .create_global::<State>(&niri.display_handle, formats_vec);
                    self.dmabuf_global = Some(global);
                }
            }
        }
    }

    pub fn ensure_default_output(&mut self, niri: &mut Niri) {
        if self.init_runtime && self.outputs.is_empty() {
            let _ = self.create_virtual_output(niri, None, None, None, None);
        }
    }

    pub fn add_renderer(&mut self) -> anyhow::Result<()> {
        if self.renderer.is_some() {
            error!("add_renderer: renderer must not already exist");
            return Ok(());
        }

        let mut renderer = unsafe {
            let display =
                EGLDisplay::new(EGLSurfacelessDisplay).context("error creating EGL display")?;

            self.render_node = EGLDevice::device_for_display(&display)
                .ok()
                .and_then(|egl_device| {
                    if egl_device.is_software() {
                        debug!(
                            "headless: EGL device is software; skipping dmabuf feedback device metadata"
                        );
                        return None;
                    }

                    egl_device.try_get_render_node().ok().flatten()
                });

            #[cfg(feature = "xdp-gnome-screencast")]
            {
                if self.gbm.is_none() {
                    if let Some(render_node) = self.render_node {
                        match try_init_headless_gbm_device(render_node) {
                            Ok(gbm) => self.gbm = Some(gbm),
                            Err(err) => {
                                warn!(
                                    "headless: failed to initialize GBM device from render node {render_node}: {err:?}"
                                );
                            }
                        }
                    } else {
                        debug!(
                            "headless: no DRM render node detected; portal/PipeWire screencasting will be unavailable"
                        );
                    }
                }
            }

            let context = EGLContext::new(&display).context("error creating EGL context")?;
            GlesRenderer::new(context).context("error creating renderer")?
        };

        resources::init(&mut renderer);
        shaders::init(&mut renderer);

        self.renderer = Some(renderer);
        Ok(())
    }

    pub fn add_output(&mut self, niri: &mut Niri, n: u8, size: (u16, u16)) {
        let connector = format!("headless-{n}");
        let make = "niri".to_string();
        let model = "headless".to_string();
        let serial = n.to_string();

        let output = Output::new(
            connector.clone(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: make.clone(),
                model: model.clone(),
                serial_number: serial.clone(),
            },
        );

        let mode = Mode {
            size: Size::from((i32::from(size.0), i32::from(size.1))),
            refresh: 60_000,
        };
        output.change_current_state(Some(mode), None, None, None);
        output.set_preferred(mode);

        output.user_data().insert_if_missing(|| OutputName {
            connector,
            make: Some(make),
            model: Some(model),
            serial: Some(serial),
        });

        output
            .user_data()
            .insert_if_missing(VirtualOutputMarker::default);

        let physical_properties = output.physical_properties();
        self.ipc_outputs.lock().unwrap().insert(
            OutputId::next(),
            niri_ipc::Output {
                name: output.name(),
                make: physical_properties.make,
                model: physical_properties.model,
                serial: None,
                physical_size: None,
                modes: vec![niri_ipc::Mode {
                    width: size.0,
                    height: size.1,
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
        );

        niri.add_output(output, None, false);
    }

    pub fn create_virtual_output(
        &mut self,
        niri: &mut Niri,
        width: Option<u16>,
        height: Option<u16>,
        refresh_rate: Option<u32>,
        name: Option<String>,
    ) -> Result<String, String> {
        virtual_output::create_virtual_output(
            niri,
            &self.ipc_outputs,
            &mut self.outputs,
            &mut self.output_counter,
            width,
            height,
            refresh_rate,
            name,
        )
    }

    pub fn remove_virtual_output(&mut self, niri: &mut Niri, name: &str) -> Result<(), String> {
        virtual_output::remove_virtual_output_from_map(
            niri,
            &self.ipc_outputs,
            &mut self.outputs,
            name,
            "output",
        )
    }

    pub fn seat_name(&self) -> String {
        self.udev_seat.clone()
    }

    pub fn with_primary_renderer<T>(
        &mut self,
        f: impl FnOnce(&mut GlesRenderer) -> T,
    ) -> Option<T> {
        self.renderer.as_mut().map(f)
    }

    pub fn primary_render_node(&mut self) -> Option<DrmNode> {
        self.render_node
    }

    pub fn render(
        &mut self,
        niri: &mut Niri,
        output: &Output,
        target_presentation_time: Duration,
    ) -> RenderResult {
        if let Some(renderer) = self.renderer.as_mut() {
            niri.update_virtual_output_primary_scanout(renderer, output);
        }
        niri.render_virtual_output(output, target_presentation_time)
    }

    pub fn import_dmabuf(&mut self, dmabuf: &Dmabuf) -> bool {
        let Some(renderer) = self.renderer.as_mut() else {
            debug!("import_dmabuf: no renderer available");
            return false;
        };

        let render_formats = renderer.egl_context().dmabuf_render_formats();
        let import_formats: FormatSet = renderer.dmabuf_formats().into_iter().collect();
        let format = dmabuf.format();
        if !render_formats.contains(&format) || !import_formats.contains(&format) {
            debug!(
                "import_dmabuf: unsupported format code={:?} modifier={:?}",
                format.code, format.modifier
            );
            return false;
        }

        match renderer.import_dmabuf(dmabuf, None) {
            Ok(_texture) => {
                dmabuf.set_node(self.render_node);
                true
            }
            Err(err) => {
                debug!("error importing dmabuf: {err:?}");
                false
            }
        }
    }

    pub fn on_output_config_changed(&mut self, niri: &mut Niri) {
        let config = niri.config.clone();
        virtual_output::apply_config_to_managed_virtual_outputs(
            niri,
            &mut self.outputs,
            Some(&self.ipc_outputs),
            &config,
        );
    }

    pub fn ipc_outputs(&self) -> Arc<Mutex<IpcOutputMap>> {
        self.ipc_outputs.clone()
    }

    pub fn cleanup_texture_cache(&mut self) {
        if let Some(renderer) = self.renderer.as_mut() {
            if let Err(err) = renderer.cleanup_texture_cache() {
                warn!("error cleaning up renderer cache: {err:?}");
            }
        }
    }
}

impl Default for Headless {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "xdp-gnome-screencast")]
fn try_init_headless_gbm_device(render_node: DrmNode) -> anyhow::Result<GbmDevice<DeviceFd>> {
    use std::fs::OpenOptions;
    use std::os::fd::OwnedFd;
    use std::os::unix::fs::OpenOptionsExt;

    let path = render_node
        .dev_path()
        .context("render node has no dev_path")?;

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOCTTY)
        .open(&path)
        .with_context(|| format!("error opening render node at {path:?}"))?;

    let owned_fd = OwnedFd::from(file);
    let device_fd = DeviceFd::from(owned_fd);
    let gbm = GbmDevice::new(device_fd).context("error creating GBM device")?;
    Ok(gbm)
}

#[derive(Clone, Default)]
struct HeadlessLibinputInterface;

impl input::LibinputInterface for HeadlessLibinputInterface {
    fn open_restricted(&mut self, path: &Path, flags: i32) -> Result<OwnedFd, i32> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| libc::EINVAL)?;
        let flags = flags | libc::O_CLOEXEC | libc::O_NOCTTY | libc::O_NOFOLLOW | libc::O_NONBLOCK;
        let fd = unsafe { libc::open(c_path.as_ptr(), flags) };
        if fd < 0 {
            let errno = io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO);

            if errno == libc::ENOENT || errno == libc::ENODEV {
                trace!("headless: libinput open_restricted failed for {path:?}: errno={errno}");
            } else {
                debug!("headless: libinput open_restricted failed for {path:?}: errno={errno}");
            }
            return Err(errno);
        }

        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn close_restricted(&mut self, fd: OwnedFd) {
        drop(fd);
    }
}

fn init_headless_libinput(event_loop: LoopHandle<'static, State>, seat: &str) {
    let mut libinput = Libinput::new_with_udev(HeadlessLibinputInterface);

    unsafe { super::libinput_plugins::init_libinput_plugin_system(&libinput) };

    if libinput.udev_assign_seat(seat).is_err() {
        debug!("headless: failed to assign libinput seat {seat:?}; input will be unavailable");
        return;
    }

    let input_backend = LibinputInputBackend::new(libinput);
    if event_loop
        .insert_source(input_backend, |mut event, _, state| {
            state.process_libinput_event(&mut event);
            state.process_input_event(event);
        })
        .is_err()
    {
        debug!("headless: failed to insert libinput backend; input will be unavailable");
    }
}
