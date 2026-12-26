use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::hash::Hash;
use std::iter::zip;
use std::num::NonZeroU64;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{io, mem};

use anyhow::{anyhow, bail, ensure, Context};
use bytemuck::{bytes_of_mut, cast_slice_mut};
use drm_ffi::drm_mode_modeinfo;
use libc::dev_t;
use niri_config::output::{MaxBpc, Modeline};
use niri_config::{Config, OutputName};
use niri_ipc::{HSyncPolarity, VSyncPolarity};
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::allocator::format::FormatSet;
use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
use smithay::backend::allocator::Fourcc;
use smithay::backend::drm::compositor::{DrmCompositor, FrameFlags, PrimaryPlaneElement};
use smithay::backend::drm::exporter::gbm::GbmFramebufferExporter;
use smithay::backend::drm::{
    DrmDevice, DrmDeviceFd, DrmEvent, DrmEventMetadata, DrmEventTime, DrmNode, NodeType, VrrSupport,
};
use smithay::backend::egl::context::ContextPriority;
use smithay::backend::egl::{EGLDevice, EGLDisplay};
use smithay::backend::input::InputTime;
use smithay::backend::libinput::{LibinputInputBackend, LibinputSessionInterface};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::multigpu::gbm::GbmGlesBackend;
use smithay::backend::renderer::multigpu::{GpuManager, MultiFrame, MultiRenderer};
use smithay::backend::renderer::{DebugFlags, ImportDma, ImportEgl, RendererSuper};
use smithay::backend::session::libseat::LibSeatSession;
use smithay::backend::session::{Event as SessionEvent, Session};
use smithay::backend::udev::{self, UdevBackend, UdevEvent};
use smithay::desktop::utils::OutputPresentationFeedback;
use smithay::output::{Mode, Output, OutputModeSource, PhysicalProperties};
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::{Dispatcher, LoopHandle, RegistrationToken};
use smithay::reexports::drm::control::atomic::AtomicModeReq;
use smithay::reexports::drm::control::dumbbuffer::DumbBuffer;
use smithay::reexports::drm::control::{
    self, connector, crtc, plane, property, AtomicCommitFlags, Device, Mode as DrmMode, ModeFlags,
    ModeTypeFlags, PlaneType, ResourceHandle,
};
use smithay::reexports::gbm::Modifier;
use smithay::reexports::input::Libinput;
use smithay::reexports::rustix::fs::OFlags;
use smithay::reexports::wayland_protocols;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{DeviceFd, Transform};
use smithay::wayland::dmabuf::{DmabufFeedback, DmabufFeedbackBuilder, DmabufGlobal};
use smithay::wayland::drm_lease::{
    DrmLease, DrmLeaseBuilder, DrmLeaseRequest, DrmLeaseState, LeaseRejected,
};
use smithay::wayland::presentation::Refresh;
use smithay_drm_extras::drm_scanner::{DrmScanEvent, DrmScanner};
use wayland_protocols::wp::linux_dmabuf::zv1::server::zwp_linux_dmabuf_feedback_v1::TrancheFlags;
use wayland_protocols::wp::presentation_time::server::wp_presentation_feedback;

use super::{IpcOutputMap, RenderResult};
use crate::backend::OutputId;
use crate::frame_clock::FrameClock;
use crate::niri::{Niri, RedrawState, State};
use crate::render_helpers::debug::draw_damage;
use crate::render_helpers::renderer::AsGlesRenderer;
use crate::render_helpers::{resources, shaders, RenderCtx, RenderTarget};
use crate::utils::{get_monotonic_time, is_laptop_panel, logical_output, PanelOrientation};

// When copying from rendering Nvidia dGPU to target iGPU,
// it only understands X/Abgr and not X/Argb.
const SUPPORTED_COLOR_FORMATS_10BIT: [Fourcc; 3] =
    [Fourcc::Abgr2101010, Fourcc::Argb8888, Fourcc::Abgr8888];

// Smithay should fall back to Xrgb/Xbgr automatically if needed.
const SUPPORTED_COLOR_FORMATS: [Fourcc; 2] = [Fourcc::Argb8888, Fourcc::Abgr8888];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SystemPmState {
    Running,
    #[cfg_attr(not(feature = "dbus"), allow(dead_code))]
    Quiescing,
    #[cfg_attr(not(feature = "dbus"), allow(dead_code))]
    Suspended,
}

#[derive(Clone)]
struct GpuGate {
    open_allowed: Arc<AtomicBool>,
    pm_generation: Arc<AtomicU64>,
    active_access_guards: Arc<AtomicUsize>,
}

struct GpuAccessGuard(Arc<AtomicUsize>);

impl Drop for GpuAccessGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl GpuGate {
    fn new() -> Self {
        Self {
            open_allowed: Arc::new(AtomicBool::new(true)),
            pm_generation: Arc::new(AtomicU64::new(0)),
            active_access_guards: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn acquire_guard(&self, expected_generation: u64) -> Option<GpuAccessGuard> {
        self.active_access_guards.fetch_add(1, Ordering::SeqCst);
        if !self.open_allowed.load(Ordering::SeqCst)
            || self.pm_generation.load(Ordering::SeqCst) != expected_generation
        {
            self.active_access_guards.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(GpuAccessGuard(self.active_access_guards.clone()))
    }
}

#[derive(Debug)]
enum WakeupState {
    Pending,
    Woken {
        // Keep the GPU awake until the event loop finishes configuring it.
        file: std::fs::File,
        generation: u64,
    },
    WokenNoFd {
        generation: u64,
    },
    Failed,
    Cancelled,
}

impl WakeupState {
    fn take_result(
        &mut self,
        expected_generation: u64,
    ) -> Option<Result<Option<std::fs::File>, ()>> {
        match self {
            Self::Woken { generation, .. } | Self::WokenNoFd { generation }
                if *generation == expected_generation => {}
            Self::Failed | Self::Cancelled => return Some(Err(())),
            _ => return None,
        }
        match mem::replace(self, Self::Cancelled) {
            Self::Woken { file, .. } => Some(Ok(Some(file))),
            Self::WokenNoFd { .. } => Some(Ok(None)),
            _ => unreachable!(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InitFailure {
    Wakeup,
    Setup,
}

struct PendingDeviceInit {
    attempts: usize,
    state: PowerState,
    timer_token: Option<RegistrationToken>,
    wakeup_state: Arc<Mutex<WakeupState>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WakeHotplug {
    Listen,
    Pending,
    Deferred,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PowerState {
    Active,
    Suspended,
    WakingUp {
        generation: u64,
        hotplug: WakeHotplug,
    },
    Failed {
        retry_at: Instant,
        allow_deferred_hotplug: bool,
    },
}

impl PendingDeviceInit {
    fn new(generation: u64, hotplug: WakeHotplug) -> Self {
        Self {
            attempts: 0,
            state: PowerState::WakingUp {
                generation,
                hotplug,
            },
            timer_token: None,
            wakeup_state: Arc::new(Mutex::new(WakeupState::Pending)),
        }
    }

    fn cancel_worker(&self) {
        *self.wakeup_state.lock().unwrap_or_else(|e| e.into_inner()) = WakeupState::Cancelled;
    }

    fn cancel<D>(&mut self, event_loop: &LoopHandle<'_, D>) {
        self.cancel_worker();
        if let Some(token) = self.timer_token.take() {
            event_loop.remove(token);
        }
    }

    fn fail<'l, D>(
        &mut self,
        event_loop: &LoopHandle<'l, D>,
        failed_at: Instant,
        failure: InitFailure,
        check: impl FnMut(Instant, &mut D) + 'l,
    ) -> Result<(), smithay::reexports::calloop::InsertError<Timer>> {
        self.cancel_worker();
        if failure == InitFailure::Setup {
            // The render node opened, but initializing the KMS device can still fail.
            self.state.defer_retry_on_failure();
        }
        self.state
            .schedule_after_failure(event_loop, &mut self.timer_token, failed_at, check)
    }
}

impl PowerState {
    fn schedule_after_failure<'l, D>(
        &mut self,
        event_loop: &LoopHandle<'l, D>,
        token: &mut Option<RegistrationToken>,
        failed_at: Instant,
        check: impl FnMut(Instant, &mut D) + 'l,
    ) -> Result<(), smithay::reexports::calloop::InsertError<Timer>> {
        if let Some(at) = self.wakeup_failed(failed_at) {
            schedule_wakeup_timer(event_loop, token, Timer::from_deadline(at), check)?;
        }
        Ok(())
    }

    fn wakeup_failed(&mut self, now: Instant) -> Option<Instant> {
        let retry_at = now + FAILED_WAKEUP_COOLDOWN;
        let pending_hotplug = matches!(
            self,
            Self::WakingUp {
                hotplug: WakeHotplug::Pending,
                ..
            }
        );
        let allow_deferred_hotplug = matches!(
            self,
            Self::WakingUp {
                hotplug: WakeHotplug::Listen | WakeHotplug::Pending,
                ..
            }
        );
        *self = Self::Failed {
            retry_at,
            allow_deferred_hotplug,
        };
        pending_hotplug.then_some(retry_at)
    }

    fn defer_retry_on_failure(&mut self) {
        if let Self::WakingUp { hotplug, .. } = self {
            if *hotplug == WakeHotplug::Listen {
                *hotplug = WakeHotplug::Pending;
            }
        }
    }

    fn hotplug_wakeup_at(&mut self, now: Instant) -> Option<Instant> {
        match self {
            Self::Suspended => Some(now),
            Self::WakingUp { .. } => {
                self.defer_retry_on_failure();
                None
            }
            Self::Failed {
                retry_at,
                allow_deferred_hotplug,
            } if now >= *retry_at || *allow_deferred_hotplug => Some(*retry_at),
            _ => None,
        }
    }

    fn deferred_hotplug_due(self, now: Instant) -> bool {
        matches!(
            self,
            Self::Failed { retry_at, allow_deferred_hotplug: true } if now >= retry_at
        )
    }

    fn should_wake_for_output(self, now: Instant, retry_failed: bool) -> bool {
        self == Self::Suspended
            || (retry_failed && matches!(self, Self::Failed { retry_at, .. } if now >= retry_at))
    }
}

struct GpuPowerState {
    state: PowerState,
    wakeup_generation: u64,
    resume_attempts: usize,
    wakeup_state: Arc<Mutex<WakeupState>>,
    suspend_timer: Option<RegistrationToken>,
    wakeup_timer: Option<RegistrationToken>,
    disable_suspend_due_to_nvidia_vram: bool,
}

impl GpuPowerState {
    fn new(disable_suspend_due_to_nvidia_vram: bool) -> Self {
        Self {
            state: PowerState::Active,
            wakeup_generation: 0,
            resume_attempts: 0,
            wakeup_state: Arc::new(Mutex::new(WakeupState::Pending)),
            suspend_timer: None,
            wakeup_timer: None,
            disable_suspend_due_to_nvidia_vram,
        }
    }

    // Keep the original deadline across hotplug notifications that leave the GPU idle.
    fn update_suspend_timer<'l, D>(
        &mut self,
        event_loop: &LoopHandle<'l, D>,
        idle: bool,
        suspend: impl FnMut(Instant, &mut (), &mut D) -> TimeoutAction + 'l,
    ) -> Result<bool, smithay::reexports::calloop::InsertError<Timer>> {
        if !idle {
            if let Some(token) = self.suspend_timer.take() {
                event_loop.remove(token);
            }
        } else if self.suspend_timer.is_none() {
            let timer = Timer::from_duration(Duration::from_secs(SUSPEND_TIMEOUT_SECS));
            self.suspend_timer = Some(event_loop.insert_source(timer, suspend)?);
            return Ok(true);
        }
        Ok(false)
    }

    fn cancel_wakeup_worker(&mut self) {
        self.resume_attempts = 0;
        *self.wakeup_state.lock().unwrap_or_else(|e| e.into_inner()) = WakeupState::Cancelled;
    }

    fn fail_wakeup<'l, D>(
        &mut self,
        event_loop: &LoopHandle<'l, D>,
        failed_at: Instant,
        check: impl FnMut(Instant, &mut D) + 'l,
    ) -> Result<(), smithay::reexports::calloop::InsertError<Timer>> {
        self.cancel_wakeup_worker();
        self.state
            .schedule_after_failure(event_loop, &mut self.wakeup_timer, failed_at, check)
    }

    fn schedule_wakeup_check<'l, D>(
        &mut self,
        event_loop: &LoopHandle<'l, D>,
        timer: Timer,
        check: impl FnMut(Instant, &mut D) + 'l,
    ) -> Result<(), smithay::reexports::calloop::InsertError<Timer>> {
        schedule_wakeup_timer(event_loop, &mut self.wakeup_timer, timer, check)
    }
}

fn schedule_wakeup_timer<'l, D>(
    event_loop: &LoopHandle<'l, D>,
    token: &mut Option<RegistrationToken>,
    timer: Timer,
    mut check: impl FnMut(Instant, &mut D) + 'l,
) -> Result<(), smithay::reexports::calloop::InsertError<Timer>> {
    let new_token = event_loop.insert_source(timer, move |when, _, data| {
        check(when, data);
        TimeoutAction::Drop
    })?;
    if let Some(old_token) = token.replace(new_token) {
        event_loop.remove(old_token);
    }
    Ok(())
}

fn schedule_connector_scan_retry<'l, D>(
    event_loop: &LoopHandle<'l, D>,
    timer: Timer,
    original: RegistrationToken,
    current: impl Fn(&mut D) -> Option<RegistrationToken> + 'l,
    mut retry: impl FnMut(&mut D) + 'l,
) -> Result<RegistrationToken, smithay::reexports::calloop::Error> {
    Ok(event_loop.insert_source(timer, move |_, _, data| {
        if current(data) == Some(original) {
            retry(data);
        }
        TimeoutAction::Drop
    })?)
}

fn prune_pending_device_inits<D, K: Eq + Hash>(
    pending_inits: &mut HashMap<K, PendingDeviceInit>,
    event_loop: &LoopHandle<'_, D>,
    ignored_nodes: &HashSet<K>,
    is_present: impl Fn(&K) -> bool,
) {
    pending_inits.retain(|node, pending| {
        if !ignored_nodes.contains(node) && is_present(node) {
            return true;
        }
        pending.cancel(event_loop);
        false
    });
}

pub struct Tty {
    config: Rc<RefCell<Config>>,
    session: LibSeatSession,
    udev_dispatcher: Dispatcher<'static, UdevBackend, State>,
    libinput: Libinput,
    gpu_manager: GpuManager<GbmGlesBackend<GlesRenderer, DeviceFd>>,
    // DRM node corresponding to the primary GPU. May or may not be the same as
    // primary_render_node.
    primary_node: DrmNode,
    // DRM render node corresponding to the primary GPU.
    primary_render_node: DrmNode,
    // Ignored DRM nodes.
    ignored_nodes: HashSet<DrmNode>,
    // Devices indexed by DRM node (not necessarily the render node).
    devices: HashMap<DrmNode, OutputDevice>,
    // Smithay indexes lease callbacks by node, even after its global is disabled.
    retired_lease_states: HashMap<DrmNode, DrmLeaseState>,
    pending_device_inits: HashMap<DrmNode, PendingDeviceInit>,
    next_pending_init_generation: u64,
    gpu_power: HashMap<DrmNode, GpuPowerState>,
    disable_idle_drm_device_suspend: bool,
    system_pm: SystemPmState,
    gpu_gate: GpuGate,
    #[cfg_attr(not(feature = "dbus"), allow(dead_code))]
    quiesce_timer: Option<RegistrationToken>,
    #[cfg_attr(not(feature = "dbus"), allow(dead_code))]
    inhibitor_fd: Option<OwnedFd>,
    // The dma-buf global corresponds to the output device (the primary GPU). It is only `Some()`
    // if we have a device corresponding to the primary GPU.
    dmabuf_global: Option<DmabufGlobal>,
    // Whether the debug tinting is enabled.
    debug_tint: bool,
    ipc_outputs: Arc<Mutex<IpcOutputMap>>,
}

pub type TtyRenderer<'render> = MultiRenderer<
    'render,
    'render,
    GbmGlesBackend<GlesRenderer, DeviceFd>,
    GbmGlesBackend<GlesRenderer, DeviceFd>,
>;

pub type TtyFrame<'render, 'frame, 'buffer> = MultiFrame<
    'render,
    'render,
    'frame,
    'buffer,
    GbmGlesBackend<GlesRenderer, DeviceFd>,
    GbmGlesBackend<GlesRenderer, DeviceFd>,
>;

pub type TtyRendererError<'render> = <TtyRenderer<'render> as RendererSuper>::Error;

type GbmDrmCompositor = DrmCompositor<
    GbmAllocator<DeviceFd>,
    GbmFramebufferExporter<DeviceFd>,
    (OutputPresentationFeedback, Duration),
    DeviceFd,
>;

// DrmScanner skips failed get_connector calls and may keep the previous Info.
// Observe errors during its probe without forcing a second EDID read.
struct ConnectorProbe<'a, D> {
    drm: &'a D,
    unreadable: RefCell<HashSet<connector::Handle>>,
}

impl<D: AsFd> AsFd for ConnectorProbe<'_, D> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.drm.as_fd()
    }
}

impl<D: Device> smithay::reexports::drm::Device for ConnectorProbe<'_, D> {}

impl<D: Device> Device for ConnectorProbe<'_, D> {
    fn resource_handles(&self) -> io::Result<control::ResourceHandles> {
        self.drm.resource_handles()
    }

    fn get_connector(
        &self,
        handle: connector::Handle,
        force_probe: bool,
    ) -> io::Result<connector::Info> {
        self.drm
            .get_connector(handle, force_probe)
            .inspect_err(|err| {
                debug!("could not read connector {handle:?}: {err}");
                self.unreadable.borrow_mut().insert(handle);
            })
    }
}

enum ConnectorScan {
    Unavailable,
    // A replacement may reuse the same device ID, but never the old DRM fd.
    Removed,
    // A session pause alone need not wake a GPU with no connected displays.
    PausedIdle,
    Scanned {
        unreadable: HashSet<connector::Handle>,
    },
}

impl ConnectorScan {
    fn pause(
        &mut self,
        power: Option<PowerState>,
        mut connectors: impl Iterator<Item = connector::State>,
    ) {
        if matches!(self, Self::Removed) {
            return;
        }

        // Sleep and VT notifications can overlap. A device event invalidates either pause.
        *self = if power == Some(PowerState::Suspended)
            && (self.is_complete() || matches!(self, Self::PausedIdle))
            && connectors.all(|state| state == connector::State::Disconnected)
        {
            Self::PausedIdle
        } else {
            Self::Unavailable
        };
    }

    fn on_paused_udev(&mut self, id: dev_t, event: &UdevEvent) {
        let changed = match event {
            UdevEvent::Added { device_id, .. }
            | UdevEvent::Changed { device_id }
            | UdevEvent::Removed { device_id } => *device_id,
        };
        if changed != id || matches!(self, Self::Removed) {
            return;
        }
        *self = match event {
            UdevEvent::Removed { .. } => Self::Removed,
            _ => Self::Unavailable,
        };
    }

    fn take_device_for_resume(
        &self,
        id: dev_t,
        ignored: bool,
        new_devices: &mut HashMap<dev_t, PathBuf>,
    ) -> bool {
        if ignored {
            new_devices.remove(&id);
            return false;
        }
        // Leave a replacement in the list for device_added() after the old fd is closed.
        !matches!(self, Self::Removed) && new_devices.remove(&id).is_some()
    }

    fn needs_resume_probe(&self, force_disable: bool) -> bool {
        force_disable || !matches!(self, Self::PausedIdle)
    }

    fn is_current(&self, handle: connector::Handle) -> bool {
        matches!(self, Self::Scanned { unreadable } if !unreadable.contains(&handle))
    }

    fn is_complete(&self) -> bool {
        matches!(self, Self::Scanned { unreadable } if unreadable.is_empty())
    }
}

enum PendingCleanup {
    Disconnect,
    Resume,
}

pub struct OutputDevice {
    token: RegistrationToken,
    connector_scan_retry: Option<RegistrationToken>,
    last_scan: ConnectorScan,
    pending_cleanup: Option<PendingCleanup>,
    // The renderer can be unloaded while the KMS device stays registered.
    power_key: DrmNode,
    render_node: Option<DrmNode>,
    drm_scanner: DrmScanner,
    surfaces: HashMap<crtc::Handle, Surface>,
    known_crtcs: HashMap<crtc::Handle, CrtcInfo>,
    // SAFETY: drop after all the objects used with them are dropped.
    // See https://github.com/Smithay/smithay/issues/1102.
    drm: DrmDevice,
    gbm: GbmDevice<DeviceFd>,

    drm_lease_state: Option<DrmLeaseState>,
    lease_suspended: bool,
    non_desktop_connectors: HashSet<(connector::Handle, crtc::Handle)>,
    active_leases: Vec<DrmLease>,
}

// A connected, but not necessarily enabled, crtc.
#[derive(Debug, Clone)]
pub struct CrtcInfo {
    id: OutputId,
    name: OutputName,
}

impl OutputDevice {
    pub fn lease_request(
        &self,
        request: DrmLeaseRequest,
    ) -> Result<DrmLeaseBuilder, LeaseRejected> {
        if !self.drm.is_active() || self.lease_suspended {
            return Err(LeaseRejected::default());
        }

        let mut builder = DrmLeaseBuilder::new(&self.drm);
        for connector in request.connectors {
            if !self.last_scan.is_current(connector) {
                return Err(LeaseRejected::default());
            }
            let (_, crtc) = self
                .non_desktop_connectors
                .iter()
                .find(|(conn, _)| connector == *conn)
                .ok_or_else(|| {
                    warn!("Attempted to lease connector that is not non-desktop");
                    LeaseRejected::default()
                })?;
            builder.add_connector(connector);
            builder.add_crtc(*crtc);
            let planes = self.drm.planes(crtc).map_err(LeaseRejected::with_cause)?;
            let (primary_plane, primary_plane_claim) = planes
                .primary
                .iter()
                .find_map(|plane| {
                    self.drm
                        .claim_plane(plane.handle, *crtc)
                        .map(|claim| (plane, claim))
                })
                .ok_or_else(LeaseRejected::default)?;
            builder.add_plane(primary_plane.handle, primary_plane_claim);
        }
        Ok(builder)
    }

    pub fn new_lease(&mut self, lease: DrmLease) {
        self.active_leases.push(lease);
    }

    pub fn remove_lease(&mut self, lease_id: u32) {
        self.active_leases.retain(|l| l.id() != lease_id);
    }

    pub fn known_crtc_name(
        &self,
        crtc: &crtc::Handle,
        conn: &connector::Info,
        disable_monitor_names: bool,
    ) -> OutputName {
        if disable_monitor_names {
            let conn_name = format_connector_name(conn);
            return OutputName {
                connector: conn_name,
                make: None,
                model: None,
                serial: None,
            };
        }

        let Some(info) = self.known_crtcs.get(crtc) else {
            let conn_name = format_connector_name(conn);
            error!("crtc for connector {conn_name} missing from known");
            return OutputName {
                connector: conn_name,
                make: None,
                model: None,
                serial: None,
            };
        };
        info.name.clone()
    }

