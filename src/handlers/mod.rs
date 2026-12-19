pub mod background_effect;
mod compositor;
pub mod image_copy_capture;
mod layer_shell;
pub mod virtual_keyboard;
mod xdg_shell;

use std::fs::File;
use std::io::Write;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::time::Duration;
use std::{iter, thread};

use smithay::backend::allocator::dmabuf::{Dmabuf, DmabufSource};
use smithay::backend::drm::DrmNode;
use smithay::backend::input::{InputEvent, TabletToolDescriptor};
use smithay::backend::renderer::utils::with_renderer_surface_state;
use smithay::desktop::{PopupKind, PopupManager};
use smithay::input::dnd::{self, DnDGrab, DndGrabHandler, DndTarget};
use smithay::input::pointer::{
    self, CursorIcon, CursorImageStatus, Focus, PointerGrab, PointerHandle,
};
use smithay::input::tablet::TabletSeatHandler;
use smithay::input::{keyboard, Seat, SeatHandler, SeatState};
use smithay::output::Output;
use smithay::reexports::calloop::Interest;
use smithay::reexports::rustix::fs::{fcntl_setfl, OFlags};
use smithay::reexports::wayland_protocols::ext::session_lock::v1::server::ext_session_lock_v1::ExtSessionLockV1;
use smithay::reexports::wayland_protocols_wlr::screencopy::v1::server::zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_pointer::WlPointer;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::Resource;
use smithay::utils::{Logical, Point, Rectangle, Serial, Size};
use smithay::wayland::compositor::{get_parent, with_states, SubsurfaceCachedState};
use smithay::wayland::dmabuf::{DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier};
use smithay::wayland::drm_lease::{
    DrmLease, DrmLeaseBuilder, DrmLeaseHandler, DrmLeaseRequest, DrmLeaseState, LeaseRejected,
};
use smithay::wayland::fractional_scale::FractionalScaleHandler;
use smithay::wayland::idle_inhibit::IdleInhibitHandler;
use smithay::wayland::idle_notify::{IdleNotifierHandler, IdleNotifierState};
use smithay::wayland::input_method::{InputMethodHandler, PopupSurface};
use smithay::wayland::keyboard_shortcuts_inhibit::{
    KeyboardShortcutsInhibitHandler, KeyboardShortcutsInhibitState, KeyboardShortcutsInhibitor,
};
use smithay::wayland::output::OutputHandler;
use smithay::wayland::pointer_constraints::{
    with_pointer_constraint, ConstraintRemove, PointerConstraint, PointerConstraintsHandler,
};
use smithay::wayland::pointer_warp::PointerWarpHandler;
use smithay::wayland::security_context::{
    SecurityContext, SecurityContextHandler, SecurityContextListenerSource,
};
use smithay::wayland::selection::data_device::{
    set_data_device_focus, DataDeviceHandler, DataDeviceState, WaylandDndGrabHandler,
};
use smithay::wayland::selection::ext_data_control::{
    DataControlHandler as ExtDataControlHandler, DataControlState as ExtDataControlState,
};
use smithay::wayland::selection::primary_selection::{
    set_primary_focus, PrimarySelectionHandler, PrimarySelectionState,
};
use smithay::wayland::selection::wlr_data_control::{
    DataControlHandler as WlrDataControlHandler, DataControlState as WlrDataControlState,
};
use smithay::wayland::selection::{SelectionHandler, SelectionTarget};
use smithay::wayland::session_lock::{
    LockSurface, SessionLockHandler, SessionLockManagerState, SessionLocker,
};
use smithay::wayland::text_input::TextInputActivation;
use smithay::wayland::virtual_pointer::{VirtualPointerBackend, VirtualPointerHandler};
use smithay::wayland::xdg_activation::{
    XdgActivationHandler, XdgActivationState, XdgActivationToken, XdgActivationTokenData,
};

pub use crate::handlers::xdg_shell::KdeDecorationsModeState;
use crate::input::click_grab::ClickGrab;
use crate::input::has_bind_shadowing_xx_hotkey;
use crate::layout::workspace::WorkspaceId;
use crate::layout::{ActivateWindow, LayoutElement};
use crate::niri::{ClientState, DndIcon, LockState, NewClient, State};
use crate::protocols::ext_workspace::{self, ExtWorkspaceHandler, ExtWorkspaceManagerState};
use crate::protocols::foreign_toplevel::{
    self, ForeignToplevelHandler, ForeignToplevelManagerState,
};
use crate::protocols::gamma_control::{GammaControlHandler, GammaControlManagerState};
use crate::protocols::mutter_x11_interop::MutterX11InteropHandler;
use crate::protocols::output_management::{OutputManagementHandler, OutputManagementManagerState};
use crate::protocols::screencopy::{Screencopy, ScreencopyHandler, ScreencopyManagerState};
use crate::protocols::xx_hotkey::{XxHotkeyHandler, XxHotkeyManagerState};
use crate::render_helpers::CaptureBuffer;
use crate::utils::{output_size, send_scale_transform};

