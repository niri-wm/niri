use client::ClientId;
use insta::assert_snapshot;
use niri_config::Config;
use niri_ipc::SizeChange;
use smithay::output::Output;
use smithay::utils::{Logical, Point};
use wayland_client::protocol::wl_surface::WlSurface;

use super::*;

// Sets up a fixture with two outputs and 100×100 window.
fn set_up() -> (Fixture, ClientId, WlSurface) {
    set_up_with_config(Config::default())
}

fn set_up_with_config(config: Config) -> (Fixture, ClientId, WlSurface) {
    let mut f = Fixture::with_config(config);
    f.add_output(1, (1920, 1080));
    f.add_output(2, (1280, 720));

    let id = f.add_client();
    let window = f.client(id).create_window();
    let surface = window.surface.clone();
    window.commit();
    f.roundtrip(id);

    let window = f.client(id).window(&surface);
    window.attach_new_buffer();
    window.set_size(100, 100);
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    (f, id, surface)
}

#[test]
fn unfocus_preserves_current_size() {
    let (mut f, id, surface) = set_up();

    f.niri().layout.toggle_window_floating(None);
    f.roundtrip(id);

    // Change window size while it's floating.
    let window = f.client(id).window(&surface);
    window.set_size(200, 200);
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    let _ = f.client(id).window(&surface).recent_configures();

    // Focus a different output which should drop the Activated state.
    f.niri_focus_output(2);

    f.double_roundtrip(id);

    // This should request 200 × 200 because that's the current window size.
    let window = f.client(id).window(&surface);
    assert_snapshot!(
        window.format_recent_configures(),
        @"size: 200 × 200, bounds: 1920 × 1080, states: []"
    );

    // Change window size again.
    let window = f.client(id).window(&surface);
    window.set_size(300, 300);
    window.ack_last_and_commit();
    f.roundtrip(id);

    // Focus the first output which should add back the Activated state.
    f.niri_focus_output(1);

    f.double_roundtrip(id);

    // This should request 300 × 300 because that's the current window size.
    let window = f.client(id).window(&surface);
    assert_snapshot!(
        window.format_recent_configures(),
        @"size: 300 × 300, bounds: 1920 × 1080, states: [Activated]"
    );
}

#[test]
fn resize_to_different_size() {
    let (mut f, id, surface) = set_up();
    let _ = f.client(id).window(&surface).recent_configures();

    // Commit in response to the Activated state change configure.
    f.client(id).window(&surface).ack_last_and_commit();
    f.double_roundtrip(id);

    f.niri().layout.toggle_window_floating(None);
    f.niri().layout.set_column_width(SizeChange::SetFixed(500));
    f.double_roundtrip(id);

    // This should request the new size, 500 × 100.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 500 × 100, bounds: 1920 × 1080, states: [Activated]"
    );

    // Focus a different output which should drop the Activated state.
    f.niri_focus_output(2);
    f.double_roundtrip(id);
    // This should request the new size since the window hasn't committed yet.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 500 × 100, bounds: 1920 × 1080, states: []"
    );

    // Ack but don't commit yet.
    let window = f.client(id).window(&surface);
    window.ack_last();
    f.roundtrip(id);
    // Add the activated state.
    f.niri_focus_output(1);
    f.double_roundtrip(id);
    // This should request the new size since the window hasn't committed yet.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 500 × 100, bounds: 1920 × 1080, states: [Activated]"
    );

    // Commit but with some different size.
    let window = f.client(id).window(&surface);
    window.set_size(200, 200);
    window.commit();
    f.double_roundtrip(id);
    // This shouldn't request anything.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @""
    );

    // Drop the Activated state.
    f.niri_focus_output(2);
    f.double_roundtrip(id);
    // This should request the current window size rather than keep requesting 500 × 100.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 200 × 200, bounds: 1920 × 1080, states: []"
    );
}

#[test]
fn set_window_width_uses_current_height() {
    let (mut f, id, surface) = set_up();

    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);
    let _ = f.client(id).window(&surface).recent_configures();

    // Resize to something different on both axes.
    let window = f.client(id).window(&surface);
    window.set_size(200, 200);
    window.ack_last_and_commit();
    f.roundtrip(id);

    // Request a width change.
    f.niri().layout.set_column_width(SizeChange::SetFixed(500));

    f.double_roundtrip(id);

    // This should use the current window height (200), rather than the initial window height (100).
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 500 × 200, bounds: 1920 × 1080, states: [Activated]"
    );
}

#[test]
fn set_window_height_uses_current_width() {
    let (mut f, id, surface) = set_up();

    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);
    let _ = f.client(id).window(&surface).recent_configures();

    // Resize to something different on both axes.
    let window = f.client(id).window(&surface);
    window.set_size(200, 200);
    window.ack_last_and_commit();
    f.roundtrip(id);

    // Request a width change.
    f.niri()
        .layout
        .set_window_height(None, SizeChange::SetFixed(500));

    f.double_roundtrip(id);

    // This should use the current window width (200), rather than the initial window width (100).
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 200 × 500, bounds: 1920 × 1080, states: [Activated]"
    );
}

#[test]
fn resize_to_same_size() {
    let (mut f, id, surface) = set_up();

    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);
    let _ = f.client(id).window(&surface).recent_configures();

    // Resize to something different.
    let window = f.client(id).window(&surface);
    window.set_size(200, 200);
    window.ack_last_and_commit();
    f.roundtrip(id);

    // Request a size change to the same size.
    f.niri().layout.set_column_width(SizeChange::SetFixed(200));

    f.double_roundtrip(id);

    // This needn't request anything because we're already that size; the size in the current
    // server state matches the requested size.
    //
    // FIXME: However, currently it will request the size anyway because the code checks the
    // current server state, and the last size niri requested of the window was 100×100 (even if
    // the window already acked and committed in response).
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 200 × 200, bounds: 1920 × 1080, states: [Activated]"
    );
}