    fn cleanup_mismatching_resources(
        &self,
        should_be_off: &dyn Fn(crtc::Handle, &connector::Info) -> bool,
    ) -> anyhow::Result<()> {
        let _span = tracy_client::span!("OutputDevice::cleanup_disconnected_resources");

        let res_handles = self
            .drm
            .resource_handles()
            .context("error getting plane handles")?;
        let plane_handles = self
            .drm
            .plane_handles()
            .context("error getting plane handles")?;

        let mut req = AtomicModeReq::new();

        // We want to disable all CRTCs that do not correspond to a connector we're using.
        let mut cleanup = HashSet::<crtc::Handle>::new();
        cleanup.extend(res_handles.crtcs());

        for (conn, info) in self.drm_scanner.connectors() {
            // We only keep the connector if it has a CRTC and the output isn't off in niri.
            if let Some(crtc) = self.drm_scanner.crtc_for_connector(conn) {
                // Verify that the connector's current CRTC matches the CRTC we expect. If not,
                // clear the CRTC and the connector so that all connectors can get the expected
                // CRTCs afterwards. (We do this because we do not handle CRTC rotations across TTY
                // switches.)
                let mut has_different_crtc = false;
                if let Some(enc) = info.current_encoder() {
                    match self.drm.get_encoder(enc) {
                        Ok(enc) => {
                            if let Some(current_crtc) = enc.crtc() {
                                if current_crtc != crtc {
                                    has_different_crtc = true;
                                }
                            }
                        }
                        Err(err) => {
                            debug!("couldn't get encoder: {err:?}");
                            // Err on the safe side.
                            has_different_crtc = true;
                        }
                    }
                }

                if !has_different_crtc && !should_be_off(crtc, info) {
                    // Keep the corresponding CRTC.
                    cleanup.remove(&crtc);
                    continue;
                }
            }

            // Clear the connector.
            let Some((crtc_id, _, _)) = find_drm_property(&self.drm, *conn, "CRTC_ID") else {
                debug!("couldn't find connector CRTC_ID property");
                continue;
            };

            req.add_property(*conn, crtc_id, property::Value::CRTC(None));
        }

        // Legacy fallback.
        if !self.drm.is_atomic() {
            for crtc in res_handles.crtcs() {
                #[allow(deprecated)]
                let _ = self.drm.set_cursor(*crtc, Option::<&DumbBuffer>::None);
            }
            for crtc in cleanup {
                let _ = self.drm.set_crtc(crtc, None, (0, 0), &[], None);
            }
            return Ok(());
        }

        // Disable non-primary planes, and planes belonging to disabled CRTCs.
        let is_primary = |plane: plane::Handle| {
            if let Some((_, info, value)) = find_drm_property(&self.drm, plane, "type") {
                match info.value_type().convert_value(value) {
                    property::Value::Enum(Some(val)) => val.value() == PlaneType::Primary as u64,
                    _ => false,
                }
            } else {
                debug!("couldn't find plane type property");
                false
            }
        };

        for plane in plane_handles {
            let info = match self.drm.get_plane(plane) {
                Ok(x) => x,
                Err(err) => {
                    debug!("error getting plane: {err:?}");
                    continue;
                }
            };

            let Some(crtc) = info.crtc() else {
                continue;
            };

            if !cleanup.contains(&crtc) && is_primary(plane) {
                continue;
            }

            let Some((crtc_id, _, _)) = find_drm_property(&self.drm, plane, "CRTC_ID") else {
                debug!("couldn't find plane CRTC_ID property");
                continue;
            };

            let Some((fb_id, _, _)) = find_drm_property(&self.drm, plane, "FB_ID") else {
                debug!("couldn't find plane FB_ID property");
                continue;
            };

            req.add_property(plane, crtc_id, property::Value::CRTC(None));
            req.add_property(plane, fb_id, property::Value::Framebuffer(None));
        }

        // Release blobs that can keep an idle GPU awake.
        for crtc in cleanup {
            if let Some((mode_id, _, _)) = find_drm_property(&self.drm, crtc, "MODE_ID") {
                req.add_property(crtc, mode_id, property::Value::Unknown(0));
            }

            if let Some((active, _, _)) = find_drm_property(&self.drm, crtc, "ACTIVE") {
                req.add_property(crtc, active, property::Value::Boolean(false));
            }

            if let Some((gamma_lut, _, _)) = find_drm_property(&self.drm, crtc, "GAMMA_LUT") {
                req.add_property(crtc, gamma_lut, property::Value::Unknown(0));
            }

            if let Some((degamma_lut, _, _)) = find_drm_property(&self.drm, crtc, "DEGAMMA_LUT") {
                req.add_property(crtc, degamma_lut, property::Value::Unknown(0));
            }

            if let Some((ctm, _, _)) = find_drm_property(&self.drm, crtc, "CTM") {
                req.add_property(crtc, ctm, property::Value::Unknown(0));
            }
        }

        self.drm
            .atomic_commit(AtomicCommitFlags::ALLOW_MODESET, req)
            .context("error doing atomic commit")?;

        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
struct TtyOutputState {
    node: DrmNode,
    crtc: crtc::Handle,
}

struct Surface {
    name: OutputName,
    compositor: GbmDrmCompositor,
    connector: connector::Handle,
    dmabuf_feedback: Option<SurfaceDmabufFeedback>,
    gamma_props: Option<GammaProps>,
    /// Gamma change to apply upon session resume.
    pending_gamma_change: Option<Option<Vec<u16>>>,
    /// Tracy frame that goes from vblank to vblank.
    vblank_frame: Option<tracy_client::Frame>,
    /// Frame name for the VBlank frame.
    vblank_frame_name: tracy_client::FrameName,
    /// Plot name for the time since presentation plot.
    time_since_presentation_plot_name: tracy_client::PlotName,
    /// Plot name for the presentation misprediction plot.
    presentation_misprediction_plot_name: tracy_client::PlotName,
    sequence_delta_plot_name: tracy_client::PlotName,
}

pub struct SurfaceDmabufFeedback {
    pub render: DmabufFeedback,
    pub scanout: DmabufFeedback,
}

struct GammaProps {
    crtc: crtc::Handle,
    mode: GammaMode,
}

enum GammaMode {
    /// GAMMA_LUT property.
    Lut {
        gamma_lut: property::Handle,
        gamma_lut_size: u32,
        previous_blob: Option<NonZeroU64>,
    },
    /// Legacy set_gamma() call.
    Legacy {
        gamma_size: u32,
        previous_ramp: Option<Vec<u16>>,
    },
    /// Approximation through the CTM property.
    ///
    /// This is both less accurate (3×3 matrix instead of a LUT), and I think applies per-plane
    /// pre-blending on some drivers, as opposed to the post-blending gamma transform. So it's used
    /// only as the last resort fallback for Asahi.
    Ctm {
        ctm: property::Handle,
        previous_blob: Option<NonZeroU64>,
    },
}

struct ConnectorProperties<'a> {
    device: &'a DrmDevice,
    connector: connector::Handle,
    properties: Vec<(property::Info, property::RawValue)>,
    has_change: bool,
    requests: AtomicModeReq,
}

// PRIME render offload clients (DRI3/Vulkan) open the render node directly and wake
// the GPU on their own, so no need to keep it awake here.
fn can_suspend_gpu(tty: &Tty, node: DrmNode) -> bool {
    let Some(device) = tty.devices.get(&node) else {
        return false;
    };
    let key = tty.gpu_power_key(node);
    let Some(power) = tty.gpu_power.get(&key) else {
        return false;
    };

    if tty.config.borrow().debug.disable_idle_drm_device_suspend
        || power.disable_suspend_due_to_nvidia_vram
        || !device.surfaces.is_empty()
        || !device.active_leases.is_empty()
        || !device.non_desktop_connectors.is_empty()
        || device.connector_scan_retry.is_some()
        || key == tty.primary_render_node
        || device.render_node == Some(tty.primary_render_node)
    {
        return false;
    }

    !tty.devices.iter().any(|(other_node, other)| {
        *other_node != node
            && other.power_key == key
            && (!other.surfaces.is_empty()
                || !other.active_leases.is_empty()
                || !other.non_desktop_connectors.is_empty()
                || other.connector_scan_retry.is_some())
    })
}

// Be conservative when NVIDIA video memory preservation is off or unreadable.
fn check_nvidia_preserve_memory(node: DrmNode) -> Option<bool> {
    let path = node.dev_path()?;
    let dev_name = path.file_name()?.to_str()?;
    let sys_path = format!("/sys/class/drm/{dev_name}/device/driver");
    let driver_path = std::fs::read_link(sys_path).ok()?;
    if driver_path.file_name()? != "nvidia" {
        return None;
    }

    for param_path in [
        "/sys/module/nvidia/parameters/NVreg_PreserveVideoMemoryAllocations",
        "/sys/module/nvidia/parameters/PreserveVideoMemoryAllocations",
    ] {
        if let Ok(content) = std::fs::read_to_string(param_path) {
            return Some(matches!(content.trim(), "Y" | "1"));
        }
    }

    if let Ok(content) = std::fs::read_to_string("/proc/driver/nvidia/params") {
        let val = content
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.trim() == "PreserveVideoMemoryAllocations")
            .map(|(_, value)| value.trim() == "1")
            .unwrap_or(false);
        return Some(val);
    }

    Some(false)
}

fn return_device_fd(session: &mut LibSeatSession, device_fd: DrmDeviceFd, raw_device_fd: DeviceFd) {
    drop(device_fd);
    match TryInto::<OwnedFd>::try_into(raw_device_fd) {
        Ok(fd) => {
            if let Err(err) = session.close(fd) {
                warn!("error closing DRM device fd: {err:?}");
            }
        }
        Err(_) => warn!("could not close DRM device fd: unexpected Arc references"),
    }
}

fn spawn_gpu_wakeup_thread(
    render_path: std::path::PathBuf,
    expected_dev_id: u64,
    generation: u64,
    pm_generation: u64,
    gpu_gate: GpuGate,
    wakeup_state: Arc<Mutex<WakeupState>>,
) {
    let thread_wakeup_state = wakeup_state.clone();
    if let Err(err) = std::thread::Builder::new()
        .name("niri-gpu-wakeup".to_string())
        .spawn(move || {
            let wakeup_state = thread_wakeup_state;
            for _ in 0..WAKEUP_ATTEMPTS {
                {
                    let lock = wakeup_state.lock().unwrap_or_else(|e| e.into_inner());
                    if let WakeupState::Cancelled = *lock {
                        return;
                    }
                }

                let Some(guard) = gpu_gate.acquire_guard(pm_generation) else {
                    debug!("GPU open cancelled for {render_path:?}");
                    let mut lock = wakeup_state.lock().unwrap_or_else(|e| e.into_inner());
                    if let WakeupState::Pending = *lock {
                        *lock = WakeupState::Cancelled;
                    }
                    return;
                };
                let file_opt = std::fs::OpenOptions::new().read(true).open(&render_path);

                if let Ok(file) = file_opt {
                    match file.metadata() {
                        Ok(meta) => {
                            if meta.rdev() == expected_dev_id {
                                let mut lock = wakeup_state.lock().unwrap_or_else(|e| e.into_inner());
                                if let WakeupState::Pending = *lock {
                                    *lock = WakeupState::Woken { file, generation };
                                }
                                return;
                            } else {
                                let mut lock = wakeup_state.lock().unwrap_or_else(|e| e.into_inner());
                                if let WakeupState::Pending = *lock {
                                    *lock = WakeupState::Failed;
                                }
                                return;
                            }
                        }
                        Err(err) => {
                            warn!("failed to read metadata for {render_path:?}: {err:?}");
                        }
                    }
                } else if let Err(ref err) = file_opt {
                    if err.kind() == std::io::ErrorKind::PermissionDenied {
                        debug!(
                            "permission denied opening {render_path:?}, proceeding without render fd (rootless seat)"
                        );
                        let mut lock = wakeup_state.lock().unwrap_or_else(|e| e.into_inner());
                        if let WakeupState::Pending = *lock {
                            *lock = WakeupState::WokenNoFd { generation };
                        }
                        return;
                    }
                }

                drop(guard);
                std::thread::sleep(wakeup_retry_delay());
            }

            let mut lock = wakeup_state.lock().unwrap_or_else(|e| e.into_inner());
            if let WakeupState::Pending = *lock {
                warn!(
                    "failed to open GPU render node at {render_path:?} for wakeup after \
                     {WAKEUP_ATTEMPTS} attempts"
                );
                *lock = WakeupState::Failed;
            }
        })
    {
        warn!("failed to spawn GPU wakeup thread: {err:?}");
        let mut lock = wakeup_state.lock().unwrap_or_else(|e| e.into_inner());
        *lock = WakeupState::Failed;
    }
}

const SUSPEND_TIMEOUT_SECS: u64 = 10;
const WAKEUP_ATTEMPTS: usize = 40;
const WAKEUP_DELAY_MS: u64 = 250;
const FAILED_WAKEUP_COOLDOWN: Duration = Duration::from_secs(2);

fn wakeup_retry_delay() -> std::time::Duration {
    std::time::Duration::from_millis(WAKEUP_DELAY_MS)
}

impl Tty {
    fn update_dmabuf_feedbacks(&mut self, niri: &mut Niri) {
        if let Ok(primary_renderer) = self.gpu_manager.single_renderer(&self.primary_render_node) {
            let primary_formats = primary_renderer.dmabuf_formats();

            if let Some(dmabuf_global) = self.dmabuf_global.as_mut() {
                if let Ok(default_feedback) = DmabufFeedbackBuilder::new(
                    self.primary_render_node.dev_id(),
                    primary_formats.clone(),
                )
                .build()
                {
                    niri.dmabuf_state
                        .set_default_feedback(dmabuf_global, &default_feedback);
                }
            }

            for (node, device) in self.devices.iter_mut() {
                for surface in device.surfaces.values_mut() {
                    match surface_dmabuf_feedback(
                        &surface.compositor,
                        primary_formats.clone(),
                        self.primary_render_node,
                        device.render_node,
                        *node,
                    ) {
                        Ok(feedback) => {
                            surface.dmabuf_feedback = Some(feedback);
                        }
                        Err(err) => warn!("error building dmabuf feedback: {err:?}"),
                    }
                }
            }

            niri.queue_redraw_all();
        }
    }

    fn gpu_power_key(&self, node: DrmNode) -> DrmNode {
        if let Some(device) = self.devices.get(&node) {
            return device.power_key;
        }
        if node != self.primary_node {
            return node;
        }
        if node.ty() == NodeType::Render {
            node
        } else {
            node.node_with_type(NodeType::Render)
                .and_then(Result::ok)
                .unwrap_or(node)
        }
    }

    fn find_device_for_power_key(&self, key: DrmNode) -> Option<DrmNode> {
        self.devices
            .iter()
            .find_map(|(&node, device)| (device.power_key == key).then_some(node))
    }

    fn sync_gpu_manager_devices(&mut self) {
        // Smithay keeps removed devices alive until devices() runs.
        let _ = self.gpu_manager.devices();
    }

    fn prime_gpu_power_state(&mut self, node: DrmNode, render_node: Option<DrmNode>) {
        let key = render_node.unwrap_or(node);
        if self.gpu_power.contains_key(&key) {
            return;
        }

        let disable_suspend_due_to_nvidia_vram =
            node != self.primary_node && check_nvidia_preserve_memory(node) == Some(false);

        if disable_suspend_due_to_nvidia_vram {
            warn!(
                "NVIDIA GPU {node:?}: PreserveVideoMemoryAllocations off or unreadable, not suspending; \
                 boot with nvidia.NVreg_PreserveVideoMemoryAllocations=1 to fix"
            );
        }

        self.gpu_power
            .insert(key, GpuPowerState::new(disable_suspend_due_to_nvidia_vram));
    }
}

fn migrate_gpu_power_state<T: 'static, K: Eq + Hash>(
    gpu_power: &mut HashMap<K, GpuPowerState>,
    early_key: K,
    actual_key: K,
    event_loop: &LoopHandle<'_, T>,
) {
    if early_key != actual_key {
        if let Some(mut power) = gpu_power.remove(&early_key) {
            if let Some(token) = power.suspend_timer.take() {
                event_loop.remove(token);
            }
            if let Some(token) = power.wakeup_timer.take() {
                event_loop.remove(token);
            }
            *power.wakeup_state.lock().unwrap_or_else(|e| e.into_inner()) = WakeupState::Cancelled;
        }
    }
}

impl Tty {
    fn migrate_and_prepare_gpu_power_state(
        &mut self,
        niri: &mut Niri,
        node: DrmNode,
        actual_key: DrmNode,
    ) {
        let early_key = if node == self.primary_node {
            node.node_with_type(NodeType::Render)
                .and_then(Result::ok)
                .unwrap_or(node)
        } else {
            node
        };
        migrate_gpu_power_state(&mut self.gpu_power, early_key, actual_key, &niri.event_loop);

        self.prime_gpu_power_state(node, Some(actual_key));
        self.cancel_gpu_power_timers_by_key(niri, actual_key);
        let power = self
            .gpu_power
            .entry(actual_key)
            .or_insert_with(|| GpuPowerState::new(false));
        if node != self.primary_node {
            if let Some(preserve) = check_nvidia_preserve_memory(node) {
                power.disable_suspend_due_to_nvidia_vram = !preserve;
            }
        }
        *power.wakeup_state.lock().unwrap_or_else(|e| e.into_inner()) = WakeupState::Cancelled;
        power.state = PowerState::Active;
        power.resume_attempts = 0;
    }

    fn gpu_power_state_mut(&mut self, node: DrmNode) -> &mut GpuPowerState {
        let key = self.gpu_power_key(node);
        if !self.gpu_power.contains_key(&key) {
            let render_node = if node == self.primary_node {
                if node.ty() == NodeType::Render {
                    Some(node)
                } else {
                    node.node_with_type(NodeType::Render).and_then(Result::ok)
                }
            } else {
                None
            };
            self.prime_gpu_power_state(node, render_node);
        }
        self.gpu_power.entry(key).or_insert_with(|| {
            let disable_suspend =
                node != self.primary_node && check_nvidia_preserve_memory(node) == Some(false);
            GpuPowerState::new(disable_suspend)
        })
    }

    fn cancel_gpu_power_timers_by_key(&mut self, niri: &mut Niri, key: DrmNode) {
        if let Some(power) = self.gpu_power.get_mut(&key) {
            if let Some(token) = power.suspend_timer.take() {
                niri.event_loop.remove(token);
            }

            if let Some(token) = power.wakeup_timer.take() {
                niri.event_loop.remove(token);
            }
        }
    }

    fn reset_wakeup_state_by_key(&mut self, niri: &mut Niri, key: DrmNode, failed: bool) {
        self.cancel_gpu_power_timers_by_key(niri, key);

        let Some(power) = self.gpu_power.get_mut(&key) else {
            return;
        };
        if failed {
            if let Err(err) =
                power.fail_wakeup(&niri.event_loop, Instant::now(), Self::wakeup_check(key))
            {
                error!("couldn't schedule another wakeup for GPU {key:?}: {err:?}");
            }
        } else {
            power.state = PowerState::Suspended;
            power.cancel_wakeup_worker();
        }
    }

    fn reset_wakeup_state(&mut self, niri: &mut Niri, node: DrmNode) {
        let key = self.gpu_power_key(node);
        self.reset_wakeup_state_by_key(niri, key, false);
    }

    fn remove_pending_device_init(&mut self, niri: &mut Niri, node: &DrmNode) {
        if let Some(mut pending) = self.pending_device_inits.remove(node) {
            pending.cancel(&niri.event_loop);
        }
    }

    fn start_gpu_wakeup(
        &mut self,
        niri: &mut Niri,
        node: DrmNode,
        deferred_hotplug: bool,
    ) -> Result<(), ()> {
        if !self.gpu_access_allowed() {
            return Err(());
        }

        let render_node = self
            .devices
            .get(&node)
            .and_then(|device| device.render_node)
            .or_else(|| node.node_with_type(NodeType::Render).and_then(Result::ok));
        let render_target =
            render_node.and_then(|rn| rn.dev_path().map(|path| (path, rn.dev_id())));

        let key = self.gpu_power_key(node);
        self.cancel_gpu_power_timers_by_key(niri, key);

        let wakeup_state = Arc::new(Mutex::new(WakeupState::Pending));
        let generation = {
            let power = self.gpu_power_state_mut(node);
            power.wakeup_generation = power.wakeup_generation.wrapping_add(1).max(1);
            *power.wakeup_state.lock().unwrap_or_else(|e| e.into_inner()) = WakeupState::Cancelled;

            power.wakeup_state = wakeup_state.clone();
            let gen = power.wakeup_generation;
            power.state = PowerState::WakingUp {
                generation: gen,
                hotplug: if deferred_hotplug {
                    WakeHotplug::Deferred
                } else {
                    WakeHotplug::Listen
                },
            };
            power.resume_attempts = 1;

            gen
        };

        if let Some((render_path, expected_dev_id)) = render_target {
            debug!("waking GPU {node:?} in background thread");
            spawn_gpu_wakeup_thread(
                render_path,
                expected_dev_id,
                generation,
                self.gpu_gate.pm_generation.load(Ordering::SeqCst),
                self.gpu_gate.clone(),
                wakeup_state,
            );
        } else {
            *wakeup_state.lock().unwrap_or_else(|e| e.into_inner()) =
                WakeupState::WokenNoFd { generation };
        }

        if self
            .schedule_wakeup_check(niri, key, Timer::from_duration(wakeup_retry_delay()))
            .is_err()
        {
            self.reset_wakeup_state(niri, node);
            return Err(());
        }
        Ok(())
    }

    fn schedule_wakeup_check(
        &mut self,
        niri: &mut Niri,
        key: DrmNode,
        timer: Timer,
    ) -> Result<(), ()> {
        let Some(power) = self.gpu_power.get_mut(&key) else {
            return Err(());
        };
        power
            .schedule_wakeup_check(&niri.event_loop, timer, Self::wakeup_check(key))
            .map_err(|err| error!("couldn't set wakeup check timer for GPU {key:?}: {err:?}"))
    }

    fn wakeup_check(key: DrmNode) -> impl FnMut(Instant, &mut State) {
        move |when, state| {
            if let Some(tty) = state.backend.tty_checked() {
                tty.check_async_device_resume(key, when, &mut state.niri);
            }
        }
    }