pub const XDG_ACTIVATION_TOKEN_TIMEOUT: Duration = Duration::from_secs(10);

impl SeatHandler for State {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<State> {
        &mut self.niri.seat_state
    }

    fn cursor_image(&mut self, _seat: &Seat<Self>, mut image: CursorImageStatus) {
        // FIXME: this hack should be removable once the screenshot UI is tracked with a
        // PointerFocus properly.
        if self.niri.screenshot_ui.is_open() {
            image = CursorImageStatus::Named(CursorIcon::Crosshair);
        }
        self.niri.cursor_manager.set_cursor_image(image);
        // FIXME: more granular
        self.niri.queue_redraw_all();
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&WlSurface>) {
        let dh = &self.niri.display_handle;
        let client = focused.and_then(|s| dh.get_client(s.id()).ok());
        set_data_device_focus(dh, seat, client.clone());
        set_primary_focus(dh, seat, client);
    }

    fn led_state_changed(&mut self, _seat: &Seat<Self>, led_state: keyboard::LedState) {
        self.update_keyboard_leds(led_state);
    }

    fn click_grab(
        &mut self,
        start_data: pointer::GrabStartData<Self>,
    ) -> impl pointer::PointerGrab<Self> {
        ClickGrab::new(start_data)
    }
}

impl TabletSeatHandler for State {
    type ToolFocus = WlSurface;

    fn tablet_tool_image(&mut self, _tool: &TabletToolDescriptor, image: CursorImageStatus) {
        // FIXME: tablet tools should have their own cursors.
        self.niri.cursor_manager.set_cursor_image(image);
        // FIXME: granular.
        self.niri.queue_redraw_all();
    }
}

impl PointerConstraintsHandler for State {
    fn new_constraint(&mut self, _surface: &WlSurface, _pointer: &PointerHandle<Self>) {
        // Pointer constraints track pointer focus internally, so make sure it's up to date before
        // activating a new one.
        self.refresh_pointer_contents();

        self.niri.maybe_activate_pointer_constraint();
    }

    fn cursor_position_hint(
        &mut self,
        surface: &WlSurface,
        pointer: &PointerHandle<Self>,
        location: Point<f64, Logical>,
    ) {
        let is_constraint_active = with_pointer_constraint(surface, pointer, |constraint| {
            constraint.is_some_and(|c| c.is_active())
        });

        if !is_constraint_active {
            return;
        }

        // Note: this is surface under pointer, not pointer focus. So if you start, say, a
        // middle-drag in Blender, then touchpad-swipe the window away, the surface under pointer
        // will change, even though the real pointer focus remains on the Blender surface due to
        // the click grab.
        //
        // Ideally we would just use the constraint surface, but we need its origin. So this is
        // more of a hack because pointer contents has the surface origin available.
        //
        // FIXME: use the constraint surface somehow, don't use pointer contents.
        let Some((ref surface_under_pointer, origin)) = self.niri.pointer_contents.surface else {
            return;
        };

        if surface_under_pointer != surface {
            return;
        }

        let mut root = surface.clone();
        while let Some(parent) = get_parent(&root) {
            root = parent;
        }

        let target = self
            .niri
            .output_for_root(&root)
            .and_then(|output| self.niri.global_space.output_geometry(output))
            .map_or(origin + location, |mut output_geometry| {
                // i32 sizes are exclusive, but f64 sizes are inclusive.
                output_geometry.size -= (1, 1).into();
                (origin + location).constrain(output_geometry.to_f64())
            });
        self.niri.pointer_constraint_position_hint = Some(target);
    }

    fn remove_constraint(
        &mut self,
        _surface: &WlSurface,
        pointer: &PointerHandle<Self>,
        reason: ConstraintRemove,
    ) {
        // Since a pointer constraint is broken when a surface loses pointer focus, and one surface
        // can only have a single pointer constraint at once, assume there can be only one
        // constraint active at once, and therefore the global position hint should come from that
        // one constraint that just got removed.
        let Some(target) = self.niri.pointer_constraint_position_hint.take() else {
            // The client never sent a position hint.
            return;
        };

        // If the constraint was broken by the pointer forcibly leaving the surface (e.g. the user
        // opened the overview), then it doesn't make much sense to warp it.
        if matches!(reason, ConstraintRemove::PointerLeave(_)) {
            return;
        }

        pointer.set_location(target);

        // Redraw to update the cursor position if it's visible.
        if self.niri.pointer_visibility.is_visible() {
            // FIXME: redraw only outputs overlapping the cursor.
            self.niri.queue_redraw_all();
        }
    }
}

