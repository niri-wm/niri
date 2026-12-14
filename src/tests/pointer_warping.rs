use niri_config::input::{WarpMouseToFocus, WarpMouseToFocusMode};
use niri_config::{Action, Config, WorkspaceReference};
use smithay::backend::input::InputTime;
use smithay::input::dnd::GrabType;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface as ServerSurface;
use smithay::utils::Point;
use smithay::wayland::selection::data_device::WaylandDndGrabHandler;
use wayland_client::protocol::wl_surface::WlSurface as ClientSurface;

use super::binds::run_f as send_input;
use super::client::ClientId;
use super::transactions::create_window;
use super::*;
use crate::input::spatial_movement_grab::SpatialMovementGrab;
use crate::niri::State;
use crate::protocols::foreign_toplevel::ForeignToplevelHandler;

fn set_up() -> Fixture {
    let config = r##"
output "headless-1" {
    position x=0 y=0
}
output "headless-2" {
    position x=1920 y=0
}
workspace "two" {
    open-on-output "headless-2"
}
"##;
    let config = Config::parse_mem(config).unwrap();

    let mut f = Fixture::with_config(config);
    f.add_output(1, (1920, 1080));
    f.add_output(2, (1920, 1080));
    f.niri_focus_output(1);
    f
}

fn pointer_location(f: &mut Fixture) -> Point<f64, smithay::utils::Logical> {
    f.niri().seat.get_pointer().unwrap().current_location()
}

#[test]
fn focus_workspace_on_other_output_keeps_pointer_already_there() {
    let mut f = set_up();

    // The pointer moved onto output 2 without focusing it.
    f.niri_state().move_cursor(Point::from((2000., 10.)));

    let out = f.niri_output(1);
    assert_eq!(f.niri_state().niri.layout.active_output(), Some(&out));

    f.niri_state().do_action(
        Action::FocusWorkspace(WorkspaceReference::Name("two".into()), false),
        false,
        InputTime::now(),
    );

    assert_eq!(pointer_location(&mut f), Point::from((2000., 10.)));

    let out = f.niri_output(2);
    assert_eq!(f.niri_state().niri.layout.active_output(), Some(&out));
}

#[test]
fn focus_monitor_moves_pointer_to_other_output() {
    let mut f = set_up();
    f.niri_state().move_cursor(Point::from((100., 10.)));

    f.niri_state()
        .do_action(Action::FocusMonitorRight, false, InputTime::now());

    assert_eq!(pointer_location(&mut f), Point::from((2880., 540.)));
}

fn set_up_activation() -> (Fixture, ClientId, ServerSurface, ClientSurface) {
    let mut f = set_up();
    let id = f.add_client();
    let keyboard = f.niri().seat.get_keyboard().unwrap();

    create_window(&mut f, id, 936, 1048);
    let target = keyboard.current_focus().unwrap();
    f.niri_focus_output(2);
    let surface = create_window(&mut f, id, 936, 1048);
    f.double_roundtrip(id);
    f.niri_state().move_cursor(Point::from((2020., 100.)));
    assert_ne!(keyboard.current_focus().unwrap(), target);

    f.niri().config.borrow_mut().input.warp_mouse_to_focus = Some(WarpMouseToFocus {
        mode: Some(WarpMouseToFocusMode::CenterXyAlways),
    });
    (f, id, target, surface)
}

fn activate(f: &mut Fixture, target: ServerSurface) {
    ForeignToplevelHandler::activate(f.niri_state(), target.clone());

    // Check focus before a roundtrip, which could hide the delayed update.
    let keyboard = f.niri().seat.get_keyboard().unwrap();
    assert_eq!(keyboard.current_focus(), Some(target));
}

fn activate_without_warp(f: &mut Fixture, target: ServerSurface) {
    let before = pointer_location(f);
    activate(f, target);
    assert_eq!(pointer_location(f), before);
}