    fn pending_init_check(node: DrmNode, path: &Path) -> impl FnMut(Instant, &mut State) + 'static {
        let path = path.to_owned();
        move |when, state| {
            if let Some(tty) = state.backend.tty_checked() {
                tty.check_async_device_init(node, &path, when, &mut state.niri);
            }
        }
    }

    fn schedule_pending_init(
        &mut self,
        niri: &mut Niri,
        node: DrmNode,
        path: &Path,
        timer: Timer,
    ) -> anyhow::Result<()> {
        let pending = self
            .pending_device_inits
            .get_mut(&node)
            .context("missing pending GPU init")?;
        schedule_wakeup_timer(
            &niri.event_loop,
            &mut pending.timer_token,
            timer,
            Self::pending_init_check(node, path),
        )
        .map_err(|err| err.error.into())
    }

    fn fail_pending_init(
        &mut self,
        node: DrmNode,
        path: &Path,
        niri: &mut Niri,
        failure: InitFailure,
    ) {
        if let Some(pending) = self.pending_device_inits.get_mut(&node) {
            if let Err(err) = pending.fail(
                &niri.event_loop,
                Instant::now(),
                failure,
                Self::pending_init_check(node, path),
            ) {
                error!("could not schedule another init for {node:?}: {err:?}");
            }
        }
    }

    fn check_async_device_init(
        &mut self,
        node: DrmNode,
        path: &Path,
        when: Instant,
        niri: &mut Niri,
    ) {
        if !self.gpu_access_allowed() {
            self.remove_pending_device_init(niri, &node);
            return;
        }

        let Some(pending) = self.pending_device_inits.get_mut(&node) else {
            return;
        };

        pending.timer_token = None;
        if pending.state.deferred_hotplug_due(when) {
            self.remove_pending_device_init(niri, &node);
            if let Err(err) = self.start_pending_init(niri, node, path, WakeHotplug::Deferred) {
                warn!("could not retry init for {node:?}: {err:?}");
            }
            return;
        }
        let PowerState::WakingUp { generation, .. } = pending.state else {
            return;
        };

        let status = pending
            .wakeup_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_result(generation);

        if let Some(result) = status {
            if let Ok(_wake_fd) = result {
                debug!("GPU {node:?} wakeup worker finished, adding device");
                match self.device_added(node.dev_id(), path, niri, true) {
                    Ok(()) => self.remove_pending_device_init(niri, &node),
                    Err(err) => {
                        error!("async GPU init failed: {err:?}");
                        self.fail_pending_init(node, path, niri, InitFailure::Setup);
                    }
                }
            } else {
                error!("GPU {node:?} failed to wake up for init");
                self.fail_pending_init(node, path, niri, InitFailure::Wakeup);
            }
            return;
        }

        pending.attempts += 1;
        if pending.attempts >= WAKEUP_ATTEMPTS {
            error!("gave up waiting for GPU {node:?} to wake up for init");
            self.fail_pending_init(node, path, niri, InitFailure::Wakeup);
            return;
        }

        if let Err(err) =
            self.schedule_pending_init(niri, node, path, Timer::from_duration(wakeup_retry_delay()))
        {
            error!("failed to schedule async GPU init check for {node:?}: {err:?}");
            self.fail_pending_init(node, path, niri, InitFailure::Wakeup);
        }
    }

    fn check_async_device_resume(&mut self, key: DrmNode, when: Instant, niri: &mut Niri) {
        if !self.gpu_access_allowed() {
            self.reset_wakeup_state_by_key(niri, key, false);
            return;
        }

        let Some(power) = self.gpu_power.get_mut(&key) else {
            return;
        };

        power.wakeup_timer = None;

        if power.state.deferred_hotplug_due(when) {
            if let Some(node) = self.find_device_for_power_key(key) {
                let _ = self.start_gpu_wakeup(niri, node, true);
            }
            return;
        }

        let PowerState::WakingUp {
            generation: current_gen,
            ..
        } = power.state
        else {
            return;
        };

        let status = power
            .wakeup_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_result(current_gen);

        if let Some(result) = status {
            if let Ok(_wake_fd) = result {
                debug!("GPU {key:?} wakeup worker finished, resuming");
                let nodes = self
                    .devices
                    .iter()
                    .filter_map(|(&node, device)| (device.power_key == key).then_some(node))
                    .collect::<Vec<_>>();
                let mut resumed = Vec::new();
                for node in nodes {
                    if self.activate_device(node).is_ok() {
                        resumed.push(node);
                    }
                }
                if resumed.is_empty() {
                    self.reset_wakeup_state_by_key(niri, key, true);
                    return;
                }

                if let Some(power) = self.gpu_power.get_mut(&key) {
                    power.state = PowerState::Active;
                    power.resume_attempts = 0;
                }
                for node in resumed {
                    self.scan_device_with_retry(node, niri, true);
                }
                self.apply_output_config(niri, false);
            } else {
                error!("GPU {key:?} failed to resume: wakeup failed");
                self.reset_wakeup_state_by_key(niri, key, true);
            }
            return;
        }

        let attempts = power.resume_attempts;
        if attempts >= WAKEUP_ATTEMPTS {
            error!("gave up waking GPU {key:?}, marking it failed");
            self.reset_wakeup_state_by_key(niri, key, true);
            return;
        }

        power.resume_attempts += 1;

        if self
            .schedule_wakeup_check(niri, key, Timer::from_duration(wakeup_retry_delay()))
            .is_err()
        {
            self.reset_wakeup_state_by_key(niri, key, true);
        }
    }

    pub fn new(
        config: Rc<RefCell<Config>>,
        event_loop: LoopHandle<'static, State>,
    ) -> anyhow::Result<Self> {
        let _span = tracy_client::span!("Tty::new");

        let (session, notifier) = LibSeatSession::new().context(
            "Error creating a session. This might mean that you're trying to run niri on a TTY \
             that is already busy, for example if you're running this inside tmux that had been \
             originally started on a different TTY",
        )?;
        let seat_name = session.seat();

        let udev_backend =
            UdevBackend::new(session.seat()).context("error creating a udev backend")?;
        let udev_dispatcher = Dispatcher::new(udev_backend, move |event, _, state: &mut State| {
            state.backend.tty().on_udev_event(&mut state.niri, event);
        });
        event_loop
            .register_dispatcher(udev_dispatcher.clone())
            .unwrap();

        let mut libinput = Libinput::new_with_udev(LibinputSessionInterface::from(session.clone()));
        unsafe { init_libinput_plugin_system(&libinput) };
        {
            let _span = tracy_client::span!("Libinput::udev_assign_seat");
            libinput.udev_assign_seat(&seat_name)
        }
        .map_err(|()| anyhow!("error assigning the seat to libinput"))?;

        // If the session is not active at startup (e.g. niri was launched from a different TTY),
        // suspend libinput now so that when ActivateSession fires, libinput.resume() performs a
        // full re-enumeration of input devices instead of being a no-op.
        if !session.is_active() {
            debug!("session is not active, starting libinput in paused state");
            libinput.suspend();
        }

        let input_backend = LibinputInputBackend::new(libinput.clone());
        event_loop
            .insert_source(input_backend, |mut event, _, state| {
                state.process_libinput_event(&mut event);
                state.process_input_event(event);
            })
            .unwrap();

        event_loop
            .insert_source(notifier, move |event, _, state| {
                state.backend.tty().on_session_event(&mut state.niri, event);
            })
            .unwrap();

        let api = GbmGlesBackend::with_context_priority(ContextPriority::High);
        let gpu_manager = GpuManager::new(api).context("error creating the GPU manager")?;

        let (primary_node, primary_render_node) = primary_node_from_config(&config.borrow())
            .ok_or(())
            .or_else(|()| {
                let primary_gpu_path = udev::primary_gpu(&seat_name)
                    .context("error getting the primary GPU")?
                    .context("couldn't find a GPU")?;
                let primary_node = DrmNode::from_path(primary_gpu_path)
                    .context("error opening the primary GPU DRM node")?;
                let primary_render_node = primary_node
                    .node_with_type(NodeType::Render)
                    .and_then(Result::ok)
                    .unwrap_or_else(|| {
                        warn!(
                            "error getting the render node for the primary GPU; proceeding anyway"
                        );
                        primary_node
                    });

                Ok::<_, anyhow::Error>((primary_node, primary_render_node))
            })?;

        let mut node_path = String::new();
        if let Some(path) = primary_render_node.dev_path() {
            write!(node_path, "{path:?}").unwrap();
        } else {
            write!(node_path, "{primary_render_node}").unwrap();
        }
        info!("using as the render node: {node_path}");

        let disable_idle_drm_device_suspend = config.borrow().debug.disable_idle_drm_device_suspend;

        Ok(Self {
            config,
            session,
            udev_dispatcher,
            libinput,
            gpu_manager,
            primary_node,
            primary_render_node,
            ignored_nodes: HashSet::new(),
            devices: HashMap::new(),
            retired_lease_states: HashMap::new(),
            pending_device_inits: HashMap::new(),
            next_pending_init_generation: 0,
            gpu_power: HashMap::new(),
            disable_idle_drm_device_suspend,
            system_pm: SystemPmState::Running,
            gpu_gate: GpuGate::new(),
            quiesce_timer: None,
            inhibitor_fd: None,
            dmabuf_global: None,
            debug_tint: false,
            ipc_outputs: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    fn cancel_gpu_work(&mut self, niri: &mut Niri) {
        niri.startup_focus_pending = false;
        for device in self.devices.values_mut() {
            if let Some(retry) = device.connector_scan_retry.take() {
                niri.event_loop.remove(retry);
            }
            device.last_scan.pause(
                self.gpu_power.get(&device.power_key).map(|p| p.state),
                device.drm_scanner.connectors().values().map(|c| c.state()),
            );
        }

        for power in self.gpu_power.values_mut() {
            if let Some(token) = power.suspend_timer.take() {
                niri.event_loop.remove(token);
            }
            if let Some(token) = power.wakeup_timer.take() {
                niri.event_loop.remove(token);
            }
            if let PowerState::WakingUp { .. } = power.state {
                power.state = PowerState::Suspended;
            }
            *power.wakeup_state.lock().unwrap_or_else(|e| e.into_inner()) = WakeupState::Cancelled;
        }

        for mut pending in self.pending_device_inits.drain().map(|(_, v)| v) {
            pending.cancel(&niri.event_loop);
        }
    }

    fn gpu_access_allowed(&self) -> bool {
        self.system_pm == SystemPmState::Running && self.session.is_active()
    }

    #[cfg(feature = "dbus")]
    pub(super) fn on_prepare_for_sleep(&mut self, niri: &mut Niri, start: bool) {
        if start {
            info!("preparing GPUs for sleep");
            self.system_pm = SystemPmState::Quiescing;
            self.gpu_gate.pm_generation.fetch_add(1, Ordering::SeqCst);
            self.gpu_gate.open_allowed.store(false, Ordering::SeqCst);

            self.cancel_gpu_work(niri);

            if let Some(token) = self.quiesce_timer.take() {
                niri.event_loop.remove(token);
            }

            if self.gpu_gate.active_access_guards.load(Ordering::SeqCst) == 0 {
                self.inhibitor_fd = None;
                self.system_pm = SystemPmState::Suspended;
            } else {
                let active_guards = self.gpu_gate.active_access_guards.clone();
                let start = std::time::Instant::now();
                let timeout = Duration::from_secs(4);

                match niri.event_loop.insert_source(
                    Timer::from_duration(Duration::from_millis(20)),
                    move |_, _, state| {
                        let Some(tty) = state.backend.tty_checked() else {
                            return TimeoutAction::Drop;
                        };
                        if tty.system_pm != SystemPmState::Quiescing {
                            tty.quiesce_timer = None;
                            return TimeoutAction::Drop;
                        }
                        if active_guards.load(Ordering::SeqCst) == 0 {
                            debug!("secondary GPU access drained before sleep");
                            tty.inhibitor_fd = None;
                            tty.system_pm = SystemPmState::Suspended;
                            tty.quiesce_timer = None;
                            TimeoutAction::Drop
                        } else if start.elapsed() >= timeout {
                            warn!("secondary GPU background access drain timed out during quiesce");
                            tty.inhibitor_fd = None;
                            tty.system_pm = SystemPmState::Suspended;
                            tty.quiesce_timer = None;
                            TimeoutAction::Drop
                        } else {
                            TimeoutAction::ToDuration(Duration::from_millis(20))
                        }
                    },
                ) {
                    Ok(token) => {
                        self.quiesce_timer = Some(token);
                    }
                    Err(err) => {
                        warn!("failed to schedule GPU quiesce timer: {err:?}");
                        self.inhibitor_fd = None;
                        self.system_pm = SystemPmState::Suspended;
                    }
                }
            }
        } else {
            info!("resuming GPUs after sleep");
            self.system_pm = SystemPmState::Running;
            self.gpu_gate.pm_generation.fetch_add(1, Ordering::SeqCst);

            if let Some(token) = self.quiesce_timer.take() {
                niri.event_loop.remove(token);
            }
            self.inhibitor_fd = None;

            self.gpu_gate
                .open_allowed
                .store(self.session.is_active(), Ordering::SeqCst);

            if self.session.is_active() {
                self.refresh_devices(niri);
            }
        }
    }

    #[cfg(feature = "dbus")]
    pub(crate) fn set_sleep_inhibitor(&mut self, fd: Option<std::os::fd::OwnedFd>) {
        if self.system_pm == SystemPmState::Running {
            self.inhibitor_fd = fd;
        }
    }

    pub fn init(&mut self, niri: &mut Niri) {
        // If the session is inactive, skip initialization because we won't be able to do much with
        // the devices anyway. We'll get ActivateSession and add the devices there instead.
        //
        // This can happen when starting niri while having a different TTY active (e.g. via tmux).
        if !self.session.is_active() {
            return;
        }

        // Initialize the ignored nodes.
        self.ignored_nodes = self.compute_ignored_nodes();

        let udev = self.udev_dispatcher.clone();
        let udev = udev.as_source_ref();

        // Initialize the primary node first as later nodes might depend on the primary render node
        // being available.
        if let Some((primary_device_id, primary_device_path)) = udev
            .device_list()
            .find(|&(device_id, _)| device_id == self.primary_node.dev_id())
        {
            if let Err(err) = self.device_added(primary_device_id, primary_device_path, niri, false)
            {
                warn!(
                    "error adding primary node device, display-only devices may not work: {err:?}"
                );
            }
        } else {
            warn!("primary node is missing, display-only devices may not work");
        };

        for (device_id, path) in udev.device_list() {
            if device_id == self.primary_node.dev_id() {
                continue;
            }

            if let Err(err) = self.device_added(device_id, path, niri, false) {
                warn!("error adding device: {err:?}");
            }
        }

        niri.startup_focus_pending = self.has_pending_outputs();
    }

    pub(crate) fn has_pending_outputs(&self) -> bool {
        // Failed devices without a retry stay registered until the next hotplug.
        self.pending_device_inits
            .values()
            .any(|init| init.timer_token.is_some())
            || self
                .devices
                .values()
                .any(|dev| dev.connector_scan_retry.is_some())
    }

    fn on_udev_event(&mut self, niri: &mut Niri, event: UdevEvent) {
        let _span = tracy_client::span!("Tty::on_udev_event");

        if !self.gpu_access_allowed() {
            for (node, device) in &mut self.devices {
                device.last_scan.on_paused_udev(node.dev_id(), &event);
            }
            debug!("deferring {event:?} while GPU access is paused");
            return;
        }

        match event {
            UdevEvent::Added { device_id, path } => {
                // A new GPU belongs to a later hotplug, not the initial output selection.
                if niri.startup_focus_pending
                    && !self
                        .pending_device_inits
                        .keys()
                        .chain(self.devices.keys())
                        .any(|node| node.dev_id() == device_id)
                {
                    niri.startup_focus_pending = false;
                }

                // Recompute ignored nodes to resolve symlinks (like /dev/dri/by-path/...) to their
                // new underlying device IDs.
                self.ignored_nodes = self.compute_ignored_nodes();

                if let Err(err) = self.device_added(device_id, &path, niri, false) {
                    warn!("error adding device: {err:?}");
                }
            }
            UdevEvent::Changed { device_id } => self.device_changed(device_id, niri),
            UdevEvent::Removed { device_id } => self.device_removed(device_id, niri),
        }
    }

    fn on_session_event(&mut self, niri: &mut Niri, event: SessionEvent) {
        let _span = tracy_client::span!("Tty::on_session_event");

        match event {
            SessionEvent::PauseSession => {
                debug!("pausing session");

                // We won't receive key or button releases for whatever is held down while the
                // session is paused, so forget about all of it.
                //
                // Slightly cursed to do from an idle... But we don't have State here conveniently,
                // and it should be fine to delay this until the loop callback.
                niri.event_loop
                    .insert_idle(|state| state.release_held_inputs(InputTime::now()));

                self.gpu_gate.open_allowed.store(false, Ordering::SeqCst);
                self.cancel_gpu_work(niri);
                self.libinput.suspend();

                for device in self.devices.values_mut() {
                    if !device.drm.is_active() {
                        continue;
                    }
                    device.drm.pause();

                    if let Some(lease_state) = &mut device.drm_lease_state {
                        lease_state.suspend();
                        device.lease_suspended = true;
                    }
                }
            }
            SessionEvent::ActivateSession => {
                debug!("resuming session");

                if self.system_pm == SystemPmState::Running {
                    self.gpu_gate.open_allowed.store(true, Ordering::SeqCst);
                }

                if self.libinput.resume().is_err() {
                    warn!("error resuming libinput");
                }

                if self.system_pm == SystemPmState::Running {
                    self.refresh_devices(niri);
                }
            }
        }
    }

    fn refresh_devices(&mut self, niri: &mut Niri) {
        // While the session was suspended, GPUs could have been added, so
        // /dev/dri/by-path/... symlinks need to be re-resolved.
        self.ignored_nodes = self.compute_ignored_nodes();

        let mut device_list = self
            .udev_dispatcher
            .as_source_ref()
            .device_list()
            .map(|(device_id, path)| (device_id, path.to_owned()))
            .collect::<HashMap<_, _>>();

        let mut remaining_devices = Vec::new();
        let mut removed_devices = Vec::new();
        for (&node, device) in &self.devices {
            if device.last_scan.take_device_for_resume(
                node.dev_id(),
                self.ignored_nodes.contains(&node),
                &mut device_list,
            ) {
                remaining_devices.push(node);
            } else {
                removed_devices.push(node);
            }
        }

        for node in removed_devices {
            self.device_removed(node.dev_id(), niri);
        }

        let force_disable = self
            .config
            .borrow()
            .debug
            .force_disable_connectors_on_resume;
        let mut waking = HashSet::new();
        for node in remaining_devices {
            let key = self.gpu_power_key(node);
            let is_suspended = self
                .gpu_power
                .get_mut(&key)
                .map(|power| {
                    if matches!(power.state, PowerState::Failed { .. }) {
                        power.state = PowerState::Suspended;
                    }
                    power.state == PowerState::Suspended
                        || matches!(power.state, PowerState::WakingUp { .. })
                })
                .unwrap_or(false);

            if is_suspended {
                let scan = &self.devices[&node].last_scan;
                if scan.needs_resume_probe(force_disable) && waking.insert(key) {
                    self.reset_wakeup_state_by_key(niri, key, false);
                    if self.start_gpu_wakeup(niri, node, false).is_err() {
                        warn!("couldn't resume secondary GPU {node:?}");
                    }
                }
                continue;
            }

            if self.activate_device(node).is_err() {
                continue;
            }

            self.scan_device_with_retry(node, niri, true);
        }

        // Add new devices.
        //
        // Add the primary node first as later nodes might depend on the primary render
        // node being available.
        let primary_device_id = self.primary_node.dev_id();
        let primary_device_path = device_list.remove(&primary_device_id);
        let primary = primary_device_path.map(|path| (primary_device_id, path));

        for (device_id, path) in primary.into_iter().chain(device_list) {
            if let Err(err) = self.device_added(device_id, &path, niri, false) {
                warn!("error adding device: {err:?}");
            }
        }

        self.apply_output_config(niri, false);

        niri.notify_activity();
        niri.monitors_active = true;
        self.set_monitors_active(true);
        niri.queue_redraw_all();
    }

    fn restore_device_properties(&mut self, node: DrmNode) {
        // Apply pending gamma changes and restore our existing gamma.
        let Some(device) = self.devices.get_mut(&node) else {
            return;
        };
        for surface in device.surfaces.values_mut() {
            if let Ok(mut props) = ConnectorProperties::try_new(&device.drm, surface.connector) {
                let max_bpc = self
                    .config
                    .borrow()
                    .outputs
                    .find(&surface.name)
                    .and_then(|o| o.max_bpc);
                set_connector_properties(&mut props, max_bpc, true);
            } else {
                warn!("failed to get connector properties");
            }

            if let Some(gamma_props) = &mut surface.gamma_props {
                if let Some(ramp) = surface.pending_gamma_change.take() {
                    if let Err(err) = gamma_props.set_gamma(&device.drm, ramp) {
                        warn!("error applying pending gamma change: {err:?}");
                    }
                } else if let Err(err) = gamma_props.restore_gamma(&device.drm) {
                    warn!("error restoring gamma: {err:?}");
                }
            }
        }
    }

    fn start_pending_init(
        &mut self,
        niri: &mut Niri,
        node: DrmNode,
        path: &Path,
        hotplug: WakeHotplug,
    ) -> anyhow::Result<()> {
        if !self.gpu_access_allowed() || self.ignored_nodes.contains(&node) {
            return Ok(());
        }

        self.next_pending_init_generation =
            self.next_pending_init_generation.wrapping_add(1).max(1);
        let generation = self.next_pending_init_generation;
        let pending = PendingDeviceInit::new(generation, hotplug);
        let wakeup_state = pending.wakeup_state.clone();
        self.pending_device_inits.insert(node, pending);

        let render_target = node
            .node_with_type(NodeType::Render)
            .and_then(Result::ok)
            .and_then(|rn| rn.dev_path().map(|path| (path, rn.dev_id())));
        if let Some((render_path, expected_dev_id)) = render_target {
            spawn_gpu_wakeup_thread(
                render_path,
                expected_dev_id,
                generation,
                self.gpu_gate.pm_generation.load(Ordering::SeqCst),
                self.gpu_gate.clone(),
                wakeup_state,
            );
        } else {
            *wakeup_state.lock().unwrap_or_else(|e| e.into_inner()) =
                WakeupState::WokenNoFd { generation };
        }

        if let Err(err) =
            self.schedule_pending_init(niri, node, path, Timer::from_duration(wakeup_retry_delay()))
        {
            self.remove_pending_device_init(niri, &node);
            return Err(err);
        }
        Ok(())
    }

    fn device_added(
        &mut self,
        device_id: dev_t,
        path: &Path,
        niri: &mut Niri,
        is_retry: bool,
    ) -> anyhow::Result<()> {
        debug!("adding device: {device_id} {path:?}");

        let node = DrmNode::from_dev_id(device_id)?;

        // Only consider primary node on udev event
        // https://gitlab.freedesktop.org/wlroots/wlroots/-/commit/768fbaad54027f8dd027e7e015e8eeb93cb38c52
        if node.ty() != NodeType::Primary {
            debug!("not a primary node, skipping");
            return Ok(());
        }

        if self.ignored_nodes.contains(&node) {
            debug!("node is ignored, skipping");
            return Ok(());
        }

        if self.devices.contains_key(&node) {
            debug!("device {node:?} already exists, skipping duplicate add");
            self.remove_pending_device_init(niri, &node);
            return Ok(());
        }

        let early_render_node = if node == self.primary_node {
            node.node_with_type(NodeType::Render).and_then(Result::ok)
        } else {
            None
        };
        self.prime_gpu_power_state(node, early_render_node);

        if !is_retry && node != self.primary_node {
            if let Some(pending) = self.pending_device_inits.get(&node) {
                if !matches!(pending.state, PowerState::Failed { retry_at, .. } if Instant::now() >= retry_at)
                {
                    return Ok(());
                }
                self.remove_pending_device_init(niri, &node);
            }
            if self
                .gpu_power
                .get(&self.gpu_power_key(node))
                .is_some_and(|power| matches!(power.state, PowerState::WakingUp { .. }))
            {
                return Ok(());
            }
            return self.start_pending_init(niri, node, path, WakeHotplug::Listen);
        }

        let _span = tracy_client::span!("Tty::device_added");

        let open_flags = OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK;
        let fd = {
            let _span = tracy_client::span!("LibSeatSession::open");
            self.session.open(path, open_flags)
        }?;
        let raw_device_fd = DeviceFd::from(fd);
        let device_fd = DrmDeviceFd::new(raw_device_fd.clone());

        let (drm, drm_notifier) = match DrmDevice::new(device_fd.clone(), false) {
            Ok(res) => res,
            Err(err) => {
                return_device_fd(&mut self.session, device_fd, raw_device_fd);
                return Err(err.into());
            }
        };

        let gbm = match GbmDevice::new(device_fd.device_fd()) {
            Ok(res) => res,
            Err(err) => {
                drop(drm_notifier);
                drop(drm);
                return_device_fd(&mut self.session, device_fd, raw_device_fd);
                return Err(err.into());
            }
        };

        let discovered_render_node = node.node_with_type(NodeType::Render).and_then(Result::ok);
        let keep_renderer = node == self.primary_node
            || self.config.borrow().debug.disable_idle_drm_device_suspend
            || self
                .gpu_power
                .get(&node)
                .is_some_and(|power| power.disable_suspend_due_to_nvidia_vram);
        let render_node = if keep_renderer {
            match self.register_renderer(node, &gbm) {
                Ok(render_node) => render_node,
                Err(err) => {
                    debug!("failed to initialize renderer for {node:?}: {err:?}");
                    None
                }
            }
        } else {
            None
        };
        if node == self.primary_node && render_node.is_none() {
            drop(drm_notifier);
            drop(drm);
            drop(gbm);
            return_device_fd(&mut self.session, device_fd, raw_device_fd);
            bail!("no renderer available for the primary DRM device");
        }

        if render_node == Some(self.primary_render_node) && self.dmabuf_global.is_none() {
            let render_node = self.primary_render_node;
            debug!("initializing the primary renderer");

            let mut renderer = match self.gpu_manager.single_renderer(&render_node) {
                Ok(renderer) => renderer,
                Err(err) => {
                    self.gpu_manager.as_mut().remove_node(&render_node);
                    drop(drm_notifier);
                    drop(drm);
                    drop(gbm);
                    self.sync_gpu_manager_devices();
                    return_device_fd(&mut self.session, device_fd, raw_device_fd);
                    return Err(anyhow::Error::from(err).context("error creating renderer"));
                }
            };

            if let Err(err) = renderer.bind_wl_display(&niri.display_handle) {
                // wl_drm is on its way out so this is expected on most modern distros.
                trace!("error binding legacy EGL to wl_display: {err}");
            } else {
                debug!("bound legacy EGL to wl_display");
            }

            let gles_renderer = renderer.as_gles_renderer();
            resources::init(gles_renderer);
            shaders::init(gles_renderer);

            let config = self.config.borrow();
            if let Some(src) = config.animations.window_resize.custom_shader.as_deref() {
                shaders::set_custom_resize_program(gles_renderer, Some(src));
            }
            if let Some(src) = config.animations.window_close.custom_shader.as_deref() {
                shaders::set_custom_close_program(gles_renderer, Some(src));
            }
            if let Some(src) = config.animations.window_open.custom_shader.as_deref() {
                shaders::set_custom_open_program(gles_renderer, Some(src));
            }
            drop(config);

            niri.update_shaders();

            // Create the dmabuf global.
            let primary_formats = renderer.dmabuf_formats();
            let default_feedback =
                match DmabufFeedbackBuilder::new(render_node.dev_id(), primary_formats.clone())
                    .build()
                    .context("error building default dmabuf feedback")
                {
                    Ok(fb) => fb,
                    Err(err) => {
                        drop(renderer);
                        self.gpu_manager.as_mut().remove_node(&render_node);
                        drop(drm_notifier);
                        drop(drm);
                        drop(gbm);
                        self.sync_gpu_manager_devices();
                        return_device_fd(&mut self.session, device_fd, raw_device_fd);
                        return Err(err);
                    }
                };
            let dmabuf_global = niri
                .dmabuf_state
                .create_global_with_default_feedback::<State>(
                    &niri.display_handle,
                    &default_feedback,
                );
            assert!(self.dmabuf_global.replace(dmabuf_global).is_none());

            // Update the dmabuf feedbacks for all surfaces.
            for (node, device) in self.devices.iter_mut() {
                for surface in device.surfaces.values_mut() {
                    match surface_dmabuf_feedback(
                        &surface.compositor,
                        primary_formats.clone(),
                        self.primary_render_node,
                        device.render_node,
                        *node,
                    ) {
                        Ok(feedback) => {
                            surface.dmabuf_feedback = Some(feedback);
                        }
                        Err(err) => {
                            warn!("error building dmabuf feedback: {err:?}");
                        }
                    }
                }
            }
        }

        let token = niri
            .event_loop
            .insert_source(drm_notifier, move |event, meta, state| {
                let tty = state.backend.tty();
                match event {
                    DrmEvent::VBlank(crtc) => {
                        let meta = meta.expect("VBlank events must have metadata");
                        tty.on_vblank(&mut state.niri, node, crtc, meta);
                    }
                    DrmEvent::Error(error) => warn!("DRM error: {error}"),
                };
            })
            .unwrap();

        let drm_lease_state = if self.retired_lease_states.contains_key(&node) {
            // Smithay routes lease destruction by node and kernel lease ID. Both can be
            // reused, so don't publish another lease global while old objects can still exist.
            warn!("DRM leasing for re-added device {node} requires restarting niri");
            None
        } else {
            DrmLeaseState::new::<State>(&niri.display_handle, &node)
                .map_err(|err| warn!("error initializing DRM leasing for {node}: {err:?}"))
                .ok()
        };

        let power_key = discovered_render_node.or(render_node).unwrap_or(node);
        self.migrate_and_prepare_gpu_power_state(niri, node, power_key);

        let device = OutputDevice {
            token,
            connector_scan_retry: None,
            last_scan: ConnectorScan::Unavailable,
            pending_cleanup: None,
            power_key,
            render_node,
            drm,
            gbm,
            drm_scanner: DrmScanner::new(),
            surfaces: HashMap::new(),
            known_crtcs: HashMap::new(),
            drm_lease_state,
            lease_suspended: false,
            active_leases: Vec::new(),
            non_desktop_connectors: HashSet::new(),
        };
        match self.devices.entry(node) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(device);
            }
            std::collections::hash_map::Entry::Occupied(_) => {
                if let Some(render_node) = render_node {
                    self.gpu_manager.as_mut().remove_node(&render_node);
                }
                niri.event_loop.remove(device.token);
                drop(device); // Drop DRM and GBM before closing the fd.
                self.sync_gpu_manager_devices();
                return_device_fd(&mut self.session, device_fd, raw_device_fd);
                bail!("device {node:?} was unexpectedly already present in self.devices");
            }
        }

        if self.scan_device_with_retry(node, niri, true) {
            self.apply_output_config(niri, false);
        }
        Ok(())
    }

    fn scan_device_with_retry(&mut self, node: DrmNode, niri: &mut Niri, cleanup: bool) -> bool {
        let Some(device) = self.devices.get_mut(&node) else {
            return false;
        };
        let registration = device.token;

        // A hotplug can overtake the rescan scheduled by a VT switch.
        if cleanup {
            device.pending_cleanup = Some(PendingCleanup::Resume);
        }
        if let Some(retry) = device.connector_scan_retry.take() {
            niri.event_loop.remove(retry);
        }
        if !device.drm.is_active() {
            device.last_scan = ConnectorScan::Unavailable;
            self.check_suspend_device(niri, node);
            return false;
        }

        let scanned = self.scan_device(node, niri);
        if scanned && self.devices[&node].last_scan.is_complete() {
            return true;
        }

        match schedule_connector_scan_retry(
            &niri.event_loop,
            Timer::from_duration(wakeup_retry_delay()),
            registration,
            move |state| {
                let tty = state.backend.tty_checked()?;
                tty.devices.get(&node).map(|device| device.token)
            },
            move |state| {
                let Some(tty) = state.backend.tty_checked() else {
                    return;
                };
                let Some(device) = tty.devices.get_mut(&node) else {
                    return;
                };
                device.connector_scan_retry = None;
                let power_key = device.power_key;
                if !tty.gpu_access_allowed()
                    || tty
                        .gpu_power
                        .get(&power_key)
                        .is_some_and(|power| power.state != PowerState::Active)
                {
                    return;
                }

                if tty.scan_device(node, &mut state.niri) {
                    tty.apply_output_config(&mut state.niri, false);
                } else {
                    tty.check_suspend_device(&mut state.niri, node);
                }
            },
        ) {
            Ok(timer) => {
                if let Some(device) = self.devices.get_mut(&node) {
                    device.connector_scan_retry = Some(timer);
                }
            }
            Err(err) => {
                warn!("could not schedule connector rescan for {node:?}: {err:?}");
                self.check_suspend_device(niri, node);
            }
        }
        // Other connectors on the same GPU may already have usable modes.
        scanned
    }

    pub(crate) fn check_suspend_device(&mut self, niri: &mut Niri, node: DrmNode) {
        if !self.gpu_access_allowed() {
            return;
        }

        let key = self.gpu_power_key(node);
        let should_suspend = node != self.primary_node
            && self
                .gpu_power
                .get(&key)
                .map(|power| power.state == PowerState::Active)
                .unwrap_or(false)
            && can_suspend_gpu(self, node);

        let Some(power) = self.gpu_power.get_mut(&key) else {
            return;
        };

        match power.update_suspend_timer(
            &niri.event_loop,
            should_suspend,
            move |_, _, state| {
                let Some(tty) = state.backend.tty_checked() else {
                    return TimeoutAction::Drop;
                };

                if let Some(power) = tty.gpu_power.get_mut(&key) {
                    power.suspend_timer = None;
                }

                let Some(node) = tty.find_device_for_power_key(key) else {
                    debug!("secondary GPU timer fired for key {key:?}, but no active primary devices share it; ignoring suspend");
                    return TimeoutAction::Drop;
                };

                if !tty.gpu_access_allowed() {
                    return TimeoutAction::Drop;
                }

                if !can_suspend_gpu(tty, node) {
                    return TimeoutAction::Drop;
                }

                if node == tty.primary_node {
                    warn!("attempted to suspend primary node; skipping suspend");
                    return TimeoutAction::Drop;
                }

                tty.cancel_gpu_power_timers_by_key(&mut state.niri, key);

                // Release stale KMS resources before leaving the GPU idle.
                for (dev_node, device) in &tty.devices {
                    if device.power_key == key && device.last_scan.is_complete() {
                        if let Err(err) = device.cleanup_mismatching_resources(&|_, _| true) {
                            warn!(
                                "error disabling CRTCs prior to secondary GPU suspend on {dev_node:?}: {err:?}"
                            );
                            tty.check_suspend_device(&mut state.niri, node);
                            return TimeoutAction::Drop;
                        }
                    }
                }

                tty.release_idle_renderers(key);

                if let Some(power) = tty.gpu_power.get_mut(&key) {
                    power.state = PowerState::Suspended;
                    power.resume_attempts = 0;
                    *power.wakeup_state.lock().unwrap_or_else(|e| e.into_inner()) =
                        WakeupState::Cancelled;
                }

                debug!("secondary GPU {node:?} timer up, suspending");

                TimeoutAction::Drop
            },
        ) {
            Ok(true) => {
                debug!("secondary GPU {node:?} idle, suspending in {SUSPEND_TIMEOUT_SECS}s");
            }
            Ok(false) => (),
            Err(err) => error!("couldn't set suspend timer for GPU {node:?}: {err:?}"),
        }
    }

    fn activate_device(&mut self, node: DrmNode) -> anyhow::Result<()> {
        let device = self.devices.get_mut(&node).context("missing DRM device")?;
        // Some drivers require a full reset after switching VTs.
        let force_disable = self
            .config
            .borrow()
            .debug
            .force_disable_connectors_on_resume;
        device.drm.activate(force_disable).inspect_err(|err| {
            warn!("error activating DRM device {node:?}: {err:?}");
        })?;
        if device.lease_suspended {
            if let Some(lease_state) = &mut device.drm_lease_state {
                lease_state.resume::<State>();
            }
            device.lease_suspended = false;
        }
        Ok(())
    }

    fn resume_device(
        &mut self,
        niri: &mut Niri,
        node: DrmNode,
        retry_failed: bool,
    ) -> Result<(), ()> {
        let key = self.gpu_power_key(node);
        // A rescan alone isn't activity. Reconcile the timer after applying the outputs.
        if let Some(power) = self.gpu_power.get(&key) {
            if power.state != PowerState::Active {
                if power
                    .state
                    .should_wake_for_output(Instant::now(), retry_failed)
                {
                    self.start_gpu_wakeup(niri, node, false)?;
                }
                return Err(());
            }
        }

        if self
            .devices
            .get(&node)
            .is_some_and(|device| !device.drm.is_active())
            && self.activate_device(node).is_err()
        {
            return Err(());
        }
        Ok(())
    }

    fn device_changed(&mut self, device_id: dev_t, niri: &mut Niri) {
        debug!("device changed: {device_id}");

        let Ok(node) = DrmNode::from_dev_id(device_id) else {
            warn!("error creating DrmNode");
            return;
        };
        if node.ty() != NodeType::Primary || self.ignored_nodes.contains(&node) {
            return;
        }

        if !self.devices.contains_key(&node) {
            if let Some(pending) = self.pending_device_inits.get_mut(&node) {
                let now = Instant::now();
                let Some(at) = pending.state.hotplug_wakeup_at(now) else {
                    return;
                };
                if at > now {
                    if pending.timer_token.is_none() {
                        if let Some(path) = node.dev_path() {
                            if let Err(err) = self.schedule_pending_init(
                                niri,
                                node,
                                &path,
                                Timer::from_deadline(at),
                            ) {
                                error!("failed to schedule GPU init retry for {node:?}: {err:?}");
                            }
                        }
                    }
                    return;
                }
                self.remove_pending_device_init(niri, &node);
            }
            if let Some(path) = node.dev_path() {
                if let Err(err) = self.device_added(device_id, &path, niri, false) {
                    warn!("error adding device: {err:?}");
                }
            } else {
                warn!("unknown device");
            }
            return;
        }

        let key = self.gpu_power_key(node);
        if let Some(power) = self.gpu_power.get_mut(&key) {
            let now = Instant::now();
            if let Some(at) = power.state.hotplug_wakeup_at(now) {
                if at <= now {
                    let _ = self.start_gpu_wakeup(niri, node, false);
                } else if power.wakeup_timer.is_none() {
                    let _ = self.schedule_wakeup_check(niri, key, Timer::from_deadline(at));
                }
                return;
            }
            if power.state != PowerState::Active {
                return;
            }
        }

        if self.resume_device(niri, node, false).is_ok()
            && self.scan_device_with_retry(node, niri, false)
        {
            self.apply_output_config(niri, false);
        }
    }

    fn scan_device(&mut self, node: DrmNode, niri: &mut Niri) -> bool {
        let Some(device) = self.devices.get_mut(&node) else {
            return false;
        };

        device.last_scan = ConnectorScan::Unavailable;
        if !device.drm.is_active() {
            return false;
        }

        // DrmScanner will preserve any existing connector-CRTC mapping.
        let probe = ConnectorProbe {
            drm: &device.drm,
            unreadable: RefCell::default(),
        };
        let scan_result = match device.drm_scanner.scan_connectors(&probe) {
            Ok(x) => x,
            Err(err) => {
                warn!("error scanning connectors on {node}: {err:?}");
                return false;
            }
        };
        let unreadable = probe.unreadable.into_inner();
        if !unreadable.is_empty() {
            warn!("could not read connectors {unreadable:?} on {node}");
        }
        device.last_scan = ConnectorScan::Scanned { unreadable };

        let mut added = Vec::new();
        let mut removed = Vec::new();
        for event in scan_result {
            match event {
                DrmScanEvent::Connected {
                    connector,
                    crtc: Some(crtc),
                } => {
                    let connector_name = format_connector_name(&connector);
                    let name = make_output_name(&device.drm, connector.handle(), connector_name);
                    debug!(
                        "new connector: {} \"{}\"",
                        &name.connector,
                        name.format_make_model_serial(),
                    );

                    // Assign an id to this crtc.
                    let id = OutputId::next();
                    added.push((crtc, CrtcInfo { id, name }));
                }
                DrmScanEvent::Disconnected {
                    crtc: Some(crtc), ..
                } => {
                    removed.push(crtc);
                }
                // Emitted when the list of connector modes changes at runtime.
                //
                // Some devices, notably USB-C docks with DP-MST/alt-mode, report Connected before
                // the EDID has been read, with an empty mode list. Then, at a later point, the
                // modes will be populated, at which point we'll get this Changed event.
                DrmScanEvent::Changed {
                    connector,
                    crtc: Some(crtc),
                } => {
                    let connector_name = format_connector_name(&connector);
                    let name = make_output_name(&device.drm, connector.handle(), connector_name);
                    debug!(
                        "connector changed: {} \"{}\"",
                        &name.connector,
                        name.format_make_model_serial(),
                    );

                    if !device.known_crtcs.contains_key(&crtc) {
                        // I guess this can happen if the connector initially wasn't mapped to a
                        // CRTC but then got mapped before being changed.
                        warn!("changed connector missing from known crtcs");
                    }

                    // We don't actually need to do anything here; on_output_config_changed() will
                    // take care of picking a new mode if needed.
                }
                _ => (),
            }
        }

        for crtc in &removed {
            self.connector_disconnected(niri, node, *crtc);
        }

        let Some(device) = self.devices.get_mut(&node) else {
            error!("device disappeared");
            return false;
        };

        for crtc in &removed {
            if device.known_crtcs.remove(crtc).is_none() {
                error!("output ID missing for disconnected crtc: {crtc:?}");
            }
        }

        for (crtc, mut info) in added {
            // Make/model/serial can match exactly between different physical monitors. This doesn't
            // happen often, but our Layout does not support such duplicates and will panic.
            //
            // As a workaround, search for duplicates, and unname the new connectors if one is
            // found. Connector names are always unique.
            let name = &mut info.name;
            let formatted = name.format_make_model_serial_or_connector();
            for info in self.devices.values().flat_map(|d| d.known_crtcs.values()) {
                if info.name.matches(&formatted) {
                    let connector = mem::take(&mut name.connector);
                    warn!(
                        "new connector {connector} duplicates make/model/serial \
                         of existing connector {}, unnaming",
                        info.name.connector,
                    );
                    *name = OutputName {
                        connector,
                        make: None,
                        model: None,
                        serial: None,
                    };
                    break;
                }
            }

            // Insert it right away so next added connector will check against this one too.
            let device = self.devices.get_mut(&node).unwrap();
            device.known_crtcs.insert(crtc, info);
        }

        // Do not disable CRTCs on the basis of missing or stale connector data.
        let device = self.devices.get_mut(&node).unwrap();
        if !removed.is_empty() {
            device
                .pending_cleanup
                .get_or_insert(PendingCleanup::Disconnect);
        }
        if !device.last_scan.is_complete() {
            return true;
        }
        if let Some(reason) = device.pending_cleanup.take() {
            let device = self.devices.get(&node).unwrap();

            // Follow the logic in on_output_config_changed().
            let disable_laptop_panels = self.should_disable_laptop_panels(niri.is_lid_closed);
            let should_disable = |conn: &str| disable_laptop_panels && is_laptop_panel(conn);

            let config = self.config.borrow();
            let disable_monitor_names = config.debug.disable_monitor_names;

            let should_be_off = |crtc, conn: &connector::Info| {
                let output_name = device.known_crtc_name(&crtc, conn, disable_monitor_names);

                let config = config
                    .outputs
                    .find(&output_name)
                    .cloned()
                    .unwrap_or_default();

                config.off || should_disable(&output_name.connector)
            };

            if let Err(err) = device.cleanup_mismatching_resources(&should_be_off) {
                warn!("error cleaning up connectors: {err:?}");
            }
            drop(config);

            let device = self.devices.get_mut(&node).unwrap();
            for surface in device.surfaces.values_mut() {
                // We aren't force-clearing the CRTCs, so we need to make the surfaces read the
                // updated state after a session resume. This also causes a full damage for the
                // next redraw.
                if let Err(err) = surface.compositor.reset_state() {
                    warn!("error resetting DrmCompositor state: {err:?}");
                }
                surface.compositor.reset_buffers();
            }

            if matches!(reason, PendingCleanup::Resume) {
                self.restore_device_properties(node);
            }
            // Cleanup can clear cursor and overlay planes even on surviving outputs.
            let outputs = niri
                .global_space
                .outputs()
                .filter(|output| {
                    output
                        .user_data()
                        .get::<TtyOutputState>()
                        .is_some_and(|s| s.node == node)
                })
                .cloned()
                .collect::<Vec<_>>();
            for output in outputs {
                niri.queue_redraw(&output);
            }
        }

        true
    }

    fn device_removed(&mut self, device_id: dev_t, niri: &mut Niri) {
        debug!("removing device: {device_id}");

        // The sysfs entry may already be gone when udev reports removal.
        let node = self
            .devices
            .keys()
            .chain(self.pending_device_inits.keys())
            .chain(self.gpu_power.keys())
            .copied()
            .find(|node| node.ty() == NodeType::Primary && node.dev_id() == device_id);
        let Some(node) = node else {
            debug!("ignoring removal of untracked device {device_id}");
            return;
        };

        let key = self.gpu_power_key(node);

        let Some(device) = self.devices.get_mut(&node) else {
            // Stop wakeup thread if udev removed device first.
            if self.pending_device_inits.contains_key(&node) {
                self.remove_pending_device_init(niri, &node);
                debug!("cancelled pending async GPU init for removed device {node:?}");
            } else {
                warn!("unknown device");
            }
            self.cancel_gpu_power_timers_by_key(niri, key);
            if let Some(power) = self.gpu_power.remove(&key) {
                *power.wakeup_state.lock().unwrap_or_else(|e| e.into_inner()) =
                    WakeupState::Cancelled;
            }
            return;
        };

        let crtcs: Vec<_> = device
            .drm_scanner
            .crtcs()
            .map(|(_info, crtc)| crtc)
            .collect();

        for crtc in crtcs {
            self.connector_disconnected(niri, node, crtc);
        }

        let mut device = self.devices.remove(&node).unwrap();
        if let Some(retry) = device.connector_scan_retry.take() {
            niri.event_loop.remove(retry);
        }
        let device_fd = device.drm.device_fd().device_fd();

        if self.find_device_for_power_key(key).is_none() {
            self.cancel_gpu_power_timers_by_key(niri, key);
            if let Some(power) = self.gpu_power.remove(&key) {
                *power.wakeup_state.lock().unwrap_or_else(|e| e.into_inner()) =
                    WakeupState::Cancelled;
            }
        }

        if let Some(mut lease_state) = device.drm_lease_state.take() {
            lease_state.disable_global::<State>();
            for (connector, _) in device.non_desktop_connectors.drain() {
                lease_state.withdraw_connector(connector);
            }
            device.active_leases.clear();
            self.retired_lease_states.insert(node, lease_state);
        }

        if let Some(render_node) = device.render_node {
            // Sometimes (Asahi DisplayLink), multiple primary nodes will correspond to the same
            // render node. In this case, we want to keep the render node active until the last
            // primary node that uses it is gone.
            let was_last = !self.devices.iter().any(|(other_node, other)| {
                *other_node != node && other.render_node == Some(render_node)
            });

            if was_last && render_node == self.primary_render_node {
                debug!("destroying the primary renderer");

                match self.gpu_manager.single_renderer(&self.primary_render_node) {
                    Ok(mut renderer) => renderer.unbind_wl_display(),
                    Err(err) => {
                        warn!("error creating renderer during device removal: {err}");
                    }
                }

                // Disable and destroy the dmabuf global.
                if let Some(global) = self.dmabuf_global.take() {
                    niri.dmabuf_state
                        .disable_global::<State>(&niri.display_handle, &global);
                    niri.event_loop
                        .insert_source(
                            Timer::from_duration(Duration::from_secs(10)),
                            move |_, _, state| {
                                state
                                    .niri
                                    .dmabuf_state
                                    .destroy_global::<State>(&state.niri.display_handle, global);
                                TimeoutAction::Drop
                            },
                        )
                        .unwrap();

                    // Clear the dmabuf feedbacks for all surfaces.
                    for device in self.devices.values_mut() {
                        for surface in device.surfaces.values_mut() {
                            surface.dmabuf_feedback = None;
                        }
                    }
                } else {
                    error!("dmabuf global was already missing");
                }
            }

            if was_last {
                self.gpu_manager.as_mut().remove_node(&render_node);
                // Drop the renderer before returning its fd to the seat.
                self.sync_gpu_manager_devices();
                self.update_dmabuf_feedbacks(niri);
            }
        }

        niri.event_loop.remove(device.token);

        self.refresh_ipc_outputs(niri);

        drop(device);

        match TryInto::<OwnedFd>::try_into(device_fd) {
            Ok(fd) => {
                if let Err(err) = self.session.close(fd) {
                    warn!("error closing DRM device fd: {err:?}");
                }
            }
            Err(_) => {
                error!("unable to close DRM device cleanly: fd has unexpected references");
            }
        }
    }

    fn register_renderer(
        &mut self,
        node: DrmNode,
        gbm: &GbmDevice<DeviceFd>,
    ) -> anyhow::Result<Option<DrmNode>> {
        let display = unsafe { EGLDisplay::new(gbm.clone())? };
        let egl_device = EGLDevice::device_for_display(&display)?;
        // Software renderers crash on dma-buf import.
        if egl_device.is_software() {
            return Ok(None);
        }

        let render_node = egl_device
            .try_get_render_node()
            .ok()
            .flatten()
            .unwrap_or(node);
        self.gpu_manager
            .as_mut()
            .add_node(render_node, gbm.clone())
            .context("error adding render node to GPU manager")?;
        Ok(Some(render_node))
    }

    fn ensure_secondary_renderer(&mut self, node: DrmNode) -> anyhow::Result<()> {
        let Some(device) = self.devices.get(&node) else {
            return Ok(());
        };
        // If a display-only device is already using the primary allocator, keep all its
        // surfaces on the same renderer until those surfaces are gone.
        if node == self.primary_node || device.render_node.is_some() || !device.surfaces.is_empty()
        {
            return Ok(());
        }

        let gbm = device.gbm.clone();
        let Some(render_node) = self.register_renderer(node, &gbm)? else {
            return Ok(());
        };
        if let Err(err) = self.gpu_manager.single_renderer(&render_node).map(drop) {
            if self
                .devices
                .values()
                .all(|device| device.render_node != Some(render_node))
            {
                self.gpu_manager.as_mut().remove_node(&render_node);
            }
            return Err(err).context("error creating secondary renderer");
        }
        self.devices.get_mut(&node).unwrap().render_node = Some(render_node);
        Ok(())
    }

    fn release_idle_renderers(&mut self, key: DrmNode) {
        let mut unused = HashSet::new();
        for device in self
            .devices
            .values_mut()
            .filter(|device| device.power_key == key)
        {
            if let Some(render_node) = device.render_node.take() {
                unused.insert(render_node);
            }
        }

        unused.retain(|&render_node| {
            self.devices
                .values()
                .all(|device| device.render_node != Some(render_node))
        });
        if unused.is_empty() {
            return;
        }
        for render_node in unused {
            self.gpu_manager.as_mut().remove_node(&render_node);
        }
        // Drop the cross-GPU copy buffers as well as the renderer.
        if let Err(err) = self.gpu_manager.invalidate_caches() {
            warn!("error clearing GPU caches: {err:?}");
        }
    }

    fn connector_connected(
        &mut self,
        niri: &mut Niri,
        node: DrmNode,
        connector: connector::Info,
        crtc: crtc::Handle,
    ) -> anyhow::Result<()> {
        let connector_name = format_connector_name(&connector);
        debug!("connecting connector: {connector_name}");

        let device = self.devices.get_mut(&node).context("missing device")?;

        let disable_monitor_names = self.config.borrow().debug.disable_monitor_names;
        let output_name = device.known_crtc_name(&crtc, &connector, disable_monitor_names);

        let non_desktop_prop = find_drm_property(&device.drm, connector.handle(), "non-desktop")
            .and_then(|(_, info, value)| info.value_type().convert_value(value).as_boolean())
            .unwrap_or(false);

        let config_drm_lease = self
            .config
            .borrow()
            .outputs
            .find(&output_name)
            .is_some_and(|o| o.drm_lease);

        if non_desktop_prop || config_drm_lease {
            debug!("output is non desktop");

            let description = output_name.format_description();
            if let Some(lease_state) = &mut device.drm_lease_state {
                lease_state.add_connector::<State>(connector.handle(), connector_name, description);
            }
            device
                .non_desktop_connectors
                .insert((connector.handle(), crtc));
            return Ok(());
        }

        let config = self
            .config
            .borrow()
            .outputs
            .find(&output_name)
            .cloned()
            .unwrap_or_default();

        for m in connector.modes() {
            trace!("{m:?}");
        }

        let mut mode = None;
        if let Some(modeline) = &config.modeline {
            match calculate_drm_mode_from_modeline(modeline) {
                Ok(x) => mode = Some(x),
                Err(err) => {
                    warn!("invalid custom modeline; falling back to advertised modes: {err:?}");
                }
            }
        }

        let (mode, fallback) = match mode {
            Some(x) => (x, false),
            None => pick_mode(&connector, config.mode).ok_or_else(|| anyhow!("no mode"))?,
        };

        if fallback {
            let target = config.mode.unwrap();
            warn!(
                "configured mode {}x{}{} could not be found, falling back to preferred",
                target.mode.width,
                target.mode.height,
                if let Some(refresh) = target.mode.refresh {
                    format!("@{refresh}")
                } else {
                    String::new()
                },
            );
        }

        debug!("picking mode: {mode:?}");

        // A display-only device can still work with buffers from the primary GPU.
        let renderer_error = self.ensure_secondary_renderer(node).err();
        if let Some(err) = &renderer_error {
            debug!("failed to initialize renderer for {node}: {err:?}");
        }
        let allocator_gbm = {
            let device = self.devices.get(&node).context("missing device")?;
            if device.render_node.is_some() {
                device.gbm.clone()
            } else {
                self.devices
                    .get(&self.primary_node)
                    .context("no primary allocator for display-only device")?
                    .gbm
                    .clone()
            }
        };
        let allocator = GbmAllocator::new(
            allocator_gbm,
            GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
        );
        let device = self.devices.get_mut(&node).unwrap();

        let mut orientation = None;
        if let Ok(mut props) = ConnectorProperties::try_new(&device.drm, connector.handle()) {
            set_connector_properties(&mut props, config.max_bpc, true);

            match props.get_panel_orientation() {
                Ok(x) => orientation = Some(x),
                Err(err) => {
                    trace!("couldn't get panel orientation: {err:?}");
                }
            }
        } else {
            warn!("failed to get connector properties");
        }

        let mut gamma_props = GammaProps::new(&device.drm, crtc)
            .map_err(|err| debug!("couldn't get gamma properties: {err:?}"))
            .ok();

        // Reset gamma in case it was set before.
        if let Some(gamma_props) = &mut gamma_props {
            if let Err(err) = gamma_props.set_gamma(&device.drm, None) {
                debug!("couldn't reset gamma: {err:?}");
            }
        }

        let surface = device
            .drm
            .create_surface(crtc, mode, &[connector.handle()])?;

        // Try to enable VRR if requested.
        match surface.vrr_supported(connector.handle()) {
            Ok(VrrSupport::Supported | VrrSupport::RequiresModeset) => {
                // Even if on-demand, we still disable it until later checks.
                let vrr = config.is_vrr_always_on();
                let word = if vrr { "enabling" } else { "disabling" };

                if let Err(err) = surface.use_vrr(vrr) {
                    warn!("error {} VRR: {err:?}", word);
                }
            }
            Ok(VrrSupport::NotSupported) => {
                if !config.is_vrr_always_off() {
                    warn!("cannot enable VRR because connector does not support it");
                }

                // Try to disable it anyway to work around a bug where resetting DRM state causes
                // vrr_capable to be reset to 0, potentially leaving VRR_ENABLED at 1.
                let _ = surface.use_vrr(false);
            }
            Err(err) => {
                warn!("error querying for VRR support: {err:?}");
            }
        }

        // Update the output mode.
        let (physical_width, physical_height) = connector.size().unwrap_or((0, 0));

        let output = Output::new(
            connector_name.clone(),
            PhysicalProperties {
                size: (physical_width as i32, physical_height as i32).into(),
                subpixel: connector.subpixel().into(),
                model: output_name.model.as_deref().unwrap_or("Unknown").to_owned(),
                make: output_name.make.as_deref().unwrap_or("Unknown").to_owned(),
                serial_number: output_name
                    .serial
                    .as_deref()
                    .unwrap_or("Unknown")
                    .to_owned(),
            },
        );

        let wl_mode = Mode::from(mode);
        output.change_current_state(Some(wl_mode), None, None, None);
        output.set_preferred(wl_mode);

        output
            .user_data()
            .insert_if_missing(|| TtyOutputState { node, crtc });
        output.user_data().insert_if_missing(|| output_name.clone());
        if let Some(x) = orientation {
            output.user_data().insert_if_missing(|| PanelOrientation(x));
        }

        let render_node = device.render_node.unwrap_or(self.primary_render_node);
        let renderer = self.gpu_manager.single_renderer(&render_node)?;
        let egl_context = renderer.as_ref().egl_context();
        let render_formats = egl_context.dmabuf_render_formats();

        // Filter out the CCS modifiers as they have increased bandwidth, causing some monitor
        // configurations to stop working.
        //
        // For display only devices, restrict to linear buffers for best compatibility.
        //
        // The invalid modifier attempt below should make this unnecessary in some cases, but it
        // would still be a bad idea to remove this until Smithay has some kind of full-device
        // modesetting test that is able to "downgrade" existing connector modifiers to get enough
        // bandwidth for a newly connected one.
        let supported_colors = if self.config.borrow().debug.disable_10bit_output {
            &SUPPORTED_COLOR_FORMATS[..]
        } else {
            &SUPPORTED_COLOR_FORMATS_10BIT[..]
        };

        let invalid_candidates =
            if device.render_node.is_none() {
                Some(supported_colors.iter().copied().map(|code| {
                    smithay::backend::allocator::Format {
                        code,
                        modifier: Modifier::Invalid,
                    }
                }))
            } else {
                None
            };

        let render_formats = render_formats
            .iter()
            .copied()
            .filter(|format| {
                if device.render_node.is_none() {
                    return format.modifier == Modifier::Linear;
                }

                let is_ccs = matches!(
                    format.modifier,
                    Modifier::I915_y_tiled_ccs
                    // I915_FORMAT_MOD_Yf_TILED_CCS
                    | Modifier::Unrecognized(0x100000000000005)
                    | Modifier::I915_y_tiled_gen12_rc_ccs
                    | Modifier::I915_y_tiled_gen12_mc_ccs
                    // I915_FORMAT_MOD_Y_TILED_GEN12_RC_CCS_CC
                    | Modifier::Unrecognized(0x100000000000008)
                    // I915_FORMAT_MOD_4_TILED_DG2_RC_CCS
                    | Modifier::Unrecognized(0x10000000000000a)
                    // I915_FORMAT_MOD_4_TILED_DG2_MC_CCS
                    | Modifier::Unrecognized(0x10000000000000b)
                    // I915_FORMAT_MOD_4_TILED_DG2_RC_CCS_CC
                    | Modifier::Unrecognized(0x10000000000000c)
                );

                !is_ccs
            })
            .chain(invalid_candidates.into_iter().flatten())
            .collect::<FormatSet>();

        let color_formats = supported_colors.iter().copied();

        // Create the compositor.
        let res = DrmCompositor::new(
            OutputModeSource::Auto(output.downgrade()),
            surface,
            None,
            allocator.clone(),
            GbmFramebufferExporter::new(device.gbm.clone(), device.render_node.into()),
            color_formats.clone(),
            // This is only used to pick a good internal format, so it can use the surface's render
            // formats, even though we only ever render on the primary GPU.
            render_formats.clone(),
            device.drm.cursor_size(),
            Some(device.gbm.clone()),
        );

        let mut compositor = match res {
            Ok(x) => x,
            Err(err) => {
                warn!("error creating DRM compositor, will try with invalid modifier: {err:?}");

                let mut invalid_render_formats = render_formats
                    .iter()
                    .copied()
                    .filter(|format| format.modifier == Modifier::Invalid)
                    .collect::<FormatSet>();

                if invalid_render_formats.indexset().is_empty() {
                    invalid_render_formats = supported_colors
                        .iter()
                        .copied()
                        .map(|code| smithay::backend::allocator::Format {
                            code,
                            modifier: Modifier::Invalid,
                        })
                        .collect::<FormatSet>();
                }

                // DrmCompositor::new() consumed the surface...
                let surface = device
                    .drm
                    .create_surface(crtc, mode, &[connector.handle()])?;

                DrmCompositor::new(
                    OutputModeSource::Auto(output.downgrade()),
                    surface,
                    None,
                    allocator,
                    GbmFramebufferExporter::new(device.gbm.clone(), device.render_node.into()),
                    color_formats,
                    invalid_render_formats,
                    device.drm.cursor_size(),
                    Some(device.gbm.clone()),
                )
                .with_context(|| match renderer_error {
                    Some(err) => format!(
                        "error creating DRM compositor with primary GPU buffers after \
                         secondary renderer initialization failed: {err:#}"
                    ),
                    None => String::from("error creating DRM compositor"),
                })?
            }
        };

        if self.debug_tint {
            compositor.set_debug_flags(DebugFlags::TINT);
        }

        let mut dmabuf_feedback = None;
        if let Ok(primary_renderer) = self.gpu_manager.single_renderer(&self.primary_render_node) {
            let primary_formats = primary_renderer.dmabuf_formats();

            match surface_dmabuf_feedback(
                &compositor,
                primary_formats,
                self.primary_render_node,
                device.render_node,
                node,
            ) {
                Ok(feedback) => {
                    dmabuf_feedback = Some(feedback);
                }
                Err(err) => {
                    warn!("error building dmabuf feedback: {err:?}");
                }
            }
        }

        // Some buggy monitors replug upon powering off, so powering on here would prevent such
        // monitors from powering off. Therefore, we avoid unconditionally powering on.
        if !niri.monitors_active {
            if let Err(err) = compositor.clear() {
                warn!("error clearing drm surface: {err:?}");
            }
        }

        let vrr_enabled = compositor.vrr_enabled();

        let vblank_frame_name =
            tracy_client::FrameName::new_leak(format!("vblank on {connector_name}"));
        let time_since_presentation_plot_name = tracy_client::PlotName::new_leak(format!(
            "{connector_name} time since presentation, ms"
        ));
        let presentation_misprediction_plot_name = tracy_client::PlotName::new_leak(format!(
            "{connector_name} presentation misprediction, ms"
        ));
        let sequence_delta_plot_name =
            tracy_client::PlotName::new_leak(format!("{connector_name} sequence delta"));

        let surface = Surface {
            name: output_name,
            connector: connector.handle(),
            compositor,
            dmabuf_feedback,
            gamma_props,
            pending_gamma_change: None,
            vblank_frame: None,
            vblank_frame_name,
            time_since_presentation_plot_name,
            presentation_misprediction_plot_name,
            sequence_delta_plot_name,
        };

        let res = device.surfaces.insert(crtc, surface);
        assert!(res.is_none(), "crtc must not have already existed");

        niri.add_output(output.clone(), Some(refresh_interval(mode)), vrr_enabled);

        if niri.monitors_active {
            // Redraw the new monitor.
            niri.event_loop.insert_idle(move |state| {
                // Guard against output disconnecting before the idle has a chance to run.
                if state.niri.output_state.contains_key(&output) {
                    state.niri.queue_redraw(&output);
                }
            });
        }

        Ok(())
    }

    fn connector_disconnected(&mut self, niri: &mut Niri, node: DrmNode, crtc: crtc::Handle) {
        let Some(device) = self.devices.get_mut(&node) else {
            debug!("disconnecting connector for crtc: {crtc:?}");
            error!("missing device");
            return;
        };

        let Some(surface) = device.surfaces.remove(&crtc) else {
            debug!("disconnecting connector for crtc: {crtc:?}");

            if let Some((conn, _)) = device
                .non_desktop_connectors
                .iter()
                .find(|(_, crtc_)| *crtc_ == crtc)
            {
                debug!("withdrawing non-desktop connector from DRM leasing");

                // Revoke any ongoing lease.
                device
                    .active_leases
                    .retain(|l| !l.connectors().any(|connector| connector == conn));

                let conn = *conn;
                device.non_desktop_connectors.remove(&(conn, crtc));

                if let Some(lease_state) = &mut device.drm_lease_state {
                    lease_state.withdraw_connector(conn);
                }
            } else {
                debug!("crtc wasn't enabled");
            }

            return;
        };

        debug!("disconnecting connector: {:?}", surface.name.connector);

        let output = niri
            .global_space
            .outputs()
            .find(|output| {
                let tty_state: &TtyOutputState = output.user_data().get().unwrap();
                tty_state.node == node && tty_state.crtc == crtc
            })
            .cloned();
        if let Some(output) = output {
            niri.remove_output(&output);
        } else {
            error!("missing output for crtc {crtc:?}");
        };
    }

    fn on_vblank(
        &mut self,
        niri: &mut Niri,
        node: DrmNode,
        crtc: crtc::Handle,
        meta: DrmEventMetadata,
    ) {
        let span = tracy_client::span!("Tty::on_vblank");

        let now = get_monotonic_time();

        let Some(device) = self.devices.get_mut(&node) else {
            // I've seen it happen.
            error!("missing device in vblank callback for crtc {crtc:?}");
            return;
        };

        let Some(surface) = device.surfaces.get_mut(&crtc) else {
            error!("missing surface in vblank callback for crtc {crtc:?}");
            return;
        };

        // Finish the Tracy frame, if any.
        drop(surface.vblank_frame.take());

        let name = &surface.name.connector;
        trace!("vblank on {name} {meta:?}");
        span.emit_text(name);

        let presentation_time = match meta.time {
            DrmEventTime::Monotonic(time) => time,
            DrmEventTime::Realtime(_) => {
                // Not supported.

                // This value will be ignored in the frame clock code.
                Duration::ZERO
            }
        };
        let presentation_time = if niri.config.borrow().debug.emulate_zero_presentation_time {
            Duration::ZERO
        } else {
            presentation_time
        };

        let message = if presentation_time.is_zero() {
            format!("vblank on {name}, presentation time unknown")
        } else if presentation_time > now {
            let diff = presentation_time - now;
            tracy_client::Client::running().unwrap().plot(
                surface.time_since_presentation_plot_name,
                -diff.as_secs_f64() * 1000.,
            );
            format!("vblank on {name}, presentation is {diff:?} later")
        } else {
            let diff = now - presentation_time;
            tracy_client::Client::running().unwrap().plot(
                surface.time_since_presentation_plot_name,
                diff.as_secs_f64() * 1000.,
            );
            format!("vblank on {name}, presentation was {diff:?} ago")
        };
        tracy_client::Client::running()
            .unwrap()
            .message(&message, 0);

        let Some(output) = niri
            .global_space
            .outputs()
            .find(|output| {
                let tty_state: &TtyOutputState = output.user_data().get().unwrap();
                tty_state.node == node && tty_state.crtc == crtc
            })
            .cloned()
        else {
            error!("missing output in global space for {name}");
            return;
        };

        let Some(output_state) = niri.output_state.get_mut(&output) else {
            error!("missing output state for {name}");
            return;
        };

        let refresh_interval = output_state.frame_clock.refresh_interval();

        let time = if presentation_time.is_zero() {
            now
        } else {
            presentation_time
        };

        if output_state
            .vblank_throttle
            .throttle(refresh_interval, time, move |state| {
                let meta = DrmEventMetadata {
                    sequence: meta.sequence,
                    time: DrmEventTime::Monotonic(Duration::ZERO),
                };

                let tty = state.backend.tty();
                tty.on_vblank(&mut state.niri, node, crtc, meta);
            })
        {
            // Throttled.
            return;
        }

        let redraw_needed = match mem::replace(&mut output_state.redraw_state, RedrawState::Idle) {
            RedrawState::WaitingForVBlank { redraw_needed } => redraw_needed,
            state @ (RedrawState::Idle
            | RedrawState::Queued
            | RedrawState::WaitingForEstimatedVBlank(_)
            | RedrawState::WaitingForEstimatedVBlankAndQueued(_)) => {
                // This is an error!() because it shouldn't happen, but on some systems it somehow
                // does. Kernel sending rogue vblank events?
                //
                // https://github.com/niri-wm/niri/issues/556
                // https://github.com/niri-wm/niri/issues/615
                error!(
                    "unexpected redraw state for output {name} (should be WaitingForVBlank); \
                     can happen when resuming from sleep or powering on monitors: {state:?}"
                );

                // Remove the leftover timer.
                if let RedrawState::WaitingForEstimatedVBlank(token)
                | RedrawState::WaitingForEstimatedVBlankAndQueued(token) = state
                {
                    niri.event_loop.remove(token);
                }

                true
            }
        };

        // Mark the last frame as submitted.
        match surface.compositor.frame_submitted() {
            Ok(Some((mut feedback, target_presentation_time))) => {
                let refresh = match refresh_interval {
                    Some(refresh) => {
                        if output_state.frame_clock.vrr() {
                            Refresh::Variable(refresh)
                        } else {
                            Refresh::Fixed(refresh)
                        }
                    }
                    None => Refresh::Unknown,
                };

                // FIXME: ideally should be monotonically increasing for a surface.
                let seq = meta.sequence as u64;
                let mut flags = wp_presentation_feedback::Kind::Vsync
                    | wp_presentation_feedback::Kind::HwCompletion;

                if !presentation_time.is_zero() {
                    flags.insert(wp_presentation_feedback::Kind::HwClock);
                }

                feedback.presented::<_, smithay::utils::Monotonic>(time, refresh, seq, flags);

                if !presentation_time.is_zero() {
                    let misprediction_s =
                        presentation_time.as_secs_f64() - target_presentation_time.as_secs_f64();
                    tracy_client::Client::running().unwrap().plot(
                        surface.presentation_misprediction_plot_name,
                        misprediction_s * 1000.,
                    );
                }
            }
            Ok(None) => (),
            Err(err) => {
                warn!("error marking frame as submitted: {err}");
            }
        }

        if let Some(last_sequence) = output_state.last_drm_sequence {
            let delta = meta.sequence as f64 - last_sequence as f64;
            tracy_client::Client::running()
                .unwrap()
                .plot(surface.sequence_delta_plot_name, delta);
        }
        output_state.last_drm_sequence = Some(meta.sequence);

        output_state.frame_clock.presented(presentation_time);

        if redraw_needed || output_state.unfinished_animations_remain {
            let vblank_frame = tracy_client::Client::running()
                .unwrap()
                .non_continuous_frame(surface.vblank_frame_name);
            surface.vblank_frame = Some(vblank_frame);

            niri.queue_redraw(&output);
        } else {
            let monitors_active = niri.monitors_active && self.is_active();
            niri.send_frame_callbacks(&output, monitors_active);
        }
    }

    pub fn seat_name(&self) -> String {
        self.session.seat()
    }

    pub fn with_primary_renderer<T>(
        &mut self,
        f: impl FnOnce(&mut GlesRenderer) -> T,
    ) -> Option<T> {
        let mut renderer = self
            .gpu_manager
            .single_renderer(&self.primary_render_node)
            .ok()?;
        Some(f(renderer.as_gles_renderer()))
    }

    pub fn primary_render_node(&mut self) -> Option<DrmNode> {
        // Only meaningful while the primary renderer exists.
        self.gpu_manager
            .single_renderer(&self.primary_render_node)
            .ok()
            .map(|_| self.primary_render_node)
    }

    pub fn render(
        &mut self,
        niri: &mut Niri,
        output: &Output,
        target_presentation_time: Duration,
    ) -> RenderResult {
        let span = tracy_client::span!("Tty::render");

        let mut rv = RenderResult::Skipped;

        let tty_state: &TtyOutputState = output.user_data().get().unwrap();
        let Some(device) = self.devices.get_mut(&tty_state.node) else {
            error!("missing output device");
            return rv;
        };

        let Some(surface) = device.surfaces.get_mut(&tty_state.crtc) else {
            error!("missing surface");
            return rv;
        };

        span.emit_text(&surface.name.connector);

        // We'll put it back after successfully submitting a frame.
        // Otherwise, we won't be expecting a VBlank.
        let vblank_frame = surface.vblank_frame.take();

        if !device.drm.is_active() {
            // This branch hits any time we try to render while the user had switched to a
            // different VT, so don't print anything here.
            return rv;
        }

        let mut renderer = match self.gpu_manager.renderer(
            &self.primary_render_node,
            &device.render_node.unwrap_or(self.primary_render_node),
            surface.compositor.format(),
        ) {
            Ok(renderer) => renderer,
            Err(err) => {
                warn!("error creating renderer for primary GPU: {err:?}");
                return rv;
            }
        };

        // Render the elements.
        let ctx = RenderCtx {
            renderer: &mut renderer,
            target: RenderTarget::Output,
            xray: None,
        };
        let mut elements = niri.render_to_vec(ctx, output, true);

        // Visualize the damage, if enabled.
        if niri.debug_draw_damage {
            let output_state = niri.output_state.get_mut(output).unwrap();
            draw_damage(&mut output_state.debug_damage_tracker, &mut elements);
        }

        // Overlay planes are disabled by default as they cause weird performance issues on my
        // system.
        let flags = {
            let debug = &self.config.borrow().debug;

            let primary_scanout_flag = if debug.restrict_primary_scanout_to_matching_format {
                FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT
            } else {
                FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY
            };
            let mut flags = primary_scanout_flag | FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT;

            if debug.enable_overlay_planes {
                flags.insert(FrameFlags::ALLOW_OVERLAY_PLANE_SCANOUT);
            }
            if debug.disable_direct_scanout {
                flags.remove(primary_scanout_flag);
                flags.remove(FrameFlags::ALLOW_OVERLAY_PLANE_SCANOUT);
            }
            if debug.disable_cursor_plane {
                flags.remove(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT);
            }
            if debug.skip_cursor_only_updates_during_vrr {
                let output_state = niri.output_state.get(output).unwrap();
                if output_state.frame_clock.vrr() {
                    flags.insert(FrameFlags::SKIP_CURSOR_ONLY_UPDATES);
                }
            }

            flags
        };

        // Hand them over to the DRM.
        let drm_compositor = &mut surface.compositor;
        match drm_compositor.render_frame::<_, _>(&mut renderer, &elements, [0.; 4], flags) {
            Ok(res) => {
                let needs_sync = res.needs_sync()
                    || self
                        .config
                        .borrow()
                        .debug
                        .wait_for_frame_completion_before_queueing;
                if needs_sync {
                    if let PrimaryPlaneElement::Swapchain(element) = res.primary_element {
                        let _span = tracy_client::span!("wait for completion");
                        if let Err(err) = element.sync.wait() {
                            warn!("error waiting for frame completion: {err:?}");
                        }
                    }
                }

                niri.update_primary_scanout_output(output, &res.states);
                if let Some(dmabuf_feedback) = surface.dmabuf_feedback.as_ref() {
                    niri.send_dmabuf_feedbacks(output, dmabuf_feedback, &res.states);
                }

                if !res.is_empty {
                    let presentation_feedbacks =
                        niri.take_presentation_feedbacks(output, &res.states);
                    let data = (presentation_feedbacks, target_presentation_time);

                    match drm_compositor.queue_frame(data) {
                        Ok(()) => {
                            let output_state = niri.output_state.get_mut(output).unwrap();
                            let new_state = RedrawState::WaitingForVBlank {
                                redraw_needed: false,
                            };
                            match mem::replace(&mut output_state.redraw_state, new_state) {
                                RedrawState::Idle => unreachable!(),
                                RedrawState::Queued => (),
                                RedrawState::WaitingForVBlank { .. } => unreachable!(),
                                RedrawState::WaitingForEstimatedVBlank(_) => unreachable!(),
                                RedrawState::WaitingForEstimatedVBlankAndQueued(token) => {
                                    niri.event_loop.remove(token);
                                }
                            };

                            // We queued this frame successfully, so the current client buffers were
                            // latched. We can send frame callbacks now, since a new client commit
                            // will no longer overwrite this frame and will wait for a VBlank.
                            output_state.frame_callback_sequence =
                                output_state.frame_callback_sequence.wrapping_add(1);

                            // Put the Tracy frame back since we are expecting a VBlank.
                            surface.vblank_frame = vblank_frame;

                            return RenderResult::Submitted;
                        }
                        Err(err) => {
                            warn!("error queueing frame: {err}");

                            // This error can happen when we're trying to lock the session while on
                            // another TTY, switch to this TTY, then try to draw the first red
                            // background frame, and it fails to queue. In this case, the
                            // framebuffer is not cleared, and we must attempt to queue the frame
                            // again. Reset the buffer ages, so that the damage tracker doesn't
                            // prevent us from submitting the same red frame.
                            drm_compositor.reset_buffer_ages();
                        }
                    }
                } else {
                    rv = RenderResult::NoDamage;
                }
            }
            Err(err) => {
                // Can fail if we switched to a different TTY.
                warn!("error rendering frame: {err}");
            }
        }

        rv
    }

    pub fn change_vt(&mut self, vt: i32) {
        if let Err(err) = self.session.change_vt(vt) {
            warn!("error changing VT: {err}");
        }
    }

    pub fn suspend(&self) {
        #[cfg(feature = "dbus")]
        if let Err(err) = suspend() {
            warn!("error suspending: {err:?}");
        }
    }

    pub fn toggle_debug_tint(&mut self) {
        self.debug_tint = !self.debug_tint;

        for device in self.devices.values_mut() {
            for surface in device.surfaces.values_mut() {
                let compositor = &mut surface.compositor;

                let mut flags = compositor.debug_flags();
                flags.set(DebugFlags::TINT, self.debug_tint);
                compositor.set_debug_flags(flags);
            }
        }
    }

    pub fn import_dmabuf(&mut self, dmabuf: &Dmabuf) -> bool {
        let mut renderer = match self.gpu_manager.single_renderer(&self.primary_render_node) {
            Ok(renderer) => renderer,
            Err(err) => {
                debug!("error creating renderer for primary GPU: {err:?}");
                return false;
            }
        };

        match renderer.import_dmabuf(dmabuf, None) {
            Ok(_texture) => {
                if dmabuf.node().is_none() {
                    dmabuf.set_node(Some(self.primary_render_node));
                }
                true
            }
            Err(err) => {
                debug!("error importing dmabuf: {err:?}");
                false
            }
        }
    }

    pub fn early_import(&mut self, surface: &WlSurface) {
        if let Err(err) = self.gpu_manager.early_import(
            // We always render on the primary GPU.
            self.primary_render_node,
            surface,
        ) {
            warn!("error doing early import: {err:?}");
        }
    }

    pub fn cleanup_texture_cache(&mut self) {
        if let Err(err) = self.gpu_manager.cleanup_texture_cache() {
            warn!("error cleaning up renderer cache: {err:?}");
        }
    }

    pub fn get_gamma_size(&self, output: &Output) -> anyhow::Result<u32> {
        let tty_state = output.user_data().get::<TtyOutputState>().unwrap();
        let crtc = tty_state.crtc;

        let device = self
            .devices
            .get(&tty_state.node)
            .context("missing device")?;

        let surface = device.surfaces.get(&crtc).context("missing surface")?;
        if let Some(gamma_props) = &surface.gamma_props {
            Ok(gamma_props.gamma_size())
        } else {
            // Setting gamma is not supported.
            Ok(0)
        }
    }

    pub fn set_gamma(&mut self, output: &Output, ramp: Option<Vec<u16>>) -> anyhow::Result<()> {
        let tty_state = output.user_data().get::<TtyOutputState>().unwrap();
        let crtc = tty_state.crtc;

        let device = self
            .devices
            .get_mut(&tty_state.node)
            .context("missing device")?;
        let surface = device.surfaces.get_mut(&crtc).context("missing surface")?;

        // Cannot change properties while the device is inactive.
        if !self.session.is_active() {
            surface.pending_gamma_change = Some(ramp);
            return Ok(());
        }

        let gamma_props = surface
            .gamma_props
            .as_mut()
            .context("setting gamma is not supported")?;
        gamma_props.set_gamma(&device.drm, ramp)
    }

    fn refresh_ipc_outputs(&self, niri: &mut Niri) {
        let _span = tracy_client::span!("Tty::refresh_ipc_outputs");

        let mut ipc_outputs = HashMap::new();
        let disable_monitor_names = self.config.borrow().debug.disable_monitor_names;

        for (node, device) in &self.devices {
            for (connector, crtc) in device.drm_scanner.crtcs() {
                let connector_name = format_connector_name(connector);
                let physical_size = connector.size();
                let output_name = device.known_crtc_name(&crtc, connector, disable_monitor_names);

                let surface = device.surfaces.get(&crtc);
                let current_crtc_mode = surface.map(|surface| surface.compositor.pending_mode());
                let mut current_mode = None;
                let mut is_custom_mode = false;

                let mut modes: Vec<niri_ipc::Mode> = connector
                    .modes()
                    .iter()
                    .filter(|m| !m.flags().contains(ModeFlags::INTERLACE))
                    .enumerate()
                    .map(|(idx, m)| {
                        if Some(*m) == current_crtc_mode {
                            current_mode = Some(idx);
                        }

                        niri_ipc::Mode {
                            width: m.size().0,
                            height: m.size().1,
                            refresh_rate: Mode::from(*m).refresh as u32,
                            is_preferred: m.mode_type().contains(ModeTypeFlags::PREFERRED),
                        }
                    })
                    .collect();

                if let Some(crtc_mode) = current_crtc_mode {
                    // Custom mode
                    if crtc_mode.mode_type().contains(ModeTypeFlags::USERDEF) {
                        modes.insert(
                            0,
                            niri_ipc::Mode {
                                width: crtc_mode.size().0,
                                height: crtc_mode.size().1,
                                refresh_rate: Mode::from(crtc_mode).refresh as u32,
                                is_preferred: false,
                            },
                        );
                        current_mode = Some(0);
                        is_custom_mode = true;
                    }

                    if current_mode.is_none() {
                        if crtc_mode.flags().contains(ModeFlags::INTERLACE) {
                            warn!("connector mode list missing current mode (interlaced)");
                        } else {
                            error!("connector mode list missing current mode");
                        }
                    }
                }

                let power_key = self.gpu_power_key(*node);
                let can_query = self.gpu_access_allowed()
                    && device.drm.is_active()
                    && device.last_scan.is_current(connector.handle())
                    && self
                        .gpu_power
                        .get(&power_key)
                        .is_none_or(|p| p.state == PowerState::Active);

                let vrr_supported = can_query
                    && surface
                        .map(|surface| {
                            matches!(
                                surface.compositor.vrr_supported(connector.handle()),
                                Ok(VrrSupport::Supported | VrrSupport::RequiresModeset)
                            )
                        })
                        .unwrap_or_else(|| {
                            is_vrr_capable(&device.drm, connector.handle()) == Some(true)
                        });
                let vrr_enabled = surface.is_some_and(|surface| surface.compositor.vrr_enabled());

                let logical = niri
                    .global_space
                    .outputs()
                    .find(|output| {
                        let tty_state: &TtyOutputState = output.user_data().get().unwrap();
                        tty_state.node == *node && tty_state.crtc == crtc
                    })
                    .map(logical_output);

                let id = device.known_crtcs.get(&crtc).map(|info| info.id);
                let id = id.unwrap_or_else(|| {
                    error!("crtc for connector {connector_name} missing from known");
                    OutputId::next()
                });

                let props = if !can_query {
                    None
                } else {
                    ConnectorProperties::try_new(&device.drm, connector.handle()).ok()
                };
                let max_bpc = props.as_ref().and_then(|p| p.find(c"max bpc").ok());
                let max_bpc = max_bpc.and_then(|(info, value)| {
                    info.value_type()
                        .convert_value(*value)
                        .as_unsigned_range()
                        .map(|v| v as u8)
                });

                let ipc_output = niri_ipc::Output {
                    name: connector_name,
                    make: output_name.make.unwrap_or_else(|| "Unknown".into()),
                    model: output_name.model.unwrap_or_else(|| "Unknown".into()),
                    serial: output_name.serial,
                    physical_size,
                    modes,
                    current_mode,
                    is_custom_mode,
                    vrr_supported,
                    vrr_enabled,
                    logical,
                    max_bpc,
                };

                ipc_outputs.insert(id, ipc_output);
            }
        }

        let mut guard = self.ipc_outputs.lock().unwrap();
        *guard = ipc_outputs;
        niri.ipc_outputs_changed = true;
    }

    pub fn ipc_outputs(&self) -> Arc<Mutex<IpcOutputMap>> {
        self.ipc_outputs.clone()
    }

    #[cfg(feature = "xdp-gnome-screencast")]
    pub fn primary_gbm_device(&self) -> Option<GbmDevice<DeviceFd>> {
        // Try to find a device corresponding to the primary render node.
        let device = self
            .devices
            .values()
            .find(|d| d.render_node == Some(self.primary_render_node));
        // Otherwise, try to get the device corresponding to the primary node.
        let device = device.or_else(|| self.devices.get(&self.primary_node));

        Some(device?.gbm.clone())
    }

    pub fn set_monitors_active(&mut self, active: bool) {
        // We only disable the CRTC here, this will also reset the
        // surface state so that the next call to `render_frame` will
        // always produce a new frame and `queue_frame` will change
        // the CRTC to active. This makes sure we always enable a CRTC
        // within an atomic operation.
        if active {
            return;
        }

        for device in self.devices.values_mut() {
            for surface in device.surfaces.values_mut() {
                if let Err(err) = surface.compositor.clear() {
                    warn!("error clearing drm surface: {err:?}");
                }
            }
        }
    }

    pub fn is_active(&self) -> bool {
        self.session.is_active()
    }

    pub fn set_output_on_demand_vrr(&mut self, niri: &mut Niri, output: &Output, enable_vrr: bool) {
        let _span = tracy_client::span!("Tty::set_output_on_demand_vrr");

        let output_state = niri.output_state.get_mut(output).unwrap();
        output_state.on_demand_vrr_enabled = enable_vrr;
        if output_state.frame_clock.vrr() == enable_vrr {
            return;
        }
        for (&node, device) in self.devices.iter_mut() {
            for (&crtc, surface) in device.surfaces.iter_mut() {
                let tty_state: &TtyOutputState = output.user_data().get().unwrap();
                if tty_state.node == node && tty_state.crtc == crtc {
                    let word = if enable_vrr { "enabling" } else { "disabling" };
                    if let Err(err) = surface.compositor.use_vrr(enable_vrr) {
                        warn!(
                            "output {:?}: error {} VRR: {err:?}",
                            surface.name.connector, word
                        );
                    }
                    output_state
                        .frame_clock
                        .set_vrr(surface.compositor.vrr_enabled());

                    self.refresh_ipc_outputs(niri);
                    return;
                }
            }
        }
    }

    fn compute_ignored_nodes(&self) -> HashSet<DrmNode> {
        let mut ignored_nodes = ignored_nodes_from_config(&self.config.borrow());
        if ignored_nodes.remove(&self.primary_node)
            || ignored_nodes.remove(&self.primary_render_node)
        {
            warn!("ignoring the primary node or render node is not allowed");
        }
        ignored_nodes
    }

    pub fn update_ignored_nodes_config(&mut self, niri: &mut Niri) {
        let _span = tracy_client::span!("Tty::update_ignored_nodes_config");

        // If we're inactive, we can't do anything, but we'll recompute in ActivateSession.
        if !self.gpu_access_allowed() {
            return;
        }

        let ignored_nodes = self.compute_ignored_nodes();
        if ignored_nodes == self.ignored_nodes {
            return;
        }
        self.ignored_nodes = ignored_nodes;

        let mut device_list = self
            .udev_dispatcher
            .as_source_ref()
            .device_list()
            .map(|(device_id, path)| (device_id, path.to_owned()))
            .collect::<HashMap<_, _>>();

        prune_pending_device_inits(
            &mut self.pending_device_inits,
            &niri.event_loop,
            &self.ignored_nodes,
            |node| device_list.contains_key(&node.dev_id()),
        );

        let removed_devices = self
            .devices
            .keys()
            .filter(|node| {
                self.ignored_nodes.contains(node) || !device_list.contains_key(&node.dev_id())
            })
            .copied()
            .collect::<Vec<_>>();

        for node in removed_devices {
            device_list.remove(&node.dev_id());
            self.device_removed(node.dev_id(), niri);
        }

        for node in self.devices.keys() {
            device_list.remove(&node.dev_id());
        }

        for (device_id, path) in device_list {
            if let Err(err) = self.device_added(device_id, &path, niri, false) {
                warn!("error adding device {path:?}: {err:?}");
            }
        }
    }

    fn should_disable_laptop_panels(&self, is_lid_closed: bool) -> bool {
        if !is_lid_closed {
            return false;
        }

        let config = self.config.borrow();
        if !config.debug.keep_laptop_panel_on_when_lid_is_closed {
            // Check if any external monitor is connected.
            for device in self.devices.values() {
                for (connector, _crtc) in device.drm_scanner.crtcs() {
                    if device.last_scan.is_current(connector.handle())
                        && !is_laptop_panel(&format_connector_name(connector))
                    {
                        return true;
                    }
                }
            }
        }

        false
    }

    pub fn on_output_config_changed(&mut self, niri: &mut Niri) {
        // Applying connector changes after a GPU wakes isn't a new retry request.
        self.apply_output_config(niri, true);
    }

    fn apply_output_config(&mut self, niri: &mut Niri, retry_failed: bool) {
        let _span = tracy_client::span!("Tty::on_output_config_changed");

        // refresh_devices() applies the current config when the session resumes.
        if !self.gpu_access_allowed() {
            return;
        }

        let disable_suspend = self.config.borrow().debug.disable_idle_drm_device_suspend;
        let was_disabled = mem::replace(&mut self.disable_idle_drm_device_suspend, disable_suspend);
        if disable_suspend && !was_disabled {
            for power in self.gpu_power.values_mut() {
                if matches!(power.state, PowerState::Failed { .. }) {
                    power.state = PowerState::Suspended;
                }
            }
        }

        // Figure out if we should disable laptop panels.
        let disable_laptop_panels = self.should_disable_laptop_panels(niri.is_lid_closed);
        let should_disable = |connector: &str| disable_laptop_panels && is_laptop_panel(connector);

        let mut to_disconnect = vec![];
        let mut to_connect = vec![];

        for (&node, device) in &mut self.devices {
            for (&crtc, surface) in device.surfaces.iter_mut() {
                if !device.last_scan.is_current(surface.connector) {
                    continue;
                }
                let config = self
                    .config
                    .borrow()
                    .outputs
                    .find(&surface.name)
                    .cloned()
                    .unwrap_or_default();
                if config.off || should_disable(&surface.name.connector) {
                    to_disconnect.push((node, crtc));
                    continue;
                }

                // Check if we need to change the mode.
                let Some(connector) = device.drm_scanner.connectors().get(&surface.connector)
                else {
                    error!("missing enabled connector in drm_scanner");
                    continue;
                };

                if config.drm_lease {
                    debug!(
                        "output {:?}: drm-lease enabled, reinitializing for leasing",
                        surface.name.connector
                    );
                    to_disconnect.push((node, crtc));
                    to_connect.push((node, connector.clone(), crtc, surface.name.clone()));
                    continue;
                }

                let mut mode = None;
                if let Some(modeline) = &config.modeline {
                    match calculate_drm_mode_from_modeline(modeline) {
                        Ok(x) => mode = Some(x),
                        Err(err) => {
                            warn!(
                                "output {:?}: invalid custom modeline; \
                                 falling back to advertised modes: {err:?}",
                                surface.name.connector
                            );
                        }
                    }
                }

                let (mode, fallback) = match mode {
                    Some(x) => (x, false),
                    None => match pick_mode(connector, config.mode) {
                        Some(result) => result,
                        None => {
                            warn!("couldn't pick mode for enabled connector");
                            continue;
                        }
                    },
                };

                if let Ok(mut props) = ConnectorProperties::try_new(&device.drm, surface.connector)
                {
                    set_connector_properties(&mut props, config.max_bpc, false);
                } else {
                    warn!("failed to get connector properties");
                }

                let change_mode = surface.compositor.pending_mode() != mode;

                let vrr_enabled = surface.compositor.vrr_enabled();
                let change_always_vrr = vrr_enabled != config.is_vrr_always_on();
                let is_on_demand_vrr = config.is_vrr_on_demand();

                if !change_mode && !change_always_vrr && !is_on_demand_vrr {
                    continue;
                }

                let output = niri
                    .global_space
                    .outputs()
                    .find(|output| {
                        let tty_state: &TtyOutputState = output.user_data().get().unwrap();
                        tty_state.node == node && tty_state.crtc == crtc
                    })
                    .cloned();
                let Some(output) = output else {
                    error!("missing output for crtc: {crtc:?}");
                    continue;
                };
                let Some(output_state) = niri.output_state.get_mut(&output) else {
                    error!("missing state for output {:?}", surface.name.connector);
                    continue;
                };

                if (is_on_demand_vrr && vrr_enabled != output_state.on_demand_vrr_enabled)
                    || (!is_on_demand_vrr && change_always_vrr)
                {
                    let vrr = !vrr_enabled;
                    let word = if vrr { "enabling" } else { "disabling" };
                    if let Err(err) = surface.compositor.use_vrr(vrr) {
                        warn!(
                            "output {:?}: error {} VRR: {err:?}",
                            surface.name.connector, word
                        );
                    }
                    output_state
                        .frame_clock
                        .set_vrr(surface.compositor.vrr_enabled());
                }

                if change_mode {
                    if fallback {
                        let target = config.mode.unwrap();
                        warn!(
                            "output {:?}: configured mode {}x{}{} could not be found, \
                             falling back to preferred",
                            surface.name.connector,
                            target.mode.width,
                            target.mode.height,
                            if let Some(refresh) = target.mode.refresh {
                                format!("@{refresh}")
                            } else {
                                String::new()
                            },
                        );
                    }

                    debug!(
                        "output {:?}: picking mode: {mode:?}",
                        surface.name.connector
                    );
                    if let Err(err) = surface.compositor.use_mode(mode) {
                        warn!("error changing mode: {err:?}");
                        continue;
                    }

                    let wl_mode = Mode::from(mode);
                    output.change_current_state(Some(wl_mode), None, None, None);
                    output.set_preferred(wl_mode);
                    output_state.frame_clock = FrameClock::new(
                        Some(refresh_interval(mode)),
                        surface.compositor.vrr_enabled(),
                    );
                    niri.output_resized(&output);
                }
            }

            let config = self.config.borrow();
            let disable_monitor_names = config.debug.disable_monitor_names;

            // stop leasing connectors iff presently leased & no longer configured for lease
            for &(conn, crtc) in &device.non_desktop_connectors {
                if !device.last_scan.is_current(conn) {
                    continue;
                }
                let Some(connector) = device.drm_scanner.connectors().get(&conn) else {
                    continue;
                };

                let output_name = device.known_crtc_name(&crtc, connector, disable_monitor_names);
                let output_config = config.outputs.find(&output_name);

                // Check if the output was disabled in the config.
                let off = output_config.is_some_and(|c| c.off);
                if off || should_disable(&output_name.connector) {
                    to_disconnect.push((node, crtc));
                    continue;
                }

                let non_desktop_prop = find_drm_property(&device.drm, conn, "non-desktop")
                    .and_then(|(_, info, value)| {
                        info.value_type().convert_value(value).as_boolean()
                    })
                    .unwrap_or(false);
                if non_desktop_prop {
                    continue; // always lease connectors w/ non-desktop prop
                }

                if output_config.is_some_and(|c| c.drm_lease) {
                    continue;
                }

                debug!(
                    "output {:?}: drm-lease disabled, reinitializing as desktop output",
                    output_name.connector
                );
                to_disconnect.push((node, crtc));
                to_connect.push((node, connector.clone(), crtc, output_name));
            }

            for (connector, crtc) in device.drm_scanner.crtcs() {
                // Check if connected.
                if !device.last_scan.is_current(connector.handle())
                    || connector.state() != connector::State::Connected
                {
                    continue;
                }

                // Check if already enabled.
                if device.surfaces.contains_key(&crtc)
                    || device
                        .non_desktop_connectors
                        .contains(&(connector.handle(), crtc))
                {
                    continue;
                }

                let output_name = device.known_crtc_name(&crtc, connector, disable_monitor_names);

                let config = config
                    .outputs
                    .find(&output_name)
                    .cloned()
                    .unwrap_or_default();

                if !(config.off || should_disable(&output_name.connector)) {
                    to_connect.push((node, connector.clone(), crtc, output_name));
                }
            }
        }

        for (node, crtc) in to_disconnect {
            self.connector_disconnected(niri, node, crtc);
        }

        // Sort by output name to get more predictable first focused output at initial compositor
        // startup, when multiple connectors appear at once.
        to_connect.sort_unstable_by(|a, b| a.3.compare(&b.3));

        let mut failed_resume_nodes = HashSet::new();

        for (node, connector, crtc, name) in to_connect {
            if failed_resume_nodes.contains(&node) {
                continue;
            }

            if self.resume_device(niri, node, retry_failed).is_err() {
                failed_resume_nodes.insert(node);
                continue;
            }

            if let Err(err) = self.connector_connected(niri, node, connector, crtc) {
                warn!("error connecting {} on {node}: {err:?}", name.connector);
            }
        }

        self.refresh_ipc_outputs(niri);

        let nodes: Vec<_> = self.devices.keys().copied().collect();
        for node in nodes {
            let key = self.gpu_power_key(node);
            let keep_active = disable_suspend
                || self
                    .gpu_power
                    .get(&key)
                    .is_some_and(|p| p.disable_suspend_due_to_nvidia_vram);
            if keep_active
                && !failed_resume_nodes.contains(&node)
                && self.resume_device(niri, node, retry_failed).is_ok()
            {
                if let Err(err) = self.ensure_secondary_renderer(node) {
                    debug!("failed to initialize renderer for {node}: {err:?}");
                }
            }
            self.check_suspend_device(niri, node);
        }
    }

    pub(crate) fn drm_lease_state(&mut self, node: DrmNode) -> &mut DrmLeaseState {
        self.devices
            .get_mut(&node)
            .and_then(|device| device.drm_lease_state.as_mut())
            .or_else(|| self.retired_lease_states.get_mut(&node))
            .expect("missing state for DRM lease protocol object")
    }

    pub fn get_device_from_node(&mut self, node: DrmNode) -> Option<&mut OutputDevice> {
        self.devices.get_mut(&node)
    }

    pub fn disconnected_connector_name_by_name_match(&self, target: &str) -> Option<OutputName> {
        let disable_monitor_names = self.config.borrow().debug.disable_monitor_names;
        for device in self.devices.values() {
            for (connector, crtc) in device.drm_scanner.crtcs() {
                // Check if connected.
                if !device.last_scan.is_current(connector.handle())
                    || connector.state() != connector::State::Connected
                {
                    continue;
                }

                // Check if already enabled.
                if device.surfaces.contains_key(&crtc)
                    || device
                        .non_desktop_connectors
                        .contains(&(connector.handle(), crtc))
                {
                    continue;
                }

                let output_name = device.known_crtc_name(&crtc, connector, disable_monitor_names);
                if output_name.matches(target) {
                    return Some(output_name);
                }
            }
        }

        None
    }
}