impl PointerWarpHandler for State {
    fn warp_pointer(
        &mut self,
        surface: WlSurface,
        pointer: WlPointer,
        pos: Point<f64, Logical>,
        serial: Serial,
    ) {
        let handle = self.niri.seat.get_pointer().unwrap();
        if self.niri.tablet_cursor_location.is_some()
            || PointerHandle::from_resource(&pointer).as_ref() != Some(&handle)
            || handle.last_enter() != Some(serial)
        {
            return;
        }

        // Accept any surface in the subsurface tree of the pointer focus.
        let Some(focused) = handle.current_focus() else {
            return;
        };
        let (focused_root, focused_offset) = subsurface_root_and_offset(&focused);
        let (target_root, target_offset) = subsurface_root_and_offset(&surface);
        if focused_root != target_root {
            return;
        }

        let Some(size) = with_renderer_surface_state(&surface, |s| s.surface_size()).flatten()
        else {
            return;
        };
        let size = size.to_f64();
        if !(0. <= pos.x && pos.x < size.w && 0. <= pos.y && pos.y < size.h) {
            return;
        }

        // ClickGrab pins the focus origin from the click, and clients receive coordinates
        // relative to it, so use that origin and click output during an implicit grab. Otherwise,
        // look up the origin afresh since pointer_contents is not refreshed during transitions.
        let click_start = handle
            .with_grab(|_, grab| {
                grab.downcast_ref::<ClickGrab<Self>>()
                    .map(|grab| grab.start_data().clone())
            })
            .flatten();
        let in_click_grab = click_start.is_some();
        let (focus, ref_loc) = match click_start {
            Some(start) => (start.focus, start.location),
            None => {
                let loc = handle.current_location();
                (self.niri.contents_under(loc).surface, loc)
            }
        };
        let Some((_, focused_origin)) = focus.filter(|(focus, _)| *focus == focused) else {
            return;
        };
        let target = focused_origin - focused_offset + target_offset + pos;

        let under = self.niri.contents_under(target);
        let target_surface = under.surface.as_ref().map(|(surface, _)| surface);

        // Check that we're not trying to warp outside an active pointer constraint.
        let allowed = with_pointer_constraint(&focused, &handle, |constraint| {
            let Some(constraint) = constraint.filter(|c| c.is_active()) else {
                return true;
            };
            match &*constraint {
                PointerConstraint::Locked(_) => false,
                PointerConstraint::Confined(confine) => {
                    // A surface with pointer confinement can have an input-region hole in the
                    // middle which a confinement region check can miss. Check the point contents
                    // surface to catch this.
                    if target_surface != Some(&focused) {
                        return false;
                    };

                    let local = (target - focused_origin).to_i32_round();
                    confine.region().is_none_or(|region| region.contains(local))
                }
            }
        });
        if !allowed {
            return;
        }

        // Check that we're not trying to warp to a different output (when part of a surface is
        // off-screen).
        let Some((ref_output, _)) = self.niri.output_under(ref_loc) else {
            return;
        };
        if under.output.as_ref() != Some(ref_output) {
            return;
        }

        // Outside an implicit grab the warp changes pointer focus, so it must not land on
        // another client, on compositor UI or outside the input region.
        if !in_click_grab {
            let Some(target_surface) = target_surface else {
                return;
            };
            if target_surface.client() != focused.client() {
                return;
            }
        }

        self.move_cursor(target);
    }
}

/// Returns the root of the subsurface tree and the surface offset relative to it.
fn subsurface_root_and_offset(surface: &WlSurface) -> (WlSurface, Point<f64, Logical>) {
    let mut root = surface.clone();
    let mut offset = Point::default();
    while let Some(parent) = get_parent(&root) {
        offset += with_states(&root, |states| {
            states
                .cached_state
                .get::<SubsurfaceCachedState>()
                .current()
                .location
                .to_f64()
        });
        root = parent;
    }
    (root, offset)
}

impl InputMethodHandler for State {
    fn new_popup(&mut self, surface: PopupSurface) {
        let popup = PopupKind::InputMethod(surface);
        if let Some(output) = self.output_for_popup(&popup) {
            let scale = output.current_scale();
            let transform = output.current_transform();
            let wl_surface = popup.wl_surface();
            with_states(wl_surface, |data| {
                send_scale_transform(wl_surface, data, scale, transform);
            });
        }

        self.unconstrain_popup(&popup);

        if let Err(err) = self.niri.popups.track_popup(popup) {
            warn!("error tracking ime popup {err:?}");
        }
    }