#[test]
fn resize_to_different_then_same() {
    let (mut f, id, surface) = set_up();

    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);
    let _ = f.client(id).window(&surface).recent_configures();

    // Commit in response to any configure from the floating change.
    let window = f.client(id).window(&surface);
    window.ack_last_and_commit();
    f.roundtrip(id);

    // Request a size change to a different size.
    f.niri().layout.set_column_width(SizeChange::SetFixed(500));

    f.double_roundtrip(id);

    // This should request the new size.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 500 × 100, bounds: 1920 × 1080, states: [Activated]"
    );

    // Before the window has a chance to respond, request a size change to the same, new size.
    f.niri().layout.set_column_width(SizeChange::SetFixed(500));

    // And also drop the Activated state to have some pending change.
    f.niri_focus_output(2);

    f.double_roundtrip(id);

    // This should keep requesting the new size (500 × 100) since the window has not responded to
    // it yet.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 500 × 100, bounds: 1920 × 1080, states: []"
    );

    // Commit in response to the size change request.
    let window = f.client(id).window(&surface);
    window.set_size(300, 300);
    window.ack_last_and_commit();
    f.roundtrip(id);

    // And also add the Activated state to have some pending change.
    f.niri_focus_output(1);

    f.double_roundtrip(id);

    // This should request the current window size (300 × 300) since the window has committed in
    // response to the size change.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 300 × 300, bounds: 1920 × 1080, states: [Activated]"
    );
}

#[test]
fn restore_floating_size() {
    let (mut f, id, surface) = set_up();

    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // Change size while we're floating and commit in response to the floating configure.
    let window = f.client(id).window(&surface);
    window.set_size(200, 200);
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    let _ = f.client(id).window(&surface).recent_configures();

    // Change back to tiling.
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // We should get a tiling size configure.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 200 × 1048, bounds: 1888 × 1048, states: [Activated]"
    );

    // Resize as requested.
    let window = f.client(id).window(&surface);
    let (_, configure) = window.configures_received.last().unwrap();
    window.set_size(configure.size.0 as u16, configure.size.1 as u16);
    window.ack_last_and_commit();
    f.roundtrip(id);

    // Change back to floating.
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // We should get a configure restoring out previous 200 × 200 size.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 200 × 200, bounds: 1920 × 1080, states: [Activated]"
    );
}

#[test]
fn moving_across_workspaces_doesnt_cancel_resize() {
    let (mut f, id, surface) = set_up();

    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // Change size while we're floating and commit in response to the floating configure.
    let window = f.client(id).window(&surface);
    window.set_size(200, 200);
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    let _ = f.client(id).window(&surface).recent_configures();

    // Request a size change to a different size.
    f.niri().layout.set_column_width(SizeChange::SetFixed(500));
    f.double_roundtrip(id);

    // This should request the new size.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 500 × 200, bounds: 1920 × 1080, states: [Activated]"
    );

    // Move to a different workspace before the window has a chance to respond. This will remove it
    // from one floating layout and add into a different one, potentially causing a size request.
    f.niri().layout.move_to_workspace_down(true);
    // Drop the Activated state to force a configure.
    f.niri_focus_output(2);
    f.double_roundtrip(id);

    // This should request the new size again (500 × 200) since the window hasn't responded to it.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 500 × 200, bounds: 1920 × 1080, states: []"
    );

    // Respond to the resize with a different size.
    let window = f.client(id).window(&surface);
    window.set_size(300, 300);
    window.ack_last_and_commit();
    f.roundtrip(id);

    // Focus, adding Activated, and move to workspace down, causing removing and adding to a
    // floating layout.
    f.niri_focus_output(1);
    f.niri().layout.move_to_workspace_down(true);
    f.double_roundtrip(id);

    // This should request the current size (300 × 300) since the window responded to the change.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 300 × 300, bounds: 1920 × 1080, states: [Activated]"
    );
}

#[test]
fn moving_to_floating_doesnt_cancel_resize() {
    let (mut f, id, surface) = set_up();
    let _ = f.client(id).window(&surface).recent_configures();

    // Request a size change to a different size.
    f.niri().layout.set_column_width(SizeChange::SetFixed(500));
    f.double_roundtrip(id);

    // This should request the new size (500 ×).
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 500 × 1048, bounds: 1888 × 1048, states: [Activated]"
    );

    // Before the window has a chance to respond, make it floating.
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // This should keep requesting the new size (500 ×).
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 500 × 1048, bounds: 1920 × 1080, states: [Activated]"
    );
}

#[test]
fn interactive_move_unfullscreen_to_floating_restores_size() {
    let (mut f, id, surface) = set_up();

    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // Change size while we're floating and commit.
    let window = f.client(id).window(&surface);
    window.set_size(200, 200);
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    let _ = f.client(id).window(&surface).recent_configures();

    let niri = f.niri();
    let mapped = niri.layout.windows().next().unwrap().1;
    let window = mapped.window.clone();
    niri.layout.set_fullscreen(&window, true);
    f.double_roundtrip(id);

    // This should request a fullscreen size.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 1920 × 1080, bounds: 1888 × 1048, states: [Activated, Fullscreen]"
    );

    // Start an interactive move which causes an unfullscreen into floating.
    let output = f.niri_output(1);
    let niri = f.niri();
    let mapped = niri.layout.windows().next().unwrap().1;
    let window = mapped.window.clone();
    niri.layout
        .interactive_move_begin(window.clone(), &output, Point::default());
    niri.layout.interactive_move_update(
        &window,
        Point::from((1000., 0.)),
        output,
        Point::default(),
    );
    f.double_roundtrip(id);

    // This should request the stored floating size (200 × 200).
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 200 × 200, bounds: 1920 × 1080, states: [Activated]"
    );
}

#[test]
fn interactive_move_unmaximize_to_floating_restores_size() {
    let (mut f, id, surface) = set_up();

    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // Change size while we're floating and commit.
    let window = f.client(id).window(&surface);
    window.set_size(200, 200);
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    let _ = f.client(id).window(&surface).recent_configures();

    let niri = f.niri();
    let mapped = niri.layout.windows().next().unwrap().1;
    let window = mapped.window.clone();
    niri.layout.set_maximized(&window, true);
    f.double_roundtrip(id);

    // This should request a maximized size.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 1920 × 1080, bounds: 1888 × 1048, states: [Activated, Maximized]"
    );

    // Start an interactive move which causes an unmaximize into floating.
    let output = f.niri_output(1);
    let niri = f.niri();
    let mapped = niri.layout.windows().next().unwrap().1;
    let window = mapped.window.clone();
    niri.layout
        .interactive_move_begin(window.clone(), &output, Point::default());
    niri.layout.interactive_move_update(
        &window,
        Point::from((1000., 0.)),
        output,
        Point::default(),
    );
    f.double_roundtrip(id);

    // This should request the stored floating size (200 × 200).
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 200 × 200, bounds: 1920 × 1080, states: [Activated]"
    );
}