impl GammaProps {
    fn new(device: &DrmDevice, crtc: crtc::Handle) -> anyhow::Result<Self> {
        let mut gamma_lut = None;
        let mut gamma_lut_size = None;
        let mut ctm = None;

        let props = device
            .get_properties(crtc)
            .context("error getting properties")?;
        for (prop, value) in props {
            let Ok(info) = device.get_property(prop) else {
                continue;
            };

            let Ok(name) = info.name().to_str() else {
                continue;
            };

            match name {
                "GAMMA_LUT" => {
                    if matches!(info.value_type(), property::ValueType::Blob) {
                        gamma_lut = Some(prop);
                    } else {
                        debug!("wrong GAMMA_LUT value type");
                    }
                }
                "GAMMA_LUT_SIZE" => {
                    if matches!(info.value_type(), property::ValueType::UnsignedRange(_, _)) {
                        gamma_lut_size = Some(value as u32);
                    } else {
                        debug!("wrong GAMMA_LUT_SIZE value type");
                    }
                }
                "CTM" => {
                    if matches!(info.value_type(), property::ValueType::Blob) {
                        ctm = Some(prop);
                    } else {
                        debug!("wrong CTM value type");
                    }
                }
                _ => (),
            }
        }

        let mode = if let (Some(gamma_lut), Some(gamma_lut_size)) = (gamma_lut, gamma_lut_size) {
            GammaMode::Lut {
                gamma_lut,
                gamma_lut_size,
                previous_blob: None,
            }
        } else {
            // Try legacy gamma first.
            let info = device.get_crtc(crtc).context("error getting crtc info")?;
            let gamma_size = info.gamma_length();
            if gamma_size != 0 {
                GammaMode::Legacy {
                    gamma_size,
                    previous_ramp: None,
                }
            } else {
                let ctm = ctm.context("setting gamma is not supported")?;
                debug!(
                    "missing GAMMA_LUT and legacy gamma; using less accurate CTM for gamma control"
                );
                GammaMode::Ctm {
                    ctm,
                    previous_blob: None,
                }
            }
        };

        Ok(Self { crtc, mode })
    }