    fn popup_repositioned(&mut self, surface: PopupSurface) {
        let popup = PopupKind::InputMethod(surface);
        self.unconstrain_popup(&popup);

        if let Some(output) = self.output_for_popup(&popup) {
            self.niri.queue_redraw(&output.clone());
        }
    }

    fn dismiss_popup(&mut self, surface: PopupSurface) {
        if let Some(parent) = surface.get_parent().map(|parent| parent.surface.clone()) {
            let popup = PopupKind::InputMethod(surface);
            if let Some(output) = self.output_for_popup(&popup) {
                self.niri.queue_redraw(&output.clone());
            }

            let _ = PopupManager::dismiss_popup(&parent, &popup);
        }
    }

    fn parent_geometry(&self, parent: &WlSurface) -> Rectangle<i32, Logical> {
        self.niri
            .layout
            .find_window_and_output(parent)
            .map(|(mapped, _)| mapped.window.geometry())
            .unwrap_or_default()
    }
}

impl TextInputActivation for State {}

impl KeyboardShortcutsInhibitHandler for State {
    fn keyboard_shortcuts_inhibit_state(&mut self) -> &mut KeyboardShortcutsInhibitState {
        &mut self.niri.keyboard_shortcuts_inhibit_state
    }

    fn new_inhibitor(&mut self, inhibitor: KeyboardShortcutsInhibitor) {
        // FIXME: show a confirmation dialog with a "remember for this application" kind of toggle.
        inhibitor.activate();
        self.niri
            .keyboard_shortcuts_inhibiting_surfaces
            .insert(inhibitor.wl_surface().clone(), inhibitor);
    }

    fn inhibitor_destroyed(&mut self, inhibitor: KeyboardShortcutsInhibitor) {
        self.niri
            .keyboard_shortcuts_inhibiting_surfaces
            .remove(&inhibitor.wl_surface().clone());
    }
}

impl SelectionHandler for State {
    type SelectionUserData = Arc<[u8]>;

    fn send_selection(
        &mut self,
        _ty: SelectionTarget,
        _mime_type: String,
        fd: OwnedFd,
        _seat: Seat<Self>,
        user_data: &Self::SelectionUserData,
    ) {
        let _span = tracy_client::span!("send_selection");

        let buf = user_data.clone();
        thread::spawn(move || {
            // Clear O_NONBLOCK, otherwise File::write_all() will stop halfway.
            if let Err(err) = fcntl_setfl(&fd, OFlags::empty()) {
                warn!("error clearing flags on selection target fd: {err:?}");
            }
            if let Err(err) = File::from(fd).write_all(&buf) {
                warn!("error writing selection: {err:?}");
            }
        });
    }
}

impl DataDeviceHandler for State {
    fn data_device_state(&mut self) -> &mut DataDeviceState {
        &mut self.niri.data_device_state
    }
}

impl WaylandDndGrabHandler for State {
    fn dnd_requested<S: dnd::Source>(
        &mut self,
        source: S,
        icon: Option<WlSurface>,
        seat: Seat<Self>,
        serial: Serial,
        type_: dnd::GrabType,
    ) {
        self.niri.dnd_icon = icon.map(|surface| DndIcon {
            surface,
            offset: Point::new(0, 0),
        });

        match type_ {
            dnd::GrabType::Pointer => {
                let pointer = seat.get_pointer().unwrap();
                let start_data = pointer.grab_start_data().unwrap();
                let grab =
                    DnDGrab::new_pointer(&self.niri.display_handle, start_data, source, seat);
                pointer.set_grab(self, grab, serial, Focus::Keep);
            }
            dnd::GrabType::Touch => {
                let touch = seat.get_touch().unwrap();
                let start_data = touch.grab_start_data().unwrap();
                let grab = DnDGrab::new_touch(&self.niri.display_handle, start_data, source, seat);
                touch.set_grab(self, grab, serial);
            }
        }

        // FIXME: more granular
        self.niri.queue_redraw_all();
    }
}