#[test]
fn resize_during_interactive_move_propagates_to_floating() {
    let (mut f, id, surface) = set_up();

    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // Change size while we're floating and commit.
    let window = f.client(id).window(&surface);
    window.set_size(200, 200);
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    let _ = f.client(id).window(&surface).recent_configures();

    // Start an interactive move.
    let output = f.niri_output(1);
    let niri = f.niri();
    let mapped = niri.layout.windows().next().unwrap().1;
    let window_id = mapped.window.clone();
    niri.layout
        .interactive_move_begin(window_id.clone(), &output, Point::default());
    niri.layout.interactive_move_update(
        &window_id,
        Point::from((1000., 0.)),
        output,
        Point::default(),
    );
    f.double_roundtrip(id);

    // This shouldn't request any new size.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @""
    );

    // Change size while we're being interactively moved.
    let window = f.client(id).window(&surface);
    window.set_size(300, 300);
    window.commit();
    f.double_roundtrip(id);

    // This shouldn't request any new size.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @""
    );

    // End the interactive move, placing the window into floating.
    f.niri().layout.interactive_move_end(&window_id);
    f.double_roundtrip(id);

    // This should keep the new 300 × 300 size.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 300 × 300, bounds: 1920 × 1080, states: [Activated]"
    );
}

#[test]
fn resize_in_steps() {
    let (mut f, id, surface) = set_up();

    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);
    let _ = f.client(id).window(&surface).recent_configures();

    // Commit in response to the floating bounds state change configure.
    f.client(id).window(&surface).ack_last_and_commit();
    f.double_roundtrip(id);

    // Request a size change to a different size in two steps.
    f.niri().layout.set_column_width(SizeChange::SetFixed(500));
    f.niri()
        .layout
        .set_window_height(None, SizeChange::SetFixed(500));
    f.double_roundtrip(id);

    // This should request the full new size (500 × 500) once.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 500 × 500, bounds: 1920 × 1080, states: [Activated]"
    );

    let window = f.client(id).window(&surface);
    let serial = window.configures_received.last().unwrap().0;

    // Request a size change now that the previous one is pending-but-not-acked.
    f.niri().layout.set_column_width(SizeChange::SetFixed(600));
    // Drop Activated to work around resize throttling.
    f.niri_focus_output(2);
    f.double_roundtrip(id);

    // This should request the new size (600 × 500) once.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 600 × 500, bounds: 1920 × 1080, states: []"
    );

    // Commit in response to the previous configure.
    let window = f.client(id).window(&surface);
    window.xdg_surface.ack_configure(serial);
    window.set_size(500, 500);
    window.commit();

    f.double_roundtrip(id);

    // This shouldn't request anything.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @""
    );

    // Request a height change now that the first one is committed-to, but the second isn't.
    let niri = f.niri();
    let mapped = niri.layout.windows().next().unwrap().1;
    let window = mapped.window.clone();
    f.niri()
        .layout
        .set_window_height(Some(&window), SizeChange::SetFixed(600));
    // Add Activated to work around resize throttling.
    f.niri_focus_output(1);
    f.double_roundtrip(id);

    // This should request the latest sizes (600 × 600).
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 600 × 600, bounds: 1920 × 1080, states: [Activated]"
    );
}

#[test]
fn state_change_doesnt_break_use_window_size() {
    let (mut f, id, surface) = set_up();

    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);
    let _ = f.client(id).window(&surface).recent_configures();

    // Commit in response to the bounds change that comes with toggling floating.
    f.client(id).window(&surface).ack_last_and_commit();
    f.roundtrip(id);

    // Request a size change to a different size.
    f.niri().layout.set_column_width(SizeChange::SetFixed(500));
    f.double_roundtrip(id);

    // This should request the new size (500 × 100).
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 500 × 100, bounds: 1920 × 1080, states: [Activated]"
    );

    let window = f.client(id).window(&surface);
    let serial = window.configures_received.last().unwrap().0;

    // Request a state change by dropping Activated.
    f.niri_focus_output(2);
    f.double_roundtrip(id);

    // This should request the new size (500 × 100).
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 500 × 100, bounds: 1920 × 1080, states: []"
    );

    // Commit in response to the previous configure with a different size.
    let window = f.client(id).window(&surface);
    window.xdg_surface.ack_configure(serial);
    window.set_size(300, 300);
    window.commit();

    f.double_roundtrip(id);

    // This shouldn't request anything.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @""
    );

    // Request a height change now that the first one is committed-to, but the second isn't.
    let niri = f.niri();
    let mapped = niri.layout.windows().next().unwrap().1;
    let window = mapped.window.clone();
    f.niri()
        .layout
        .set_window_height(Some(&window), SizeChange::SetFixed(600));
    // Add Activated state to force a configure.
    f.niri_focus_output(1);
    f.double_roundtrip(id);

    // This should already request the current width (300 × 600) rather than the pending previous
    // width (500 × 600) from the state change configure.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 300 × 600, bounds: 1920 × 1080, states: [Activated]"
    );
}

#[test]
fn interactive_move_restores_floating_size_when_set_to_floating() {
    let (mut f, id, surface) = set_up();

    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // Change size while we're floating and commit to make niri remember it.
    let window = f.client(id).window(&surface);
    window.set_size(200, 200);
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    let _ = f.client(id).window(&surface).recent_configures();

    // Change back to tiling.
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // We should get a tiled size configure.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 200 × 1048, bounds: 1888 × 1048, states: [Activated]"
    );

    // Resize as requested.
    let window = f.client(id).window(&surface);
    let (_, configure) = window.configures_received.last().unwrap();
    window.set_size(configure.size.0 as u16, configure.size.1 as u16);
    window.ack_last_and_commit();
    f.roundtrip(id);

    // Start an interactive move.
    let output = f.niri_output(1);
    let niri = f.niri();
    let mapped = niri.layout.windows().next().unwrap().1;
    let window_id = mapped.window.clone();
    niri.layout
        .interactive_move_begin(window_id.clone(), &output, Point::default());
    niri.layout.interactive_move_update(
        &window_id,
        Point::from((1000., 0.)),
        output,
        Point::default(),
    );
    f.double_roundtrip(id);

    // This shouldn't request any new size because interactive move targets tiling.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 200 × 1048, bounds: 1920 × 1080, states: [Activated]"
    );

    // Change interactive move to target floating.
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // This should restore the floating window size (200 × 200).
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 200 × 200, bounds: 1920 × 1080, states: [Activated]"
    );

    // End the interactive move, placing the window into floating.
    f.niri().layout.interactive_move_end(&window_id);
    f.double_roundtrip(id);

    // This should keep the floating window size (200 × 200).
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @""
    );
}