    fn gamma_size(&self) -> u32 {
        match &self.mode {
            GammaMode::Lut { gamma_lut_size, .. } => *gamma_lut_size,
            GammaMode::Legacy { gamma_size, .. } => *gamma_size,
            GammaMode::Ctm { .. } => 256, // Smallest size used by drivers.
        }
    }

    fn set_gamma(&mut self, device: &DrmDevice, gamma: Option<Vec<u16>>) -> anyhow::Result<()> {
        let _span = tracy_client::span!("GammaProps::set_gamma");

        let (prop, prop_name) = match &mut self.mode {
            GammaMode::Lut { gamma_lut, .. } => (*gamma_lut, "GAMMA_LUT"),
            GammaMode::Ctm { ctm, .. } => (*ctm, "CTM"),
            GammaMode::Legacy {
                gamma_size,
                previous_ramp,
            } => {
                set_gamma_for_crtc(device, self.crtc, *gamma_size, gamma.as_deref())?;
                *previous_ramp = gamma;
                return Ok(());
            }
        };

        let blob = if let Some(gamma) = gamma {
            let gamma_size = self.gamma_size() as usize;

            ensure!(gamma.len() == gamma_size * 3, "wrong gamma length");

            #[allow(non_camel_case_types)]
            #[repr(C)]
            #[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
            pub struct drm_color_lut {
                pub red: u16,
                pub green: u16,
                pub blue: u16,
                pub reserved: u16,
            }
            #[allow(non_camel_case_types)]
            #[repr(C)]
            #[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
            pub struct drm_color_ctm {
                pub matrix: [u64; 9],
            }

            let (red, rest) = gamma.split_at(gamma_size);
            let (green, blue) = rest.split_at(gamma_size);
            let blob = if let GammaMode::Lut { .. } = self.mode {
                let mut data = zip(zip(red, green), blue)
                    .map(|((&red, &green), &blue)| drm_color_lut {
                        red,
                        green,
                        blue,
                        reserved: 0,
                    })
                    .collect::<Vec<_>>();

                drm_ffi::mode::create_property_blob(device.as_fd(), cast_slice_mut(&mut data))
                    .context("error creating property blob")?
            } else {
                /// Transforms a u16 gamma value into a S31.32 value for the CTM matrix.
                fn from_u16_to_s31_32(value: u16) -> u64 {
                    let normalized = value as f64 / u16::MAX as f64;
                    (normalized * (1u64 << 32) as f64) as u64
                }

                // See https://invent.kde.org/plasma/kwin/-/commit/f2417a85233e1b7c1c68039230c45554f1069694
                // and https://melissawen.github.io/blog/2023/08/21/amd-steamdeck-colors
                // for context. Create an approximation for color conversion based on
                // a linear interpretation of the gamma ramp received.
                let mut data = drm_color_ctm {
                    matrix: [
                        from_u16_to_s31_32(red[gamma_size - 1]),
                        0,
                        0,
                        0,
                        from_u16_to_s31_32(green[gamma_size - 1]),
                        0,
                        0,
                        0,
                        from_u16_to_s31_32(blue[gamma_size - 1]),
                    ],
                };

                drm_ffi::mode::create_property_blob(device.as_fd(), bytes_of_mut(&mut data))
                    .context("error creating property blob")?
            };
            NonZeroU64::new(u64::from(blob.blob_id))
        } else {
            None
        };

        {
            let _span = tracy_client::span!("set_property");

            let blob = blob.map(NonZeroU64::get).unwrap_or(0);
            device
                .set_property(self.crtc, prop, property::Value::Blob(blob).into())
                .with_context(|| format!("error setting {prop_name}"))
                .inspect_err(|_| {
                    if blob != 0 {
                        // Destroy the blob we just allocated.
                        if let Err(err) = device.destroy_property_blob(blob) {
                            warn!("error destroying {prop_name} property blob: {err:?}");
                        }
                    }
                })?;
        }

        if let GammaMode::Lut { previous_blob, .. } | GammaMode::Ctm { previous_blob, .. } =
            &mut self.mode
        {
            if let Some(blob) = mem::replace(previous_blob, blob) {
                if let Err(err) = device.destroy_property_blob(blob.get()) {
                    warn!("error destroying previous {prop_name} blob: {err:?}");
                }
            }
        } else {
            // Legacy early-returns at the start of the function.
            unreachable!();
        }

        Ok(())
    }