impl DndGrabHandler for State {
    fn dropped(
        &mut self,
        target: Option<DndTarget<'_, Self>>,
        validated: bool,
        _seat: Seat<Self>,
        location: Point<f64, Logical>,
    ) {
        let target: Option<&WlSurface> = target.map(DndTarget::into_inner);
        trace!("dnd dropped, target: {target:?}, validated: {validated}");

        // End DnD before activating a specific window below so that it takes precedence.
        self.niri.on_maybe_dnd_ended();

        // Activate the target output, since that's how Firefox drag-tab-into-new-window works for
        // example. On successful drop, additionally activate the target window.
        let mut activate_output = true;
        if let Some(target) = validated.then_some(target).flatten() {
            let root = self.niri.find_root_shell_surface(target);
            if let Some((mapped, _)) = self.niri.layout.find_window_and_output(&root) {
                let window = mapped.window.clone();
                self.niri.layout.activate_window(&window);
                self.niri.layer_shell_on_demand_focus = None;
                activate_output = false;
            }
        }

        if activate_output {
            // Find the output from drop coordinates.
            if let Some((output, _)) = self.niri.output_under(location) {
                let output = output.clone();
                self.niri.layout.focus_output(&output);
            }
        }
    }

    fn cancelled(&mut self, _seat: Seat<Self>, _location: Point<f64, Logical>) {
        trace!("dnd cancelled");

        self.niri.on_maybe_dnd_ended();
    }
}

impl crate::niri::Niri {
    fn on_maybe_dnd_ended(&mut self) {
        self.layout.dnd_end();
        self.dnd_icon = None;
        // FIXME: more granular
        self.queue_redraw_all();
    }
}

impl PrimarySelectionHandler for State {
    fn primary_selection_state(&mut self) -> &mut PrimarySelectionState {
        &mut self.niri.primary_selection_state
    }
}

impl WlrDataControlHandler for State {
    fn data_control_state(&mut self) -> &mut WlrDataControlState {
        &mut self.niri.wlr_data_control_state
    }
}

impl ExtDataControlHandler for State {
    fn data_control_state(&mut self) -> &mut ExtDataControlState {
        &mut self.niri.ext_data_control_state
    }
}

impl OutputHandler for State {
    fn output_bound(&mut self, output: Output, wl_output: WlOutput) {
        foreign_toplevel::on_output_bound(self, &output, &wl_output);
        ext_workspace::on_output_bound(self, &output, &wl_output);
    }
}

impl DmabufHandler for State {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.niri.dmabuf_state
    }

    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        if self.backend.import_dmabuf(&dmabuf) {
            let _ = notifier.successful::<State>();
        } else {
            notifier.failed();
        }
    }
}

impl SessionLockHandler for State {
    fn lock_state(&mut self) -> &mut SessionLockManagerState {
        &mut self.niri.session_lock_state
    }

    fn lock(&mut self, confirmation: SessionLocker) {
        self.niri.lock(confirmation);
    }

    fn unlock(&mut self) {
        self.niri.unlock();
        self.niri.activate_monitors(&mut self.backend);
        self.niri.notify_activity();
    }

    fn new_surface(&mut self, surface: LockSurface, output: WlOutput) {
        let Some(output) = self.niri.output_from_resource(&output) else {
            warn!("no Output matching WlOutput");
            return;
        };

        configure_lock_surface(&surface, &output);
        self.niri.new_lock_surface(surface, &output);
    }

    fn lock_destroyed(&mut self, _lock: &ExtSessionLockV1) {
        let _span = debug_span!("lock_destroyed").entered();

        // The lock got destroyed before we sent it locked or finished. We need to clear it out,
        // so as not to show the lock surface from this destroyed lock.
        match &self.niri.lock_state {
            LockState::Unlocked => {
                // This cannot happen because it would imply the SessionLocker got dropped, and that
                // stops this method from being reachable.
                error!("unexpected Unlocked state");
            }
            LockState::Locked(_) => {
                // This cannot happen for the same reason as above.
                error!("unexpected Locked state");

                // Just in case.
                for output_state in self.niri.output_state.values_mut() {
                    output_state.lock_surface = None;
                }
                self.niri.queue_redraw_all();
            }
            LockState::WaitingForSurfaces { .. } | LockState::Locking(_) => {
                // We're still waiting for this lock, and there's no other lock (replacing a
                // complete lock goes straight to Locked state). So, we can just cancel.
                self.niri.unlock();
            }
        }
    }
}

pub fn configure_lock_surface(surface: &LockSurface, output: &Output) {
    surface.with_pending_state(|states| {
        let size = output_size(output);
        states.size = Some(size.to_i32_round());
    });
    let scale = output.current_scale();
    let transform = output.current_transform();
    let wl_surface = surface.wl_surface();
    with_states(wl_surface, |data| {
        send_scale_transform(wl_surface, data, scale, transform);
    });
    surface.send_configure();
}