#[test]
fn floating_doesnt_store_fullscreen_size() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    f.add_output(2, (1280, 720));

    // Open a window fullscreen.
    let id = f.add_client();
    let window = f.client(id).create_window();
    let surface = window.surface.clone();
    window.set_fullscreen(None);
    window.commit();
    f.roundtrip(id);

    let window = f.client(id).window(&surface);
    window.attach_new_buffer();
    window.set_size(1920, 1080);
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    let _ = f.client(id).window(&surface).recent_configures();

    // Make it floating.
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // This should request 0 × 0 to unfullscreen.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 0 × 0, bounds: 1920 × 1080, states: [Activated]"
    );

    // Without committing, make it tiling again. We never committed while floating, so there's no
    // floating size to remember.
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // This should request the tiled size.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 1920 × 1048, bounds: 1888 × 1048, states: [Activated]"
    );

    // Commit in response.
    let window = f.client(id).window(&surface);
    window.set_size(100, 100);
    window.ack_last_and_commit();
    f.roundtrip(id);

    // Make the window floating again.
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // This shouldn't request any size change, particularly not the fullscreen size.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 100 × 100, bounds: 1920 × 1080, states: [Activated]"
    );
}

#[test]
fn floating_doesnt_store_maximized_size() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    f.add_output(2, (1280, 720));

    // Open a window maximized.
    let id = f.add_client();
    let window = f.client(id).create_window();
    let surface = window.surface.clone();
    window.set_maximized();
    window.commit();
    f.roundtrip(id);

    let window = f.client(id).window(&surface);
    window.attach_new_buffer();
    window.set_size(1920, 1080);
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    let _ = f.client(id).window(&surface).recent_configures();

    // Make it floating.
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // This should request 0 × 0 to unmaximize.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 0 × 0, bounds: 1920 × 1080, states: [Activated]"
    );

    // Without committing, make it tiling again. We never committed while floating, so there's no
    // floating size to remember.
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // This should request the tiled size.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 1920 × 1048, bounds: 1888 × 1048, states: [Activated]"
    );

    // Commit in response.
    let window = f.client(id).window(&surface);
    window.set_size(100, 100);
    window.ack_last_and_commit();
    f.roundtrip(id);

    // Make the window floating again.
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // This shouldn't request any size change, particularly not the maximized size.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 100 × 100, bounds: 1920 × 1080, states: [Activated]"
    );
}

#[test]
fn floating_respects_non_fixed_min_max_rule() {
    let config = r##"
window-rule {
    min-width 200
    max-width 300
}
"##;
    let config = Config::parse_mem(config).unwrap();
    let (mut f, id, surface) = set_up_with_config(config);

    // Commit to the Activated state configure.
    f.client(id).window(&surface).ack_last_and_commit();
    f.double_roundtrip(id);

    let _ = f.client(id).window(&surface).recent_configures();

    // Make it floating.
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // This should clamp to min-width and request 200 × 100.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 200 × 100, bounds: 1920 × 1080, states: [Activated]"
    );

    // Commit with a bigger width than max.
    let window = f.client(id).window(&surface);
    window.set_size(400, 100);
    window.ack_last_and_commit();
    f.roundtrip(id);

    // Make it tiling.
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    let _ = f.client(id).window(&surface).recent_configures();

    f.client(id).window(&surface).ack_last_and_commit();
    f.roundtrip(id);

    // Make it floating.
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // This should clamp to max-width and request 300 × 100.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 300 × 100, bounds: 1920 × 1080, states: [Activated]"
    );
}

#[test]
fn unmap_from_floating() {
    let (mut f, id, surface) = set_up();

    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);
    let _ = f.client(id).window(&surface).recent_configures();

    // Resize to something different on both axes.
    let window = f.client(id).window(&surface);
    window.attach_null();
    window.commit();

    // Shouldn't panic.
    f.double_roundtrip(id);
}

#[test]
fn unfullscreen_to_floating_doesnt_send_extra_configure() {
    let (mut f, id, surface) = set_up();

    // Make it floating.
    f.niri().layout.toggle_window_floating(None);
    f.roundtrip(id);

    // Fullscreen.
    let window = f.client(id).window(&surface);
    window.set_fullscreen(None);
    f.double_roundtrip(id);

    let _ = f.client(id).window(&surface).recent_configures();

    // Unfullscreen via the window request which requires a configure response.
    let window = f.client(id).window(&surface);
    window.unset_fullscreen();
    f.double_roundtrip(id);

    // This should configure only once and not twice.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 936 × 1048, bounds: 1920 × 1080, states: [Activated]"
    );
}

#[test]
fn unmaximize_to_floating_doesnt_send_extra_configure() {
    let (mut f, id, surface) = set_up();

    // Make it floating.
    f.niri().layout.toggle_window_floating(None);
    f.roundtrip(id);

    // Maximize.
    let window = f.client(id).window(&surface);
    window.set_maximized();
    f.double_roundtrip(id);

    let _ = f.client(id).window(&surface).recent_configures();

    // Unmaximzie via the window request which requires a configure response.
    let window = f.client(id).window(&surface);
    window.unset_maximized();
    f.double_roundtrip(id);

    // This should configure only once and not twice.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 936 × 1048, bounds: 1920 × 1080, states: [Activated]"
    );
}

#[test]
fn unfullscreen_to_same_size_floating() {
    let (mut f, id, surface) = set_up();

    // Make it floating.
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // Change size to the same as fullscreen, make niri remember it.
    let window = f.client(id).window(&surface);
    window.set_size(1920, 1080);
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    let _ = f.client(id).window(&surface).recent_configures();

    // Fullscreen.
    let window = f.client(id).window(&surface);
    window.set_fullscreen(None);
    f.double_roundtrip(id);

    // The fullscreen configure.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 1920 × 1080, bounds: 1888 × 1048, states: [Activated, Fullscreen]"
    );

    // Unfullscreen into floating.
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // We should see a configure with the same size and no Fullscreen state.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 1920 × 1080, bounds: 1920 × 1080, states: [Activated]"
    );
}