    fn restore_gamma(&self, device: &DrmDevice) -> anyhow::Result<()> {
        let _span = tracy_client::span!("GammaProps::restore_gamma");

        match &self.mode {
            GammaMode::Lut {
                gamma_lut,
                previous_blob,
                ..
            } => {
                let blob = previous_blob.map(NonZeroU64::get).unwrap_or(0);
                device
                    .set_property(self.crtc, *gamma_lut, property::Value::Blob(blob).into())
                    .context("error setting GAMMA_LUT")?;
            }
            GammaMode::Ctm { ctm, previous_blob } => {
                let blob = previous_blob.map(NonZeroU64::get).unwrap_or(0);
                device
                    .set_property(self.crtc, *ctm, property::Value::Blob(blob).into())
                    .context("error setting CTM")?;
            }
            GammaMode::Legacy {
                gamma_size,
                previous_ramp,
            } => {
                set_gamma_for_crtc(device, self.crtc, *gamma_size, previous_ramp.as_deref())?;
            }
        }

        Ok(())
    }
}

fn primary_node_from_render_node(path: &Path) -> Option<(DrmNode, DrmNode)> {
    match DrmNode::from_path(path) {
        Ok(node) => {
            if node.ty() == NodeType::Render {
                match node.node_with_type(NodeType::Primary) {
                    Some(Ok(primary_node)) => {
                        return Some((primary_node, node));
                    }
                    Some(Err(err)) => {
                        warn!("error opening primary node for render node {path:?}: {err:?}");
                    }
                    None => {
                        warn!("error opening primary node for render node {path:?}");
                    }
                }
            } else {
                warn!("DRM node {path:?} is not a render node");

                // Gracefully handle misconfiguration on regular desktop systems.
                if let Some(Ok(render_node)) = node.node_with_type(NodeType::Render) {
                    return Some((node, render_node));
                }

                warn!("could not get render node for DRM node {path:?}; proceeding anyway");
                return Some((node, node));
            }
        }
        Err(err) => {
            warn!("error opening {path:?} as DRM node: {err:?}");
        }
    }

    None
}