impl SecurityContextHandler for State {
    fn context_created(&mut self, source: SecurityContextListenerSource, context: SecurityContext) {
        self.niri
            .event_loop
            .insert_source(source, move |client, _, state| {
                trace!("inserting a new restricted client, context={context:?}");
                state.niri.insert_client(NewClient {
                    client,
                    restricted: true,
                    credentials_unknown: false,
                });
            })
            .unwrap();
    }
}

impl IdleNotifierHandler for State {
    fn idle_notifier_state(&mut self) -> &mut IdleNotifierState<Self> {
        &mut self.niri.idle_notifier_state
    }
}

impl IdleInhibitHandler for State {
    fn inhibit(&mut self, surface: WlSurface) {
        self.niri.idle_inhibiting_surfaces.insert(surface);
    }

    fn uninhibit(&mut self, surface: WlSurface) {
        self.niri.idle_inhibiting_surfaces.remove(&surface);
    }
}

impl ForeignToplevelHandler for State {
    fn foreign_toplevel_manager_state(&mut self) -> &mut ForeignToplevelManagerState {
        &mut self.niri.foreign_toplevel_state
    }

    fn activate(&mut self, wl_surface: WlSurface) {
        if let Some((mapped, _)) = self.niri.layout.find_window_and_output(&wl_surface) {
            let window = mapped.window.clone();
            self.niri.layout.activate_window(&window);
            self.niri.layer_shell_on_demand_focus = None;
            self.niri.queue_redraw_all();
        }
    }

    fn close(&mut self, wl_surface: WlSurface) {
        if let Some((mapped, _)) = self.niri.layout.find_window_and_output(&wl_surface) {
            mapped.toplevel().send_close();
        }
    }

    fn set_fullscreen(&mut self, wl_surface: WlSurface, wl_output: Option<WlOutput>) {
        if let Some((mapped, current_output)) = self.niri.layout.find_window_and_output(&wl_surface)
        {
            let window = mapped.window.clone();

            if let Some(requested_output) =
                wl_output.and_then(|o| self.niri.output_from_resource(&o))
            {
                if Some(&requested_output) != current_output {
                    self.niri.layout.move_to_output(
                        Some(&window),
                        &requested_output,
                        None,
                        ActivateWindow::Smart,
                    );
                }
            }

            self.niri.layout.set_fullscreen(&window, true);
        }
    }

    fn unset_fullscreen(&mut self, wl_surface: WlSurface) {
        if let Some((mapped, _)) = self.niri.layout.find_window_and_output(&wl_surface) {
            let window = mapped.window.clone();
            self.niri.layout.set_fullscreen(&window, false);
        }
    }

    fn set_maximized(&mut self, wl_surface: WlSurface) {
        if let Some((mapped, _)) = self.niri.layout.find_window_and_output(&wl_surface) {
            let window = mapped.window.clone();
            self.niri.layout.set_maximized(&window, true);
        }
    }

    fn unset_maximized(&mut self, wl_surface: WlSurface) {
        if let Some((mapped, _)) = self.niri.layout.find_window_and_output(&wl_surface) {
            let window = mapped.window.clone();
            self.niri.layout.set_maximized(&window, false);
        }
    }
}

impl ExtWorkspaceHandler for State {
    fn ext_workspace_manager_state(&mut self) -> &mut ExtWorkspaceManagerState {
        &mut self.niri.ext_workspace_state
    }

    fn activate_workspace(&mut self, id: WorkspaceId) {
        let reference = niri_config::WorkspaceReference::Id(id.get());
        if let Some((mut output, index)) = self.niri.find_output_and_workspace_index(reference) {
            if let Some(active) = self.niri.layout.active_output() {
                if output.as_ref() == Some(active) {
                    output = None;
                }
            }

            if let Some(output) = output {
                self.niri.layout.focus_output(&output);
            }
            self.niri.layout.switch_workspace(index, true);
            // No mouse warp: assuming the layer-shell bar workspaces use-case.

            // FIXME: granular
            self.niri.queue_redraw_all();
        }
    }

    fn assign_workspace(&mut self, ws_id: WorkspaceId, output: Output) {
        let reference = niri_config::WorkspaceReference::Id(ws_id.get());
        if let Some((old_output, old_idx)) = self.niri.find_output_and_workspace_index(reference) {
            self.niri
                .layout
                .move_workspace_to_output_by_id(old_idx, old_output, &output);
        }
    }
}