#[test]
fn unmaximize_to_same_size_floating() {
    let (mut f, id, surface) = set_up();

    // Make it floating.
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // Change size to the same as maximized, make niri remember it.
    let window = f.client(id).window(&surface);
    window.set_size(1920, 1080);
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    let _ = f.client(id).window(&surface).recent_configures();

    // Maximize.
    let window = f.client(id).window(&surface);
    window.set_maximized();
    f.double_roundtrip(id);

    // The maximize configure.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 1920 × 1080, bounds: 1888 × 1048, states: [Activated, Maximized]"
    );

    // Unmaximize into floating.
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // We should see a configure with the same size and no maximized state.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 1920 × 1080, bounds: 1920 × 1080, states: [Activated]"
    );
}

#[test]
fn unfullscreen_to_same_size_windowed_fullscreen_floating() {
    let (mut f, id, surface) = set_up();

    let mapped = f.niri().layout.windows().next().unwrap().1;
    let window_id = mapped.window.clone();

    // Make it floating.
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // Change size to the same as fullscreen, make niri remember it.
    let window = f.client(id).window(&surface);
    window.set_size(1920, 1080);
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    let _ = f.client(id).window(&surface).recent_configures();

    // Fullscreen.
    let window = f.client(id).window(&surface);
    window.set_fullscreen(None);
    f.double_roundtrip(id);

    // The fullscreen configure.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 1920 × 1080, bounds: 1888 × 1048, states: [Activated, Fullscreen]"
    );

    // Unfullscreen into windowed-fullscreen floating.
    f.niri().layout.toggle_windowed_fullscreen(&window_id);
    f.double_roundtrip(id);

    // Should send configure because the bounds have changed.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 1920 × 1080, bounds: 1920 × 1080, states: [Activated, Fullscreen]"
    );
}

#[test]
fn unmaximize_to_same_size_windowed_fullscreen_floating() {
    let (mut f, id, surface) = set_up();

    let mapped = f.niri().layout.windows().next().unwrap().1;
    let window_id = mapped.window.clone();

    // Make it floating.
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // Change size to the same as maximized, make niri remember it.
    let window = f.client(id).window(&surface);
    window.set_size(1920, 1080);
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    let _ = f.client(id).window(&surface).recent_configures();

    // Maximize.
    let window = f.client(id).window(&surface);
    window.set_maximized();
    f.double_roundtrip(id);

    // The maximize configure.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 1920 × 1080, bounds: 1888 × 1048, states: [Activated, Maximized]"
    );

    // Enable windowed-fullscreen.
    f.niri().layout.toggle_windowed_fullscreen(&window_id);
    f.double_roundtrip(id);

    // The windowed-fullscreen configure.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 1920 × 1080, bounds: 1888 × 1048, states: [Activated, Fullscreen]"
    );

    // Go back to windowed-fullscreen floating.
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // Should send configure because the bounds have changed.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 1920 × 1080, bounds: 1920 × 1080, states: [Activated, Fullscreen]"
    );

    // Disable windowed-fullscreen.
    f.niri().layout.toggle_windowed_fullscreen(&window_id);
    f.double_roundtrip(id);

    // Should send configure dropping the Fullscreen state.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 1920 × 1080, bounds: 1920 × 1080, states: [Activated]"
    );
}

#[test]
fn unfullscreen_to_same_size_same_bounds_floating() {
    let config = r##"
layout {
    gaps 0
}
"##;
    let config = Config::parse_mem(config).unwrap();
    let (mut f, id, surface) = set_up_with_config(config);

    // Make it floating.
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // Change size to the same as fullscreen, make niri remember it.
    let window = f.client(id).window(&surface);
    window.set_size(1920, 1080);
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    let _ = f.client(id).window(&surface).recent_configures();

    // Fullscreen.
    let window = f.client(id).window(&surface);
    window.set_fullscreen(None);
    f.double_roundtrip(id);

    // The fullscreen configure.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 1920 × 1080, bounds: 1920 × 1080, states: [Activated, Fullscreen]"
    );

    // Unfullscreen into floating.
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // We should see a configure with the same size and no Fullscreen state.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 1920 × 1080, bounds: 1920 × 1080, states: [Activated]"
    );
}

#[test]
fn unmaximize_to_same_size_same_bounds_floating() {
    let config = r##"
layout {
    gaps 0
}
"##;
    let config = Config::parse_mem(config).unwrap();
    let (mut f, id, surface) = set_up_with_config(config);

    // Make it floating.
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // Change size to the same as fullscreen, make niri remember it.
    let window = f.client(id).window(&surface);
    window.set_size(1920, 1080);
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    let _ = f.client(id).window(&surface).recent_configures();

    // Maximize.
    let window = f.client(id).window(&surface);
    window.set_maximized();
    f.double_roundtrip(id);

    // The maximize configure.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 1920 × 1080, bounds: 1920 × 1080, states: [Activated, Maximized]"
    );

    // Unmaximize into floating.
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // We should see a configure with the same size and no Maximized state.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 1920 × 1080, bounds: 1920 × 1080, states: [Activated]"
    );
}

#[test]
fn repeated_size_request() {
    let (mut f, id, surface) = set_up();
    let _ = f.client(id).window(&surface).recent_configures();

    // Make it floating.
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(id);

    // The floating configure.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 936 × 1048, bounds: 1920 × 1080, states: [Activated]"
    );

    // Request a different width (200x100).
    f.niri()
        .layout
        .set_window_width(None, SizeChange::SetFixed(200));
    f.niri()
        .layout
        .set_window_height(None, SizeChange::SetFixed(100));
    f.double_roundtrip(id);

    // The 200x100 request.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @"size: 200 × 100, bounds: 1920 × 1080, states: [Activated]"
    );

    // Request a size change to the same size as we have just requested.
    f.niri().layout.set_column_width(SizeChange::SetFixed(200));
    f.double_roundtrip(id);

    // Should request nothing as this is a repeated same-size request in floating and the surface
    // hasn't committed to it yet.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @""
    );

    // Ack but don't commit yet.
    let window = f.client(id).window(&surface);
    window.ack_last();
    f.double_roundtrip(id);

    // Request a size change to the same size as we have just requested.
    f.niri().layout.set_column_width(SizeChange::SetFixed(200));
    f.double_roundtrip(id);

    // Should request nothing as this is a repeated same-size request in floating and the surface
    // hasn't committed to it yet.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @""
    );

    // Commit.
    let window = f.client(id).window(&surface);
    window.commit();
    f.double_roundtrip(id);

    // Request the size change again.
    f.niri().layout.set_column_width(SizeChange::SetFixed(200));
    f.double_roundtrip(id);

    // This should send a new configure since the window had committed.
    //
    // FIXME: doesn't request that currently.
    assert_snapshot!(
        f.client(id).window(&surface).format_recent_configures(),
        @""
    );
}