fn primary_node_from_config(config: &Config) -> Option<(DrmNode, DrmNode)> {
    let path = config.debug.render_drm_device.as_ref()?;
    debug!("attempting to use render node from config: {path:?}");

    primary_node_from_render_node(path)
}

fn ignored_nodes_from_config(config: &Config) -> HashSet<DrmNode> {
    let mut disabled_nodes = HashSet::new();

    for path in &config.debug.ignored_drm_devices {
        if let Some((primary_node, render_node)) = primary_node_from_render_node(path) {
            disabled_nodes.insert(primary_node);
            disabled_nodes.insert(render_node);
        }
    }

    disabled_nodes
}

fn surface_dmabuf_feedback(
    compositor: &GbmDrmCompositor,
    primary_formats: FormatSet,
    primary_render_node: DrmNode,
    surface_render_node: Option<DrmNode>,
    surface_scanout_node: DrmNode,
) -> Result<SurfaceDmabufFeedback, io::Error> {
    let surface = compositor.surface();
    let planes = surface.planes();

    let primary_plane_formats = surface.plane_info().formats.clone();
    let primary_or_overlay_plane_formats = primary_plane_formats
        .iter()
        .chain(planes.overlay.iter().flat_map(|p| p.formats.iter()))
        .copied()
        .collect::<FormatSet>();

    // We limit the scan-out trache to formats we can also render from so that there is always a
    // fallback render path available in case the supplied buffer can not be scanned out directly.
    let mut primary_scanout_formats = primary_plane_formats
        .intersection(&primary_formats)
        .copied()
        .collect::<Vec<_>>();
    let mut primary_or_overlay_scanout_formats = primary_or_overlay_plane_formats
        .intersection(&primary_formats)
        .copied()
        .collect::<Vec<_>>();

    // HACK: AMD iGPU + dGPU systems share some modifiers between the two, and yet cross-device
    // buffers produce a glitched scanout if the modifier is not Linear...
    //
    // Also limit scan-out formats to Linear if we have a device without a render node (i.e.
    // we're rendering on a different device).
    if surface_render_node != Some(primary_render_node) {
        primary_scanout_formats.retain(|f| f.modifier == Modifier::Linear);
        primary_or_overlay_scanout_formats.retain(|f| f.modifier == Modifier::Linear);
    }

    let builder = DmabufFeedbackBuilder::new(primary_render_node.dev_id(), primary_formats);

    trace!(
        "primary scanout formats: {}, overlay adds: {}",
        primary_scanout_formats.len(),
        primary_or_overlay_scanout_formats.len() - primary_scanout_formats.len(),
    );

    // Prefer the primary-plane-only formats, then primary-or-overlay-plane formats. This will
    // increase the chance of scanning out a client even with our disabled-by-default overlay
    // planes.
    let scanout = builder
        .clone()
        .add_preference_tranche(
            surface_scanout_node.dev_id(),
            TrancheFlags::Scanout,
            primary_scanout_formats,
            4..=6,
        )
        .add_preference_tranche(
            surface_scanout_node.dev_id(),
            TrancheFlags::Scanout,
            primary_or_overlay_scanout_formats,
            4..=6,
        )
        .build()?;

    // If this is the primary node surface, send scanout formats in both tranches to avoid
    // duplication.
    let render = if surface_render_node == Some(primary_render_node) {
        scanout.clone()
    } else {
        builder.build()?
    };

    Ok(SurfaceDmabufFeedback { render, scanout })
}

fn find_drm_property(
    drm: &DrmDevice,
    resource: impl ResourceHandle,
    name: &str,
) -> Option<(property::Handle, property::Info, property::RawValue)> {
    let props = match drm.get_properties(resource) {
        Ok(props) => props,
        Err(err) => {
            warn!("error getting properties: {err:?}");
            return None;
        }
    };

    props.into_iter().find_map(|(handle, value)| {
        let info = drm.get_property(handle).ok()?;
        let n = info.name().to_str().ok()?;

        (n == name).then_some((handle, info, value))
    })
}

fn refresh_interval(mode: DrmMode) -> Duration {
    let clock = mode.clock() as u64;
    let htotal = mode.hsync().2 as u64;
    let vtotal = mode.vsync().2 as u64;

    let mut numerator = htotal * vtotal * 1_000_000;
    let mut denominator = clock;

    if mode.flags().contains(ModeFlags::INTERLACE) {
        denominator *= 2;
    }

    if mode.flags().contains(ModeFlags::DBLSCAN) {
        numerator *= 2;
    }

    if mode.vscan() > 1 {
        numerator *= mode.vscan() as u64;
    }

    let refresh_interval = (numerator + denominator / 2) / denominator;
    Duration::from_nanos(refresh_interval)
}

#[cfg(feature = "dbus")]
fn suspend() -> anyhow::Result<()> {
    let conn = zbus::blocking::Connection::system().context("error connecting to system bus")?;

    conn.call_method(
        Some("org.freedesktop.login1"),
        "/org/freedesktop/login1",
        Some("org.freedesktop.login1.Manager"),
        "Suspend",
        &(true),
    )
    .context("error suspending")?;

    Ok(())
}

pub fn calculate_drm_mode_from_modeline(modeline: &Modeline) -> anyhow::Result<DrmMode> {
    ensure!(
        modeline.hdisplay < modeline.hsync_start,
        "hdisplay {} must be < hsync_start {}",
        modeline.hdisplay,
        modeline.hsync_start
    );
    ensure!(
        modeline.hsync_start < modeline.hsync_end,
        "hsync_start {} must be < hsync_end {}",
        modeline.hsync_start,
        modeline.hsync_end
    );
    ensure!(
        modeline.hsync_end < modeline.htotal,
        "hsync_end {} must be < htotal {}",
        modeline.hsync_end,
        modeline.htotal
    );
    ensure!(
        modeline.vdisplay < modeline.vsync_start,
        "vdisplay {} must be < vsync_start {}",
        modeline.vdisplay,
        modeline.vsync_start
    );
    ensure!(
        modeline.vsync_start < modeline.vsync_end,
        "vsync_start {} must be < vsync_end {}",
        modeline.vsync_start,
        modeline.vsync_end
    );
    ensure!(
        modeline.vsync_end < modeline.vtotal,
        "vsync_end {} must be < vtotal {}",
        modeline.vsync_end,
        modeline.vtotal
    );

    let pixel_clock_kilo_hertz = modeline.clock * 1000.0;
    // Calculated as documented in the CVT 1.2 standard:
    // https://app.box.com/s/vcocw3z73ta09txiskj7cnk6289j356b/file/93518784646
    let vrefresh_hertz = (pixel_clock_kilo_hertz * 1000.0)
        / (modeline.htotal as u64 * modeline.vtotal as u64) as f64;
    ensure!(
        vrefresh_hertz.is_finite(),
        "calculated refresh rate is not finite"
    );
    let vrefresh_rounded = vrefresh_hertz.round() as u32;

    let flags = match modeline.hsync_polarity {
        HSyncPolarity::PHSync => ModeFlags::PHSYNC,
        HSyncPolarity::NHSync => ModeFlags::NHSYNC,
    } | match modeline.vsync_polarity {
        VSyncPolarity::PVSync => ModeFlags::PVSYNC,
        VSyncPolarity::NVSync => ModeFlags::NVSYNC,
    };

    let mode_name = format!(
        "{}x{}@{:.2}",
        modeline.hdisplay, modeline.vdisplay, vrefresh_hertz
    );
    let name = modeinfo_name_slice_from_string(&mode_name);

    // https://www.kernel.org/doc/html/v6.17/gpu/drm-uapi.html#c.drm_mode_modeinfo
    Ok(DrmMode::from(drm_mode_modeinfo {
        clock: pixel_clock_kilo_hertz.round() as u32,
        hdisplay: modeline.hdisplay,
        hsync_start: modeline.hsync_start,
        hsync_end: modeline.hsync_end,
        htotal: modeline.htotal,
        vdisplay: modeline.vdisplay,
        vsync_start: modeline.vsync_start,
        vsync_end: modeline.vsync_end,
        vtotal: modeline.vtotal,
        vrefresh: vrefresh_rounded,
        flags: flags.bits(),
        name,
        // Defaults
        type_: drm_ffi::DRM_MODE_TYPE_USERDEF,
        hskew: 0,
        vscan: 0,
    }))
}

pub fn calculate_mode_cvt(width: u16, height: u16, refresh: f64) -> DrmMode {
    // Cross-checked with sway's implementation:
    // https://gitlab.freedesktop.org/wlroots/wlroots/-/blob/22528542970687720556035790212df8d9bb30bb/backend/drm/util.c#L251

    let options = libdisplay_info::cvt::Options {
        red_blank_ver: libdisplay_info::cvt::ReducedBlankingVersion::None,
        h_pixels: width as i32,
        v_lines: height as i32,
        ip_freq_rqd: refresh,

        // Defaults
        video_opt: false,
        vblank: 0f64,
        additional_hblank: 0,
        early_vsync_rqd: false,
        int_rqd: false,
        margins_rqd: false,
    };
    let cvt_timing = libdisplay_info::cvt::Timing::compute(options);

    let hsync_start = width.saturating_add(cvt_timing.h_front_porch as u16);
    let vsync_start = (cvt_timing.v_lines_rnd + cvt_timing.v_front_porch) as u16;
    let hsync_end = hsync_start.saturating_add(cvt_timing.h_sync as u16);
    let vsync_end = vsync_start.saturating_add(cvt_timing.v_sync as u16);

    let htotal = hsync_end.saturating_add(cvt_timing.h_back_porch as u16);
    let vtotal = vsync_end.saturating_add(cvt_timing.v_back_porch as u16);

    let clock = f64::round(cvt_timing.act_pixel_freq * 1000f64) as u32;
    let vrefresh = f64::round(cvt_timing.act_frame_rate) as u32;

    let flags = drm_ffi::DRM_MODE_FLAG_NHSYNC | drm_ffi::DRM_MODE_FLAG_PVSYNC;

    let mode_name = format!("{width}x{height}@{:.2}", cvt_timing.act_frame_rate);
    let name = modeinfo_name_slice_from_string(&mode_name);

    let drm_ffi_mode = drm_ffi::drm_sys::drm_mode_modeinfo {
        clock,

        hdisplay: width,
        hsync_start,
        hsync_end,
        htotal,

        vdisplay: height,
        vsync_start,
        vsync_end,
        vtotal,

        vrefresh,

        flags,
        type_: drm_ffi::DRM_MODE_TYPE_USERDEF,
        name,

        // Defaults
        hskew: 0,
        vscan: 0,
    };

    DrmMode::from(drm_ffi_mode)
}

// Returns a c-string of maximally 31 Rust string chars + null terminator. Excess characters are
// dropped.
fn modeinfo_name_slice_from_string(mode_name: &str) -> [core::ffi::c_char; 32] {
    let mut name: [core::ffi::c_char; 32] = [0; 32];

    for (a, b) in zip(&mut name[..31], mode_name.as_bytes()) {
        // Can be u8 on aarch64 and i8 on x86_64.
        *a = *b as _;
    }

    name
}

fn pick_mode(
    connector: &connector::Info,
    target: Option<niri_config::output::Mode>,
) -> Option<(control::Mode, bool)> {
    let mut mode = None;
    let mut fallback = false;

    if let Some(target) = target {
        let target_mode = target.mode;

        if target.custom {
            if let Some(refresh) = target_mode.refresh {
                let custom_mode =
                    calculate_mode_cvt(target_mode.width, target_mode.height, refresh);
                return Some((custom_mode, false));
            } else {
                warn!("ignoring custom mode without refresh rate");
            }
        }

        let refresh = target_mode.refresh.map(|r| (r * 1000.).round() as i32);
        for m in connector.modes() {
            if m.size() != (target.mode.width, target.mode.height) {
                continue;
            }

            // Interlaced modes don't appear to work.
            if m.flags().contains(ModeFlags::INTERLACE) {
                continue;
            }

            if let Some(refresh) = refresh {
                // If refresh is set, only pick modes with matching refresh.
                let wl_mode = Mode::from(*m);
                if wl_mode.refresh == refresh {
                    mode = Some(m);
                }
            } else if let Some(curr) = mode {
                // If refresh isn't set, pick the mode with the highest refresh.
                if curr.vrefresh() < m.vrefresh() {
                    mode = Some(m);
                }
            } else {
                mode = Some(m);
            }
        }

        if mode.is_none() {
            fallback = true;
        }
    }

    if mode.is_none() {
        // Pick a preferred mode.
        for m in connector.modes() {
            if !m.mode_type().contains(ModeTypeFlags::PREFERRED) {
                continue;
            }

            if let Some(curr) = mode {
                if curr.vrefresh() < m.vrefresh() {
                    mode = Some(m);
                }
            } else {
                mode = Some(m);
            }
        }
    }

    if mode.is_none() {
        // Last attempt.
        mode = connector.modes().first();
    }

    mode.map(|m| (*m, fallback))
}

fn get_edid_info(
    device: &DrmDevice,
    connector: connector::Handle,
) -> anyhow::Result<libdisplay_info::info::Info> {
    let (_, info, value) =
        find_drm_property(device, connector, "EDID").context("no EDID property")?;
    let blob = info
        .value_type()
        .convert_value(value)
        .as_blob()
        .context("EDID was not blob type")?;
    let data = device
        .get_property_blob(blob)
        .context("error getting EDID blob value")?;
    libdisplay_info::info::Info::parse_edid(&data).context("error parsing EDID")
}

impl<'a> ConnectorProperties<'a> {
    fn try_new(device: &'a DrmDevice, connector: connector::Handle) -> anyhow::Result<Self> {
        let prop_vals = device
            .get_properties(connector)
            .context("error getting properties")?;

        let mut properties = Vec::new();

        for (prop, value) in prop_vals {
            let info = device
                .get_property(prop)
                .context("error getting property")?;

            properties.push((info, value));
        }

        Ok(Self {
            device,
            connector,
            properties,
            has_change: false,
            requests: AtomicModeReq::new(),
        })
    }

    fn find(&self, name: &std::ffi::CStr) -> anyhow::Result<&(property::Info, property::RawValue)> {
        for prop in &self.properties {
            if prop.0.name() == name {
                return Ok(prop);
            }
        }

        Err(anyhow!("couldn't find property: {name:?}"))
    }

    fn get_panel_orientation(&self) -> anyhow::Result<Transform> {
        let (info, value) = self.find(c"panel orientation")?;
        match info.value_type().convert_value(*value) {
            property::Value::Enum(Some(val)) => match val.value() {
                // "Normal"
                0 => Ok(Transform::Normal),
                // "Upside Down"
                1 => Ok(Transform::_180),
                // "Left Side Up"
                2 => Ok(Transform::_90),
                // "Right Side Up"
                3 => Ok(Transform::_270),
                _ => bail!("panel orientation has invalid value: {:?}", val),
            },
            _ => bail!("panel orientation has wrong value type"),
        }
    }

    fn reset_hdr(&mut self) -> anyhow::Result<()> {
        const DRM_MODE_COLORIMETRY_DEFAULT: u64 = 0;

        let (info, value) = self.find(c"HDR_OUTPUT_METADATA")?;

        let property::ValueType::Blob = info.value_type() else {
            bail!("wrong property type")
        };
        if *value != 0 {
            self.requests
                .add_raw_property(self.connector.into(), info.handle(), 0);
            self.has_change = true;
        }

        let (info, value) = self.find(c"Colorspace")?;
        let property::ValueType::Enum(_) = info.value_type() else {
            bail!("wrong property type")
        };
        if *value != DRM_MODE_COLORIMETRY_DEFAULT {
            self.requests.add_raw_property(
                self.connector.into(),
                info.handle(),
                DRM_MODE_COLORIMETRY_DEFAULT,
            );
            self.has_change = true;
        }

        Ok(())
    }

    fn set_max_bpc(&mut self, max_bpc: MaxBpc) -> anyhow::Result<u64> {
        let (info, value) = self.find(c"max bpc")?;

        let property::ValueType::UnsignedRange(min, max) = info.value_type() else {
            bail!("wrong property type")
        };

        let max_bpc = max_bpc.0 as u64;
        if !(min..=max).contains(&max_bpc) {
            bail!("max-bpc {max_bpc} outside valid range of [{min}, {max}]");
        }

        let property::Value::UnsignedRange(value) = info.value_type().convert_value(*value) else {
            bail!("wrong property type")
        };

        if value != max_bpc {
            self.requests.add_raw_property(
                self.connector.into(),
                info.handle(),
                property::Value::UnsignedRange(max_bpc).into(),
            );
            self.has_change = true;
        }

        Ok(max_bpc)
    }

    fn commit(&mut self) -> anyhow::Result<()> {
        if self.has_change {
            self.device.atomic_commit(
                AtomicCommitFlags::ALLOW_MODESET,
                std::mem::take(&mut self.requests),
            )?;
        }

        Ok(())
    }
}

fn set_connector_properties(
    props: &mut ConnectorProperties,
    max_bpc: Option<MaxBpc>,
    reset_hdr: bool,
) {
    if let Some(max_bpc) = max_bpc {
        if let Err(err) = props.set_max_bpc(max_bpc) {
            debug!("failed to set `max bpc` property: {err}");
        }
    }

    if reset_hdr {
        if let Err(err) = props.reset_hdr() {
            debug!("failed to set HDR properties: {err}");
        }
    }

    if let Err(err) = props.commit() {
        warn!("failed to atomically commit properties: {err}");
    }
}

fn is_vrr_capable(device: &DrmDevice, connector: connector::Handle) -> Option<bool> {
    let (_, info, value) = find_drm_property(device, connector, "vrr_capable")?;
    info.value_type().convert_value(value).as_boolean()
}

fn set_gamma_for_crtc(
    device: &DrmDevice,
    crtc: crtc::Handle,
    gamma_length: u32,
    ramp: Option<&[u16]>,
) -> anyhow::Result<()> {
    let _span = tracy_client::span!("set_gamma_for_crtc");

    let gamma_length = gamma_length as usize;

    let mut temp;
    let ramp = if let Some(ramp) = ramp {
        ensure!(ramp.len() == gamma_length * 3, "wrong gamma length");
        ramp
    } else {
        let _span = tracy_client::span!("generate linear gamma");

        // The legacy API provides no way to reset the gamma, so set a linear one manually.
        temp = vec![0u16; gamma_length * 3];

        let (red, rest) = temp.split_at_mut(gamma_length);
        let (green, blue) = rest.split_at_mut(gamma_length);
        let denom = gamma_length as u64 - 1;
        for (i, ((r, g), b)) in zip(zip(red, green), blue).enumerate() {
            let value = (0xFFFFu64 * i as u64 / denom) as u16;
            *r = value;
            *g = value;
            *b = value;
        }

        &temp
    };

    let (red, ramp) = ramp.split_at(gamma_length);
    let (green, blue) = ramp.split_at(gamma_length);

    device
        .set_gamma(crtc, red, green, blue)
        .context("error setting gamma")?;

    Ok(())
}

fn format_connector_name(connector: &connector::Info) -> String {
    format!(
        "{}-{}",
        connector.interface().as_str(),
        connector.interface_id(),
    )
}