impl ScreencopyHandler for State {
    fn frame(&mut self, manager: &ZwlrScreencopyManagerV1, screencopy: Screencopy) {
        // Rendering into a busy dmabuf would stall our single GPU context, and with it the scanout
        // of every other output, so wait on the event loop until it's idle.
        if let CaptureBuffer::Dma(dmabuf) = screencopy.buffer() {
            if let Ok(source) = DmabufSource::new(dmabuf.clone(), Interest::WRITE) {
                let manager = manager.clone();
                let mut screencopy = Some(screencopy);
                let res = self
                    .niri
                    .event_loop
                    .insert_source(source, move |_, _, state| {
                        if let Some(screencopy) = screencopy.take() {
                            state.handle_screencopy_frame(&manager, screencopy);
                        }
                        Ok(())
                    });
                if let Err(err) = res {
                    warn!("error waiting for the screencopy buffer to be idle: {err:?}");
                }
                return;
            }
        }

        self.handle_screencopy_frame(manager, screencopy);
    }

    fn screencopy_state(&mut self) -> &mut ScreencopyManagerState {
        &mut self.niri.screencopy_state
    }
}

impl State {
    fn handle_screencopy_frame(
        &mut self,
        manager: &ZwlrScreencopyManagerV1,
        screencopy: Screencopy,
    ) {
        // This can happen if the output was removed before this was called.
        if !self.niri.output_exists(screencopy.output()) {
            trace!("screencopy output no longer exists");
            return;
        }

        // If with_damage then push it onto the queue for redraw of the output,
        // otherwise render it immediately.
        if screencopy.with_damage() && self.niri.screencopy_state.has_queue(manager) {
            self.niri.screencopy_state.push(manager, screencopy);
        } else {
            if screencopy.with_damage() {
                let size = screencopy.buffer_size();
                screencopy.damage(iter::once(Rectangle::from_size(Size::from((
                    size.w, size.h,
                )))));
            }

            self.backend.with_primary_renderer(|renderer| {
                if let Err(err) = self
                    .niri
                    .render_for_screencopy_without_damage(renderer, manager, screencopy)
                {
                    warn!("error rendering for screencopy: {err:?}");
                }
            });
        }
    }
}

impl VirtualPointerHandler for State {
    fn process_virtual_pointer_event(&mut self, event: InputEvent<VirtualPointerBackend>) {
        self.process_input_event(event);
    }
}

impl DrmLeaseHandler for State {
    fn drm_lease_state(&mut self, node: DrmNode) -> Option<&mut DrmLeaseState> {
        self.backend
            .tty()
            .get_device_from_node(node)?
            .drm_lease_state
            .as_mut()
    }

    fn lease_request(
        &mut self,
        node: DrmNode,
        request: DrmLeaseRequest,
    ) -> Result<DrmLeaseBuilder, LeaseRejected> {
        debug!(
            "Received lease request for {} connectors",
            request.connectors.len()
        );
        self.backend
            .tty()
            .get_device_from_node(node)
            .unwrap()
            .lease_request(request)
    }

    fn new_active_lease(&mut self, node: DrmNode, lease: DrmLease) {
        debug!("Lease success");
        self.backend
            .tty()
            .get_device_from_node(node)
            .unwrap()
            .new_lease(lease);
    }

    fn lease_destroyed(&mut self, node: DrmNode, lease_id: u32) {
        debug!("Destroyed lease");
        self.backend
            .tty()
            .get_device_from_node(node)
            .unwrap()
            .remove_lease(lease_id);
    }
}

impl GammaControlHandler for State {
    fn gamma_control_manager_state(&mut self) -> &mut GammaControlManagerState {
        &mut self.niri.gamma_control_manager_state
    }

    fn get_gamma_size(&mut self, output: &Output) -> Option<u32> {
        match self.backend.tty().get_gamma_size(output) {
            Ok(0) => None, // Setting gamma is not supported.
            Ok(size) => Some(size),
            Err(err) => {
                warn!(
                    "error getting gamma size for output {}: {err:?}",
                    output.name()
                );
                None
            }
        }
    }

    fn set_gamma(&mut self, output: &Output, ramp: Option<Vec<u16>>) -> Option<()> {
        match self.backend.tty().set_gamma(output, ramp) {
            Ok(()) => Some(()),
            Err(err) => {
                warn!("error setting gamma for output {}: {err:?}", output.name());
                None
            }
        }
    }
}

struct UrgentOnlyMarker;

impl XdgActivationHandler for State {
    fn activation_state(&mut self) -> &mut XdgActivationState {
        &mut self.niri.activation_state
    }