fn drag_floating_window(f: &mut Fixture, output: &Output, pointer: Point<f64, Logical>) {
    f.niri_complete_animations();
    assert_eq!(f.niri().output_under(pointer).unwrap().0, output);
    let layout = &mut f.niri().layout;
    let window = layout.windows().next().unwrap().1.window.clone();
    let start = layout
        .monitor_for_output(output)
        .unwrap()
        .active_window_visual_rectangle()
        .unwrap()
        .loc
        + Point::from((50., 50.));
    assert!(layout.interactive_move_begin(window.clone(), output, start));
    assert!(layout.interactive_move_update(&window, pointer - start, output.clone(), pointer));
    f.niri_complete_animations();
}

#[test]
fn floating_drag_keeps_geometry_on_outputs_with_different_scales() {
    use smithay::backend::renderer::element::{
        Element as _, Id, RenderElementPresentationState, RenderElementState, RenderElementStates,
    };
    use smithay::desktop::utils::surface_primary_scanout_output;
    use smithay::utils::{Rectangle, Scale};
    use smithay::wayland::compositor::with_states;

    use crate::render_helpers::{RenderCtx, RenderTarget};

    let config = Config::parse_mem(
        r#"
        output "headless-1" { position x=0 y=0; }
        output "headless-2" { position x=1920 y=0; scale 1.5; }
        "#,
    )
    .unwrap();
    let (mut f, client, surface) = set_up_with_config(config);
    let left = f.niri_output(1);
    let right = f.niri_output(2);
    f.niri().layout.toggle_window_floating(None);
    let window = f.niri().layout.windows().next().unwrap().1.window.clone();
    let wl_surface = window.toplevel().unwrap().wl_surface().clone();
    let id = Id::from_wayland_resource(&wl_surface);
    drag_floating_window(&mut f, &left, Point::from((1890., 220.)));

    let state = f.niri_state();
    let layout = &mut state.niri.layout;
    let backend = state.backend.headless();
    backend.add_renderer().unwrap();
    backend
        .with_primary_renderer(|renderer| {
            for (output, scale, expected) in [
                (
                    &left,
                    1.0,
                    Rectangle::new((1840, 170).into(), (100, 100).into()),
                ),
                (
                    &right,
                    1.5,
                    Rectangle::new((-120, 255).into(), (150, 150).into()),
                ),
            ] {
                layout.update_render_elements(Some(output));
                let mut rect = None;
                layout.render_interactive_move_for_output(
                    RenderCtx {
                        renderer,
                        target: RenderTarget::Output,
                        xray: None,
                    },
                    output,
                    &mut |elem| {
                        if elem.id() == &id {
                            rect = Some(elem.geometry(Scale::from(scale)));
                        }
                    },
                );
                assert_eq!(rect, Some(expected));
            }
        })
        .unwrap();

    let visible = RenderElementStates {
        states: [(
            id,
            RenderElementState {
                visible_area: 8000,
                presentation_state: RenderElementPresentationState::Rendering { reason: None },
                needs_capture: false,
            },
        )]
        .into(),
    };
    f.niri().update_primary_scanout_output(&left, &visible);
    f.niri()
        .update_primary_scanout_output(&right, &RenderElementStates::default());
    let scanout = with_states(&wl_surface, |states| {
        surface_primary_scanout_output(&wl_surface, states)
    });
    assert_eq!(scanout, Some(left));

    // An ordinary client commit has to redraw the second output without another pointer event.
    f.double_roundtrip(client);
    let before = f.niri().output_state[&right].frame_callback_sequence;
    let window = f.client(client).window(&surface);
    window.attach_new_buffer();
    window.commit();
    f.double_roundtrip(client);
    assert!(f.niri().output_state[&right].frame_callback_sequence > before);
}

#[test]
fn floating_drag_draws_client_margin_across_output_seam() {
    use smithay::backend::renderer::element::{Element as _, Id};
    use smithay::utils::{Rectangle, Scale};

    use crate::render_helpers::{RenderCtx, RenderTarget};

    let config = Config::parse_mem(
        r#"
        output "headless-1" { position x=0 y=0; }
        output "headless-2" { position x=1920 y=0; }
        layout {
            focus-ring { off; }
            border { off; }
            shadow { off; }
        }
        "#,
    )
    .unwrap();
    let (mut f, client, surface) = set_up_with_config(config);
    f.niri().layout.toggle_window_floating(None);
    f.double_roundtrip(client);
    let window = f.client(client).window(&surface);
    let buffer =
        window
            .spbm
            .create_u32_rgba_buffer(u32::MAX / 2, 0, 0, u32::MAX / 2, &window.qh, ());
    window.surface.attach(Some(&buffer), 0, 0);
    window.set_size(130, 120);
    window.xdg_surface.set_window_geometry(10, 10, 100, 100);
    window.ack_last_and_commit();
    f.double_roundtrip(client);
    f.niri_complete_animations();

    let left = f.niri_output(1);
    let right = f.niri_output(2);
    let window = f.niri().layout.windows().next().unwrap().1.window.clone();
    let id = Id::from_wayland_resource(window.toplevel().unwrap().wl_surface());
    drag_floating_window(&mut f, &left, Point::from((1860., 220.)));

    let state = f.niri_state();
    let backend = state.backend.headless();
    let layout = &mut state.niri.layout;
    backend.add_renderer().unwrap();
    backend
        .with_primary_renderer(|renderer| {
            for (output, expected) in [
                (&left, Rectangle::new((1800, 160).into(), (130, 120).into())),
                (
                    &right,
                    Rectangle::new((-120, 160).into(), (130, 120).into()),
                ),
            ] {
                layout.update_render_elements(Some(output));
                let mut actual = None;
                layout.render_interactive_move_for_output(
                    RenderCtx {
                        renderer,
                        target: RenderTarget::Output,
                        xray: None,
                    },
                    output,
                    &mut |elem| {
                        if elem.id() == &id {
                            actual = Some(elem.geometry(Scale::from(1.)));
                        }
                    },
                );
                assert_eq!(actual, Some(expected), "{}", output.name());
            }
        })
        .unwrap();
}