fn make_output_name(
    device: &DrmDevice,
    connector: connector::Handle,
    connector_name: String,
) -> OutputName {
    let info = get_edid_info(device, connector)
        .map_err(|err| warn!("error getting EDID info for {connector_name}: {err:?}"))
        .ok();
    OutputName {
        connector: connector_name,
        make: info.as_ref().and_then(|info| info.make()),
        model: info.as_ref().and_then(|info| info.model()),
        serial: info.as_ref().and_then(|info| info.serial()),
    }
}

/// Initializes the libinput plugin system.
///
/// # Safety
///
/// This function must be called before libinput iterates through the devices, i.e. before
/// libinput_udev_assign_seat() or the first call to libinput_path_add_device().
unsafe fn init_libinput_plugin_system(libinput: &Libinput) {
    #[cfg(have_libinput_plugin_system)]
    unsafe {
        use std::ffi::{c_char, c_int, CString};
        use std::os::unix::ffi::OsStringExt;

        use directories::BaseDirs;
        use input::ffi::libinput;
        use input::AsRaw as _;

        extern "C" {
            fn libinput_plugin_system_append_path(libinput: *const libinput, path: *const c_char);
            fn libinput_plugin_system_append_default_paths(libinput: *const libinput);
            fn libinput_plugin_system_load_plugins(
                libinput: *const libinput,
                flags: c_int,
            ) -> c_int;
        }
        const LIBINPUT_PLUGIN_SYSTEM_FLAG_NONE: c_int = 0;
        let libinput = libinput.as_raw();

        // Also load plugins from $XDG_CONFIG_HOME/libinput/plugins.
        if let Some(dirs) = BaseDirs::new() {
            let mut plugins_dir = dirs.config_dir().to_path_buf();
            plugins_dir.push("libinput");
            plugins_dir.push("plugins");
            if let Ok(plugins_dir) = CString::new(plugins_dir.into_os_string().into_vec()) {
                libinput_plugin_system_append_path(libinput, plugins_dir.as_ptr());
            }
        }

        libinput_plugin_system_append_default_paths(libinput);
        libinput_plugin_system_load_plugins(libinput, LIBINPUT_PLUGIN_SYSTEM_FLAG_NONE);
    }
    #[cfg(not(have_libinput_plugin_system))]
    let _ = libinput;
}

#[cfg(test)]
mod tests {
    use insta::assert_debug_snapshot;
    use niri_config::output::Modeline;
    use niri_ipc::{HSyncPolarity, VSyncPolarity};

    use super::*;

    #[test]
    fn test_calculate_drmmode_from_modeline() {
        let modeline1 = Modeline {
            clock: 173.0,
            hdisplay: 1920,
            vdisplay: 1080,
            hsync_start: 2048,
            hsync_end: 2248,
            htotal: 2576,
            vsync_start: 1083,
            vsync_end: 1088,
            vtotal: 1120,
            hsync_polarity: HSyncPolarity::NHSync,
            vsync_polarity: VSyncPolarity::PVSync,
        };
        assert_debug_snapshot!(calculate_drm_mode_from_modeline(&modeline1).unwrap(), @r#"
        Mode {
            name: "1920x1080@59.96",
            clock: 173000,
            size: (
                1920,
                1080,
            ),
            hsync: (
                2048,
                2248,
                2576,
            ),
            vsync: (
                1083,
                1088,
                1120,
            ),
            hskew: 0,
            vscan: 0,
            vrefresh: 60,
            mode_type: ModeTypeFlags(
                USERDEF,
            ),
        }
        "#);
        let modeline2 = Modeline {
            clock: 452.5,
            hdisplay: 1920,
            vdisplay: 1080,
            hsync_start: 2088,
            hsync_end: 2296,
            htotal: 2672,
            vsync_start: 1083,
            vsync_end: 1088,
            vtotal: 1177,
            hsync_polarity: HSyncPolarity::NHSync,
            vsync_polarity: VSyncPolarity::PVSync,
        };
        assert_debug_snapshot!(calculate_drm_mode_from_modeline(&modeline2).unwrap(), @r#"
        Mode {
            name: "1920x1080@143.88",
            clock: 452500,
            size: (
                1920,
                1080,
            ),
            hsync: (
                2088,
                2296,
                2672,
            ),
            vsync: (
                1083,
                1088,
                1177,
            ),
            hskew: 0,
            vscan: 0,
            vrefresh: 144,
            mode_type: ModeTypeFlags(
                USERDEF,
            ),
        }
        "#);
    }

    #[test]
    fn test_calc_cvt() {
        // Crosschecked with other calculators like the cvt commandline utility.
        assert_debug_snapshot!(calculate_mode_cvt(1920, 1080, 60.0), @r#"
        Mode {
            name: "1920x1080@59.96",
            clock: 173000,
            size: (
                1920,
                1080,
            ),
            hsync: (
                2048,
                2248,
                2576,
            ),
            vsync: (
                1083,
                1088,
                1120,
            ),
            hskew: 0,
            vscan: 0,
            vrefresh: 60,
            mode_type: ModeTypeFlags(
                USERDEF,
            ),
        }
        "#);
        assert_debug_snapshot!(calculate_mode_cvt(1920, 1080, 144.0), @r#"
        Mode {
            name: "1920x1080@143.88",
            clock: 452500,
            size: (
                1920,
                1080,
            ),
            hsync: (
                2088,
                2296,
                2672,
            ),
            vsync: (
                1083,
                1088,
                1177,
            ),
            hskew: 0,
            vscan: 0,
            vrefresh: 144,
            mode_type: ModeTypeFlags(
                USERDEF,
            ),
        }
        "#);
    }

    #[test]
    fn test_calc_cvt_extreme_size() {
        // Width and height come from the client through set_custom_mode, so the timing sums must
        // not overflow u16.
        for (width, height) in [(u16::MAX, u16::MAX), (u16::MAX, 1), (1, u16::MAX)] {
            calculate_mode_cvt(width, height, 60.0);
        }
    }

    #[test]
    fn test_gpu_gate_stops_new_access_and_drains_existing_access() {
        let gate = GpuGate::new();
        let active = gate.acquire_guard(0).unwrap();
        assert_eq!(gate.active_access_guards.load(Ordering::SeqCst), 1);

        gate.open_allowed.store(false, Ordering::SeqCst);
        assert!(gate.acquire_guard(0).is_none());

        gate.pm_generation.fetch_add(1, Ordering::SeqCst);
        gate.open_allowed.store(true, Ordering::SeqCst);
        assert!(gate.acquire_guard(0).is_none());
        assert_eq!(gate.active_access_guards.load(Ordering::SeqCst), 1);

        drop(active);
        assert_eq!(gate.active_access_guards.load(Ordering::SeqCst), 0);
        assert!(gate.acquire_guard(1).is_some());
    }

    #[test]
    fn hotplug_during_cooldown_defers_only_one_wakeup() {
        let now = Instant::now();
        let retry_at = now + Duration::from_secs(2);
        let mut waking = PowerState::WakingUp {
            generation: 7,
            hotplug: WakeHotplug::Listen,
        };
        assert_eq!(waking.wakeup_failed(now), None);
        assert_eq!(waking.hotplug_wakeup_at(now), Some(retry_at));
        assert_eq!(
            waking.hotplug_wakeup_at(retry_at - Duration::from_millis(1)),
            Some(retry_at)
        );

        let mut deferred = PowerState::WakingUp {
            generation: 8,
            hotplug: WakeHotplug::Deferred,
        };
        assert_eq!(deferred.wakeup_failed(retry_at), None);
        let next_retry_at = retry_at + Duration::from_secs(2);
        assert_eq!(
            deferred.hotplug_wakeup_at(next_retry_at - Duration::from_millis(1)),
            None
        );
        assert_eq!(
            deferred.hotplug_wakeup_at(next_retry_at),
            Some(next_retry_at)
        );

        assert_eq!(PowerState::Suspended.hotplug_wakeup_at(now), Some(now));
        assert_eq!(PowerState::Active.hotplug_wakeup_at(now), None);
    }

    #[test]
    fn retry_failed_output_after_cooldown_on_config_change() {
        let failed_at = Instant::now();
        let mut state = PowerState::WakingUp {
            generation: 1,
            hotplug: WakeHotplug::Listen,
        };
        assert_eq!(state.wakeup_failed(failed_at), None);

        let retry_at = failed_at + Duration::from_secs(2);
        assert!(!state.should_wake_for_output(retry_at - Duration::from_millis(1), true));
        assert!(!state.should_wake_for_output(retry_at, false));
        assert!(state.should_wake_for_output(retry_at, true));
        assert!(PowerState::Suspended.should_wake_for_output(failed_at, false));
    }

    #[test]
    fn hotplug_during_first_wake_dispatches_one_retry_if_wake_fails() {
        struct Fixture {
            power: GpuPowerState,
            wakeups: Vec<Instant>,
        }

        fn retry(when: Instant, fixture: &mut Fixture) {
            fixture.power.wakeup_timer = None;
            if fixture.power.state.deferred_hotplug_due(when) {
                fixture.wakeups.push(when);
                fixture.power.state = PowerState::WakingUp {
                    generation: 2,
                    hotplug: WakeHotplug::Deferred,
                };
            }
        }

        let failed_at = Instant::now() - Duration::from_secs(6);
        let retry_at = failed_at + Duration::from_secs(2);
        let mut fixture = Fixture {
            power: GpuPowerState::new(false),
            wakeups: Vec::new(),
        };
        fixture.power.state = PowerState::WakingUp {
            generation: 1,
            hotplug: WakeHotplug::Listen,
        };
        let mut event_loop = smithay::reexports::calloop::EventLoop::try_new().unwrap();

        assert_eq!(fixture.power.state.hotplug_wakeup_at(failed_at), None);
        assert_eq!(fixture.power.state.hotplug_wakeup_at(failed_at), None);
        fixture
            .power
            .fail_wakeup(&event_loop.handle(), failed_at, retry)
            .unwrap();
        assert!(!fixture
            .power
            .state
            .deferred_hotplug_due(retry_at - Duration::from_millis(1)));
        event_loop.dispatch(Duration::ZERO, &mut fixture).unwrap();
        assert_eq!(fixture.wakeups, [retry_at]);

        assert_eq!(fixture.power.state.hotplug_wakeup_at(retry_at), None);
        fixture
            .power
            .fail_wakeup(&event_loop.handle(), retry_at, retry)
            .unwrap();
        event_loop.dispatch(Duration::ZERO, &mut fixture).unwrap();
        assert_eq!(fixture.wakeups, [retry_at]);
    }

    #[test]
    fn cold_init_retries_once_after_setup_failure_or_pending_hotplug() {
        struct Fixture {
            pending: PendingDeviceInit,
            attempts: Vec<Instant>,
        }

        fn retry(when: Instant, fixture: &mut Fixture) {
            fixture.pending.timer_token = None;
            if fixture.pending.state.deferred_hotplug_due(when) {
                fixture.attempts.push(when);
                fixture.pending = PendingDeviceInit::new(2, WakeHotplug::Deferred);
            }
        }

        for (failure, hotplug, expect_retry) in [
            (InitFailure::Wakeup, false, false),
            (InitFailure::Wakeup, true, true),
            (InitFailure::Setup, false, true),
        ] {
            let failed_at = Instant::now() - Duration::from_secs(6);
            let retry_at = failed_at + Duration::from_secs(2);
            let mut fixture = Fixture {
                pending: PendingDeviceInit::new(1, WakeHotplug::Listen),
                attempts: Vec::new(),
            };
            let mut event_loop = smithay::reexports::calloop::EventLoop::try_new().unwrap();
            if hotplug {
                assert_eq!(fixture.pending.state.hotplug_wakeup_at(failed_at), None);
                assert_eq!(fixture.pending.state.hotplug_wakeup_at(failed_at), None);
            }
            fixture
                .pending
                .fail(&event_loop.handle(), failed_at, failure, retry)
                .unwrap();
            event_loop.dispatch(Duration::ZERO, &mut fixture).unwrap();

            if expect_retry {
                assert_eq!(fixture.attempts, [retry_at], "{failure:?}");
                if hotplug {
                    assert_eq!(fixture.pending.state.hotplug_wakeup_at(retry_at), None);
                }
                fixture
                    .pending
                    .fail(&event_loop.handle(), retry_at, failure, retry)
                    .unwrap();
                event_loop.dispatch(Duration::ZERO, &mut fixture).unwrap();
                assert_eq!(fixture.attempts, [retry_at], "{failure:?}");
            } else {
                assert!(fixture.attempts.is_empty());
            }
        }
    }

    #[test]
    fn removing_pending_device_cancels_its_cold_hotplug_retry() {
        let failure = Instant::now() - Duration::from_secs(3);
        let mut pending = PendingDeviceInit::new(1, WakeHotplug::Listen);
        let worker = pending.wakeup_state.clone();
        pending.state.hotplug_wakeup_at(failure);
        let mut event_loop = smithay::reexports::calloop::EventLoop::<usize>::try_new().unwrap();

        pending
            .fail(
                &event_loop.handle(),
                failure,
                InitFailure::Wakeup,
                |_, wakeups| *wakeups += 1,
            )
            .unwrap();
        assert!(pending.timer_token.is_some());
        pending.cancel(&event_loop.handle());

        let mut wakeups = 0;
        event_loop.dispatch(Duration::ZERO, &mut wakeups).unwrap();
        assert_eq!(wakeups, 0);
        assert!(matches!(*worker.lock().unwrap(), WakeupState::Cancelled));
    }

    #[test]
    fn ignoring_a_pending_device_cancels_its_worker_and_retry() {
        let [ignored, unplugged, kept] = [0, 1, 2];
        let mut event_loop = smithay::reexports::calloop::EventLoop::try_new().unwrap();
        let handle = event_loop.handle();

        let mut workers = HashMap::new();
        let mut pending_inits = HashMap::new();
        for node in [ignored, unplugged, kept] {
            let mut pending = PendingDeviceInit::new(1, WakeHotplug::Listen);
            workers.insert(node, pending.wakeup_state.clone());
            schedule_wakeup_timer(
                &handle,
                &mut pending.timer_token,
                Timer::immediate(),
                move |_, retries: &mut Vec<_>| retries.push(node),
            )
            .unwrap();
            pending_inits.insert(node, pending);
        }

        prune_pending_device_inits(
            &mut pending_inits,
            &handle,
            &HashSet::from([ignored]),
            |node| [ignored, kept].contains(node),
        );

        let mut retries = Vec::new();
        event_loop.dispatch(Duration::ZERO, &mut retries).unwrap();
        assert_eq!(retries, [kept]);
        assert_eq!(pending_inits.len(), 1);
        assert!(pending_inits.contains_key(&kept));
        for node in [ignored, unplugged] {
            assert!(matches!(
                *workers[&node].lock().unwrap(),
                WakeupState::Cancelled
            ));
        }
        assert!(matches!(
            *workers[&kept].lock().unwrap(),
            WakeupState::Pending
        ));
    }

    #[test]
    fn connector_probe_excludes_only_unreadable_connectors() {
        struct Card(std::fs::File);
        impl AsFd for Card {
            fn as_fd(&self) -> BorrowedFd<'_> {
                self.0.as_fd()
            }
        }
        impl smithay::reexports::drm::Device for Card {}
        impl Device for Card {
            fn get_connector(
                &self,
                _: connector::Handle,
                force_probe: bool,
            ) -> io::Result<connector::Info> {
                assert!(force_probe);
                Err(io::Error::from_raw_os_error(libc::EIO))
            }
        }

        let failed = control::from_u32(17).unwrap();
        let other = control::from_u32(18).unwrap();
        let card = Card(std::fs::File::open("/dev/null").unwrap());
        let probe = ConnectorProbe {
            drm: &card,
            unreadable: RefCell::default(),
        };
        assert_eq!(
            probe
                .get_connector(failed, true)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EIO)
        );
        let partial = ConnectorScan::Scanned {
            unreadable: probe.unreadable.into_inner(),
        };
        assert!(!partial.is_complete());
        assert!(!partial.is_current(failed));
        assert!(partial.is_current(other));

        assert!(!ConnectorScan::Unavailable.is_complete());
        assert!(!ConnectorScan::Unavailable.is_current(other));
        let retry = ConnectorScan::Scanned {
            unreadable: HashSet::new(),
        };
        assert!(retry.is_complete());
        assert!(retry.is_current(failed));
        assert!(retry.is_current(other));
    }

    #[test]
    fn resume_leaves_only_known_disconnected_gpus_asleep() {
        use connector::State::{Connected, Disconnected, Unknown};

        let complete = || ConnectorScan::Scanned {
            unreadable: HashSet::new(),
        };
        let suspended = Some(PowerState::Suspended);
        let disconnected = || [Disconnected].into_iter();
        let mut scan = complete();
        // PrepareForSleep and PauseSession can both run before a single resume.
        for _ in 0..2 {
            scan.pause(suspended, disconnected());
            assert!(!scan.needs_resume_probe(false));
            assert!(scan.needs_resume_probe(true));
        }

        let hotplug = UdevEvent::Changed { device_id: 2 };
        scan.on_paused_udev(1, &hotplug);
        assert!(!scan.needs_resume_probe(false));
        scan.on_paused_udev(2, &hotplug);
        assert!(scan.needs_resume_probe(false));
        scan.pause(suspended, disconnected());
        assert!(scan.needs_resume_probe(false));

        let waking = PowerState::WakingUp {
            generation: 1,
            hotplug: WakeHotplug::Pending,
        };
        for (power, state) in [
            (suspended, Connected),
            (suspended, Unknown),
            (Some(waking), Disconnected),
            (Some(PowerState::Active), Disconnected),
            (None, Disconnected),
        ] {
            let mut scan = complete();
            scan.pause(power, [Disconnected, state].into_iter());
            assert!(scan.needs_resume_probe(false));
        }

        let mut partial = ConnectorScan::Scanned {
            unreadable: HashSet::from([control::from_u32(17).unwrap()]),
        };
        partial.pause(suspended, disconnected());
        assert!(partial.needs_resume_probe(false));
    }

    #[test]
    fn resume_reopens_a_replaced_drm_node() {
        let id = 2;
        let path = PathBuf::from("/dev/dri/card1");
        let devices = || HashMap::from([(id, path.clone())]);
        let mut scan = ConnectorScan::PausedIdle;
        scan.on_paused_udev(id, &UdevEvent::Removed { device_id: 1 });
        assert!(!scan.needs_resume_probe(false));
        assert!(!scan.take_device_for_resume(id, false, &mut HashMap::new()));
        scan.on_paused_udev(id, &UdevEvent::Changed { device_id: id });
        let mut new = devices();
        assert!(scan.take_device_for_resume(id, false, &mut new));
        assert!(new.is_empty());
        assert!(scan.needs_resume_probe(false));

        scan.on_paused_udev(id, &UdevEvent::Removed { device_id: id });
        assert!(!scan.take_device_for_resume(id, false, &mut HashMap::new()));
        scan.on_paused_udev(
            id,
            &UdevEvent::Added {
                device_id: id,
                path: path.clone(),
            },
        );
        scan.on_paused_udev(id, &UdevEvent::Changed { device_id: id });
        scan.pause(Some(PowerState::Suspended), std::iter::empty());
        let mut new = devices();
        assert!(!scan.take_device_for_resume(id, false, &mut new));
        assert_eq!(new.get(&id), Some(&path));
        assert!(!scan.take_device_for_resume(id, true, &mut new));
        assert!(new.is_empty());
    }

    #[test]
    fn connector_scan_retry_only_runs_once_for_live_registration() {
        let mut event_loop = smithay::reexports::calloop::EventLoop::try_new().unwrap();
        let handle = event_loop.handle();
        let make_device = || {
            handle
                .insert_source(Timer::from_duration(Duration::from_secs(60)), |_, _, _| {
                    TimeoutAction::Drop
                })
                .unwrap()
        };
        let first = make_device();

        struct Fixture {
            device: Option<RegistrationToken>,
            scans: Vec<Option<RegistrationToken>>,
        }
        let mut fixture = Fixture {
            device: Some(first),
            scans: Vec::new(),
        };
        let schedule = |token| {
            schedule_connector_scan_retry(
                &handle,
                Timer::immediate(),
                token,
                |fixture: &mut Fixture| fixture.device,
                |fixture| fixture.scans.push(fixture.device),
            )
            .unwrap();
        };

        schedule(first);
        event_loop.dispatch(Duration::ZERO, &mut fixture).unwrap();
        event_loop.dispatch(Duration::ZERO, &mut fixture).unwrap();
        assert_eq!(fixture.scans, [Some(first)]);

        schedule(first);
        handle.remove(first);
        let replacement = make_device();
        assert_ne!(first, replacement);
        fixture.device = Some(replacement);
        event_loop.dispatch(Duration::ZERO, &mut fixture).unwrap();
        assert_eq!(fixture.scans, [Some(first)]);

        schedule(replacement);
        fixture.device = None;
        event_loop.dispatch(Duration::ZERO, &mut fixture).unwrap();
        assert_eq!(fixture.scans, [Some(first)]);
    }

    #[test]
    fn idle_rescan_preserves_the_deadline_and_activity_cancels_it() {
        let mut event_loop = smithay::reexports::calloop::EventLoop::<usize>::try_new().unwrap();
        let handle = event_loop.handle();
        let mut power = GpuPowerState::new(false);
        let suspend = |_, _: &mut (), count: &mut usize| {
            *count += 1;
            TimeoutAction::Drop
        };
        let mut fired = 0;

        // Model a hotplug just before the existing timer is dispatched.
        let timer = handle.insert_source(Timer::immediate(), suspend).unwrap();
        power.suspend_timer = Some(timer);
        assert!(!power.update_suspend_timer(&handle, true, suspend).unwrap());
        assert_eq!(power.suspend_timer, Some(timer));
        event_loop.dispatch(Duration::ZERO, &mut fired).unwrap();
        assert_eq!(fired, 1);

        power.suspend_timer = Some(handle.insert_source(Timer::immediate(), suspend).unwrap());
        assert!(!power.update_suspend_timer(&handle, false, suspend).unwrap());
        assert!(power.suspend_timer.is_none());
        event_loop.dispatch(Duration::ZERO, &mut fired).unwrap();
        assert_eq!(fired, 1);
        assert!(power.update_suspend_timer(&handle, true, suspend).unwrap());
        assert!(power.suspend_timer.is_some());
    }

    #[test]
    fn test_migrate_gpu_power_state_cancels_timers() {
        let [early, actual] = [0, 1];
        let mut event_loop = smithay::reexports::calloop::EventLoop::<usize>::try_new().unwrap();
        let mut power = GpuPowerState::new(false);
        for timer in [&mut power.suspend_timer, &mut power.wakeup_timer] {
            *timer = Some(
                event_loop
                    .handle()
                    .insert_source(Timer::immediate(), |_, _, fired| {
                        *fired += 1;
                        TimeoutAction::Drop
                    })
                    .unwrap(),
            );
        }
        let worker = power.wakeup_state.clone();
        let mut powers = HashMap::from([(early, power)]);
        migrate_gpu_power_state(&mut powers, early, actual, &event_loop.handle());
        let mut fired = 0;
        event_loop.dispatch(Duration::ZERO, &mut fired).unwrap();
        assert_eq!(fired, 0);
        assert!(powers.is_empty());
        assert!(matches!(*worker.lock().unwrap(), WakeupState::Cancelled));

        let mut power = GpuPowerState::new(false);
        power.suspend_timer = Some(
            event_loop
                .handle()
                .insert_source(Timer::immediate(), |_, _, fired| {
                    *fired += 1;
                    TimeoutAction::Drop
                })
                .unwrap(),
        );
        powers.insert(actual, power);
        migrate_gpu_power_state(&mut powers, actual, actual, &event_loop.handle());
        event_loop.dispatch(Duration::ZERO, &mut fired).unwrap();
        assert_eq!(fired, 1);
        assert!(powers.contains_key(&actual));
    }

    #[test]
    fn wakeup_result_hands_over_fd_only_for_matching_generation() {
        let (mut reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let file = std::fs::File::from(std::os::fd::OwnedFd::from(writer));
        let mut state = WakeupState::Woken {
            file,
            generation: 7,
        };
        assert!(state.take_result(6).is_none());
        let mut fd = state.take_result(7).unwrap().unwrap().unwrap();
        assert!(state.take_result(7).unwrap().is_err());

        use std::io::{Read, Write};
        fd.write_all(b"x").unwrap();
        let mut byte = [0];
        reader.read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b"x");

        let mut state = WakeupState::WokenNoFd { generation: 9 };
        assert!(state.take_result(8).is_none());
        assert!(state.take_result(9).unwrap().unwrap().is_none());
        assert!(state.take_result(9).unwrap().is_err());
    }
}