#[test]
fn activation_keeps_pointer_when_warp_is_disabled() {
    let (mut f, _, target, _) = set_up_activation();
    f.niri().config.borrow_mut().input.warp_mouse_to_focus = None;
    activate_without_warp(&mut f, target);
}

#[test]
fn activation_warps_even_during_a_click() {
    for input in ["", "+MouseLeft"] {
        let (mut f, id, target, surface) = set_up_activation();
        send_input(&mut f, id, &surface, input);
        activate(&mut f, target);
        assert_eq!(f.niri().output_under_cursor(), Some(f.niri_output(1)));
    }
}

#[test]
fn activation_preserves_drag_and_drop() {
    let (mut f, id, target, surface) = set_up_activation();
    send_input(&mut f, id, &surface, "+MouseLeft");
    let seat = f.niri().seat.clone();
    let pointer = seat.get_pointer().unwrap();
    let origin = pointer.current_focus().unwrap();
    let serial = pointer.with_grab(|serial, _| serial).unwrap();
    f.niri_state()
        .dnd_requested(origin, None, seat, serial, GrabType::Pointer);

    activate_without_warp(&mut f, target);
    assert_eq!(
        pointer.with_grab(|_, grab| State::is_dnd_grab(grab.as_any())),
        Some(true)
    );
}

#[test]
fn activation_does_not_start_a_move() {
    let (mut f, id, target, surface) = set_up_activation();
    send_input(&mut f, id, &surface, "+LWIN +MouseLeft");
    activate_without_warp(&mut f, target);
    assert!(!f.niri().layout.interactive_move_is_active());
}

#[test]
fn activation_does_not_start_a_spatial_gesture() {
    let (mut f, id, target, surface) = set_up_activation();
    send_input(&mut f, id, &surface, "+LWIN +MouseMiddle");
    let pointer = f.niri().seat.get_pointer().unwrap();
    let gesture = || {
        pointer.with_grab(|_, grab| {
            let grab = grab.downcast_ref::<SpatialMovementGrab>().unwrap();
            (
                grab.view_offset_output().is_some(),
                grab.workspace_switch_output().is_some(),
            )
        })
    };

    activate_without_warp(&mut f, target);
    assert_eq!(gesture(), Some((false, false)));

    let mouse = f.client(id).state.virtual_pointer();
    mouse.motion(0, 32., 0.);
    mouse.frame();
    f.roundtrip(id);
    assert_eq!(gesture(), Some((true, false)));
}

#[test]
fn activation_does_not_warp_during_a_move_without_a_pointer_grab() {
    for (dx, moving) in [(16., false), (1000., true)] {
        let (mut f, _, target, _) = set_up_activation();
        let output = f.niri_output(1);
        let layout = &mut f.niri().layout;
        let (mapped, _) = layout.find_window_and_output(&target).unwrap();
        let window = mapped.window.clone();
        let start = Point::from((100., 100.));
        let delta = Point::from((dx, 0.));
        assert!(layout.interactive_move_begin(window.clone(), &output, start));
        assert!(layout.interactive_move_update(&window, delta, output, start + delta));
        assert_eq!(layout.interactive_move_is_moving(), moving);

        activate_without_warp(&mut f, target);
    }
}

#[test]
fn activation_does_not_resize_the_window_under_the_pointer() {
    let (mut f, id, _, surface) = set_up_activation();
    let target = f
        .niri()
        .seat
        .get_keyboard()
        .unwrap()
        .current_focus()
        .unwrap();
    let _ = f.client(id).window(&surface).recent_configures();
    send_input(&mut f, id, &surface, "+LWIN +MouseRight");
    f.double_roundtrip(id);

    let window = f.client(id).window(&surface);
    insta::assert_snapshot!(window.format_recent_configures(),
        @"size: 936 × 1048, bounds: 1888 × 1048, states: [Activated, Resizing]");
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    activate_without_warp(&mut f, target);
    f.double_roundtrip(id);
    assert_eq!(f.client(id).window(&surface).format_recent_configures(), "");
}