#[test]
fn floating_drag_survives_removal_of_its_output() {
    for remove_last in [false, true] {
        let (mut f, client, surface) = set_up();
        let left = f.niri_output(1);
        let right = f.niri_output(2);
        f.niri().layout.toggle_window_floating(None);
        drag_floating_window(&mut f, &left, (1890., 220.).into());
        if remove_last {
            f.niri().remove_output(&right);
            assert!(f.niri().layout.interactive_move_is_moving());
        }

        f.niri().remove_output(&left);
        let window = f.client(client).window(&surface);
        window.attach_new_buffer();
        window.ack_last_and_commit();
        f.double_roundtrip(client);

        let layout = &f.niri().layout;
        assert!(!layout.interactive_move_is_moving());
        assert_eq!(layout.windows().count(), 1);
        let owner = layout.windows().next().unwrap().0;
        assert_eq!(
            owner.map(|mon| mon.output()),
            (!remove_last).then_some(&right)
        );

        if remove_last {
            f.add_output(3, (1280, 720));
            f.double_roundtrip(client);
            assert_eq!(f.niri().layout.windows().count(), 1);
            assert!(f.niri().layout.windows().next().unwrap().0.is_some());
        }
    }
}

#[test]
fn floating_drag_redraws_rule_changes_without_a_surface_commit() {
    use crate::layout::LayoutElement as _;

    for deferred in [false, true] {
        let config = Config::parse_mem(
            r#"
            window-rule {
                match title="dim"
                match is-focused=false
                opacity 0.5
            }
            "#,
        )
        .unwrap();
        let (mut f, client, surface) = set_up_with_config(config);
        let left = f.niri_output(1);
        let right = f.niri_output(2);
        f.niri().layout.toggle_window_floating(None);
        drag_floating_window(&mut f, &left, (1890., 220.).into());
        f.niri().queue_redraw_all();
        f.double_roundtrip(client);

        let before = f.niri().output_state[&right].frame_callback_sequence;
        assert_eq!(
            f.niri().layout.windows().next().unwrap().1.rules().opacity,
            None
        );
        if deferred {
            f.niri()
                .layout
                .with_windows_mut(|win, _| win.set_is_focused(false));
            f.niri().refresh_window_rules();
        } else {
            f.client(client).window(&surface).set_title("dim");
        }
        f.double_roundtrip(client);
        let mapped = f.niri().layout.windows().next().unwrap().1;
        assert_eq!(mapped.rules().opacity, Some(0.5));
        assert!(
            f.niri().output_state[&right].frame_callback_sequence > before,
            "deferred: {deferred}"
        );
    }
}

#[test]
fn floating_drag_redraws_the_other_output_when_window_shrinks() {
    let (mut f, client, surface) = set_up();
    let left = f.niri_output(1);
    let right = f.niri_output(2);
    f.niri().layout.toggle_window_floating(None);
    drag_floating_window(&mut f, &left, Point::from((1890., 220.)));
    f.niri().queue_redraw_all();
    f.double_roundtrip(client);

    let before = f.niri().output_state[&right].frame_callback_sequence;
    let window = f.client(client).window(&surface);
    window.set_size(40, 100);
    window.xdg_surface.set_window_geometry(0, 0, 40, 100);
    window.attach_new_buffer();
    window.ack_last_and_commit();
    f.double_roundtrip(client);
    assert!(f.niri().output_state[&right].frame_callback_sequence > before);
}

#[test]
fn floating_drag_redraws_an_output_overlapped_only_by_a_popup() {
    use smithay::backend::renderer::element::{Element as _, Id};
    use smithay::desktop::PopupManager;
    use smithay::utils::{Rectangle, Scale};

    use crate::render_helpers::{RenderCtx, RenderTarget};

    let (mut f, client, surface) = set_up();
    let left = f.niri_output(1);
    let right = f.niri_output(2);
    f.niri().layout.toggle_window_floating(None);
    drag_floating_window(&mut f, &left, Point::from((1860., 220.)));
    f.niri().queue_redraw_all();
    f.double_roundtrip(client);

    let window = f.niri().layout.windows().next().unwrap().1.window.clone();
    let root = window.toplevel().unwrap().wl_surface();
    let root_id = Id::from_wayland_resource(root);
    f.niri_state().backend.headless().add_renderer().unwrap();
    let drag_rect = |f: &mut Fixture, output: &Output, id: &Id| {
        let state = f.niri_state();
        let layout = &mut state.niri.layout;
        layout.update_render_elements(Some(output));
        state
            .backend
            .headless()
            .with_primary_renderer(|renderer| {
                let mut rect = None;
                layout.render_interactive_move_for_output(
                    RenderCtx {
                        renderer,
                        target: RenderTarget::Output,
                        xray: None,
                    },
                    output,
                    &mut |elem| {
                        if elem.id() == id {
                            rect = Some(elem.geometry(Scale::from(1.)));
                        }
                    },
                );
                rect
            })
            .unwrap()
    };

    assert_eq!(
        drag_rect(&mut f, &left, &root_id),
        Some(Rectangle::new((1810, 170).into(), (100, 100).into()))
    );
    assert_eq!(drag_rect(&mut f, &right, &root_id), None);

    let (popup, before_map) = map_drag_popup(&mut f, client, &surface, &right, false);
    let (mapped_popup, _) = PopupManager::popups_for_surface(root).next().unwrap();
    let popup_id = Id::from_wayland_resource(mapped_popup.wl_surface());
    assert_eq!(
        drag_rect(&mut f, &right, &popup_id),
        Some(Rectangle::new((-10, 170).into(), (100, 30).into()))
    );
    let after_map = f.niri().output_state[&right].frame_callback_sequence;
    assert!(
        after_map > before_map,
        "popup mapping did not redraw the second output"
    );

    popup.destroy();
    f.double_roundtrip(client);
    assert_eq!(drag_rect(&mut f, &right, &popup_id), None);
    assert!(
        f.niri().output_state[&right].frame_callback_sequence > after_map,
        "popup removal did not redraw the second output"
    );
}