    fn token_created(&mut self, _token: XdgActivationToken, data: XdgActivationTokenData) -> bool {
        // Tokens without a serial are urgency-only. This is not specified, but it seems to be the
        // common client behavior.
        //
        // See also: https://gitlab.freedesktop.org/wayland/wayland-protocols/-/issues/150
        let Some((serial, seat)) = data.serial else {
            data.user_data.insert_if_missing(|| UrgentOnlyMarker);
            return true;
        };
        let Some(seat) = Seat::<State>::from_resource(&seat) else {
            return false;
        };

        // Widely-used clients such as Discord and Telegram make new tokens (with invalid serials)
        // upon clicking on their tray icon or on their notification. This debug flag makes that
        // work.
        //
        // Clicking on a notification sends clients a perfectly valid activation token from the
        // notification daemon, but alas they ignore it. Maybe in the future the clients are fixed,
        // and we can remove this debug flag.
        let config = self.niri.config.borrow();
        if config.debug.honor_xdg_activation_with_invalid_serial {
            return true;
        }

        // Check the serial against both a keyboard and a pointer, since layer-shell surfaces
        // with no keyboard interactivity won't have any keyboard focus.
        let kb_last_enter = seat.get_keyboard().unwrap().last_enter();
        if kb_last_enter.is_some_and(|last_enter| serial.is_no_older_than(&last_enter)) {
            return true;
        }

        let pointer_last_enter = seat.get_pointer().unwrap().last_enter();
        if pointer_last_enter.is_some_and(|last_enter| serial.is_no_older_than(&last_enter)) {
            return true;
        }

        // Touch has no enter event, so check against the last touch down instead.
        let touch_last_down = seat.get_touch().and_then(|touch| touch.last_down());
        if touch_last_down.is_some_and(|last_down| serial.is_no_older_than(&last_down)) {
            return true;
        }

        // Check xx-hotkey serials that don't require an enter.
        let Some(client_id) = data.client_id else {
            return false;
        };
        let dh = &self.niri.display_handle;
        let Ok(data) = dh.backend_handle().get_client_data(client_id) else {
            return false;
        };
        let data = data.downcast_ref::<ClientState>().unwrap();

        if data.can_create_xx_hotkey_activation_token(serial) {
            return true;
        }

        false
    }

    fn request_activation(
        &mut self,
        token: XdgActivationToken,
        token_data: XdgActivationTokenData,
        surface: WlSurface,
    ) {
        if token_data.timestamp.elapsed() < XDG_ACTIVATION_TOKEN_TIMEOUT {
            if let Some((mapped, _)) = self.niri.layout.find_window_and_output_mut(&surface) {
                let window = mapped.window.clone();
                match mapped.rules().on_xdg_activate {
                    Some(niri_config::OnXdgActivate::Ignore) => {}
                    Some(niri_config::OnXdgActivate::SetUrgent) => {
                        mapped.set_urgent(true);
                        self.niri.queue_redraw_all();
                    }
                    Some(niri_config::OnXdgActivate::Focus) => {
                        self.niri.layout.activate_window(&window);
                        self.niri.layer_shell_on_demand_focus = None;
                        self.niri.queue_redraw_all();
                    }
                    None => {
                        if token_data.user_data.get::<UrgentOnlyMarker>().is_some() {
                            mapped.set_urgent(true);
                            self.niri.queue_redraw_all();
                        } else {
                            self.niri.layout.activate_window(&window);
                            self.niri.layer_shell_on_demand_focus = None;
                            self.niri.queue_redraw_all();
                        }
                    }
                }
            } else if let Some(unmapped) = self.niri.unmapped_windows.get_mut(&surface) {
                unmapped.activation_token_data = Some(token_data);
            }
        }

        self.niri.activation_state.remove_token(&token);
    }
}

impl FractionalScaleHandler for State {}

impl OutputManagementHandler for State {
    fn output_management_state(&mut self) -> &mut OutputManagementManagerState {
        &mut self.niri.output_management_state
    }

    fn apply_output_config(&mut self, config: niri_config::Outputs) {
        self.niri.config.borrow_mut().outputs = config;
        self.reload_output_config();
    }
}

impl MutterX11InteropHandler for State {}

impl XxHotkeyHandler for State {
    fn xx_hotkey_manager_state(&mut self) -> &mut XxHotkeyManagerState {
        &mut self.niri.xx_hotkey_state
    }

    fn is_bound_by_compositor(&self, key: niri_config::Key) -> bool {
        let config = self.niri.config.borrow();
        #[cfg(feature = "dbus")]
        let global_shortcuts = &self.niri.global_shortcuts_portal_binds;
        let mod_key = self.backend.mod_key(&config);
        has_bind_shadowing_xx_hotkey(
            &config,
            #[cfg(feature = "dbus")]
            global_shortcuts,
            mod_key,
            key,
        )
    }
}