fn map_drag_popup(
    f: &mut Fixture,
    client: ClientId,
    root: &WlSurface,
    output: &Output,
    on_left: bool,
) -> (
    smithay::reexports::wayland_protocols::xdg::shell::client::xdg_popup::XdgPopup,
    u32,
) {
    use smithay::reexports::wayland_protocols::xdg::shell::client::xdg_positioner::{
        Anchor, Gravity,
    };

    let c = f.client(client);
    let parent = c.window(root).xdg_surface.clone();
    let base = c.state.xdg_wm_base.as_ref().unwrap();
    let positioner = base.create_positioner(&c.qh, ());
    positioner.set_size(100, 30);
    positioner.set_anchor_rect(0, 0, 100, 100);
    if on_left {
        positioner.set_anchor(Anchor::TopLeft);
        positioner.set_gravity(Gravity::BottomLeft);
    } else {
        positioner.set_anchor(Anchor::TopRight);
        positioner.set_gravity(Gravity::BottomRight);
    }
    let popup_surface = c
        .state
        .compositor
        .as_ref()
        .unwrap()
        .create_surface(&c.qh, ());
    let popup_xdg = base.get_xdg_surface(&popup_surface, &c.qh, client::Popup);
    let popup = popup_xdg.get_popup(Some(&parent), &positioner, &c.qh, ());
    positioner.destroy();
    let viewport = c
        .state
        .viewporter
        .as_ref()
        .unwrap()
        .get_viewport(&popup_surface, &c.qh, ());
    let buffer =
        c.state
            .spbm
            .as_ref()
            .unwrap()
            .create_u32_rgba_buffer(0, 0, 0, u32::MAX, &c.qh, ());
    popup_surface.commit();
    f.double_roundtrip(client);

    let before_map = f.niri().output_state[output].frame_callback_sequence;
    viewport.set_destination(100, 30);
    popup_surface.attach(Some(&buffer), 0, 0);
    popup_surface.commit();
    f.double_roundtrip(client);
    (popup, before_map)
}

#[test]
fn floating_drag_retries_scanout_handoff_if_the_popup_stays_on_the_old_output() {
    use smithay::backend::renderer::damage::OutputDamageTracker;
    use smithay::backend::renderer::element::Id;
    use smithay::desktop::utils::surface_primary_scanout_output;
    use smithay::desktop::PopupManager;
    use smithay::wayland::compositor::with_states;

    use crate::niri::RedrawState;
    use crate::render_helpers::{RenderCtx, RenderTarget};

    let (mut f, client, surface) = set_up();
    let left = f.niri_output(1);
    let right = f.niri_output(2);
    f.niri().layout.toggle_window_floating(None);
    drag_floating_window(&mut f, &left, (1860., 220.).into());
    let (_popup, _) = map_drag_popup(&mut f, client, &surface, &left, true);
    f.niri_state().backend.headless().add_renderer().unwrap();

    let window = f.niri().layout.windows().next().unwrap().1.window.clone();
    let root = window.toplevel().unwrap().wl_surface();
    let (popup, _) = PopupManager::popups_for_surface(root).next().unwrap();
    let root_id = Id::from_wayland_resource(root);
    let popup_id = Id::from_wayland_resource(popup.wl_surface());
    let scanout = || with_states(root, |states| surface_primary_scanout_output(root, states));
    let draw = |f: &mut Fixture, output: &Output| {
        let state = f.niri_state();
        let niri = &mut state.niri;
        niri.layout.update_render_elements(Some(output));
        let elements = state
            .backend
            .headless()
            .with_primary_renderer(|renderer| {
                niri.render_to_vec(
                    RenderCtx {
                        renderer,
                        target: RenderTarget::Output,
                        xray: None,
                    },
                    output,
                    false,
                )
            })
            .unwrap();
        let (_, states) = OutputDamageTracker::from_output(output)
            .damage_output(0, &elements)
            .unwrap();
        niri.update_primary_scanout_output(output, &states);
        states
    };

    let old = draw(&mut f, &left);
    assert!(old.element_was_presented(root_id.clone()));
    assert_eq!(scanout(), Some(left.clone()));

    assert!(f.niri().layout.interactive_move_update(
        &window,
        (110., 0.).into(),
        right.clone(),
        (50., 220.).into(),
    ));
    f.niri_complete_animations();
    f.double_roundtrip(client);
    assert!(matches!(
        f.niri().output_state[&right].redraw_state,
        RedrawState::Idle
    ));

    let new = draw(&mut f, &right);
    assert!(new.element_was_presented(root_id.clone()));
    assert!(!new.element_was_presented(popup_id.clone()));
    let old = draw(&mut f, &left);
    assert!(!old.element_was_presented(root_id));
    assert!(old.element_was_presented(popup_id));
    assert!(
        matches!(
            f.niri().output_state[&right].redraw_state,
            RedrawState::Queued
        ) || scanout().as_ref() == Some(&right),
        "the root has no primary output and its visible output has no pending redraw"
    );

    f.double_roundtrip(client);
    draw(&mut f, &right);
    assert_eq!(scanout(), Some(right));
    assert!(matches!(
        f.niri().output_state[&left].redraw_state,
        RedrawState::Idle
    ));
}

#[test]
fn casting_a_dragged_window_sends_frames_only_from_its_owner() {
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::time::Duration;

    let (mut f, client, surface) = set_up();
    let left = f.niri_output(1);
    let right = f.niri_output(2);
    f.niri().layout.toggle_window_floating(None);
    drag_floating_window(&mut f, &left, (1890., 220.).into());
    assert!(f.niri().layout.interactive_move_visible_on_output(&right));
    f.double_roundtrip(client);

    f.niri()
        .layout
        .windows_for_output_mut(&left)
        .next()
        .unwrap()
        .set_is_window_cast_target(true);

    // Dispatch Wayland without redrawing either output, so we control which one sends frames.
    let roundtrip = |f: &mut Fixture| {
        let sync = f.client(client).send_sync();
        while !sync.done.load(Ordering::Relaxed) {
            let server = &mut f.state.server;
            server
                .event_loop
                .dispatch(Duration::ZERO, &mut server.state)
                .unwrap();
            server.state.niri.display_handle.flush_clients().unwrap();
            f.client(client).dispatch();
        }
    };

    let done = Arc::new(client::SyncData::default());
    surface.frame(&f.client(client).qh, done.clone());
    surface.commit();
    roundtrip(&mut f);

    f.niri()
        .output_state
        .get_mut(&right)
        .unwrap()
        .frame_callback_sequence += 1;
    f.niri().send_frame_callbacks(&right, true);
    roundtrip(&mut f);
    assert!(!done.done.load(Ordering::Relaxed));

    f.niri()
        .output_state
        .get_mut(&left)
        .unwrap()
        .frame_callback_sequence += 1;
    f.niri().send_frame_callbacks(&left, true);
    roundtrip(&mut f);
    assert!(done.done.load(Ordering::Relaxed));
}
