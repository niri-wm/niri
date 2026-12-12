use crate::niri::RedrawState;

use super::*;

#[test]
fn virtual_output_custom_mode_does_not_accumulate_modes() {
    let mut f = Fixture::new();

    let name = {
        let state = f.niri_state();
        state
            .backend
            .create_virtual_output(
                &mut state.niri,
                Some(1920),
                Some(1080),
                Some(60),
                Some("sunshine".to_owned()),
            )
            .unwrap()
    };

    let output = f
        .niri()
        .global_space
        .outputs()
        .find(|o| o.name() == name)
        .unwrap()
        .clone();

    {
        let modes = output.modes();
        assert_eq!(modes.len(), 1);
        assert_eq!(modes[0].size.w, 1920);
        assert_eq!(modes[0].size.h, 1080);
    }

    {
        let state = f.niri_state();
        state.apply_transient_output_config(
            &name,
            niri_ipc::OutputAction::CustomMode {
                mode: niri_ipc::ConfiguredMode {
                    width: 3200,
                    height: 1800,
                    refresh: Some(60.0),
                },
            },
        );
    }

    {
        let modes = output.modes();
        assert_eq!(modes.len(), 1);
        assert_eq!(modes[0].size.w, 3200);
        assert_eq!(modes[0].size.h, 1800);
    }

    {
        let state = f.niri_state();
        state.apply_transient_output_config(
            &name,
            niri_ipc::OutputAction::CustomMode {
                mode: niri_ipc::ConfiguredMode {
                    width: 1920,
                    height: 1080,
                    refresh: Some(60.0),
                },
            },
        );
    }

    {
        let modes = output.modes();
        assert_eq!(modes.len(), 1);
        assert_eq!(modes[0].size.w, 1920);
        assert_eq!(modes[0].size.h, 1080);
    }
}

#[test]
fn removing_off_virtual_output_does_not_panic_and_marks_ipc_changed() {
    let mut f = Fixture::new();

    let name = {
        let state = f.niri_state();
        state
            .backend
            .create_virtual_output(
                &mut state.niri,
                Some(1920),
                Some(1080),
                Some(60),
                Some("virt".to_owned()),
            )
            .unwrap()
    };

    {
        let state = f.niri_state();
        state.apply_transient_output_config(&name, niri_ipc::OutputAction::Off);
        state.niri.ipc_outputs_changed = false;
    }

    {
        let state = f.niri_state();
        state
            .backend
            .remove_virtual_output(&mut state.niri, &name)
            .unwrap();
        assert!(state.niri.ipc_outputs_changed);
    }
}

#[test]
fn config_remove_virtual_output_fails_while_configured() {
    let mut f = Fixture::new();
    let name = "virt";

    {
        let state = f.niri_state();
        state.modify_output_config(name, |config| {
            config.create_virtual = true;
        });
    }

    let result = {
        let state = f.niri_state();
        state.backend.remove_virtual_output(&mut state.niri, name)
    };

    assert!(result.is_err());
    assert!(result.unwrap_err().contains("create-virtual"));
}

#[test]
fn unnamed_virtual_outputs_skip_existing_names() {
    let mut f = Fixture::new();

    let named = {
        let state = f.niri_state();
        state
            .backend
            .create_virtual_output(
                &mut state.niri,
                None,
                None,
                None,
                Some("HEADLESS-1".to_owned()),
            )
            .unwrap()
    };
    assert_eq!(named, "HEADLESS-1");

    let auto = {
        let state = f.niri_state();
        state
            .backend
            .create_virtual_output(&mut state.niri, None, None, None, None)
            .unwrap()
    };
    assert_eq!(auto, "HEADLESS-2");
}

#[test]
fn virtual_output_rejects_zero_dimensions_and_refresh() {
    let mut f = Fixture::new();
    let state = f.niri_state();

    assert!(state
        .backend
        .create_virtual_output(&mut state.niri, Some(0), Some(1080), Some(60), None)
        .is_err());
    assert!(state
        .backend
        .create_virtual_output(&mut state.niri, Some(1920), Some(0), Some(60), None)
        .is_err());
    assert!(state
        .backend
        .create_virtual_output(&mut state.niri, Some(1920), Some(1080), Some(0), None)
        .is_err());
}

#[test]
fn virtual_output_off_clears_ipc_current_mode_and_logical() {
    let mut f = Fixture::new();

    let name = {
        let state = f.niri_state();
        state
            .backend
            .create_virtual_output(
                &mut state.niri,
                Some(1920),
                Some(1080),
                Some(60),
                Some("virt".to_owned()),
            )
            .unwrap()
    };

    {
        let state = f.niri_state();
        state.apply_transient_output_config(&name, niri_ipc::OutputAction::Off);
        let ipc_outputs = state.backend.ipc_outputs();
        let guard = ipc_outputs.lock().unwrap();
        let ipc = guard.values().find(|o| o.name == name).unwrap();
        assert!(ipc.logical.is_none());
        assert_eq!(ipc.current_mode, None);
    }

    {
        let state = f.niri_state();
        state.apply_transient_output_config(&name, niri_ipc::OutputAction::On);
        let ipc_outputs = state.backend.ipc_outputs();
        let guard = ipc_outputs.lock().unwrap();
        let ipc = guard.values().find(|o| o.name == name).unwrap();
        assert!(ipc.logical.is_some());
        assert_eq!(ipc.current_mode, Some(0));
    }
}

#[test]
fn explicit_mode_overrides_stale_transient_config_on_recreate() {
    let mut f = Fixture::new();
    let name = "sunshine";

    {
        let state = f.niri_state();
        state
            .backend
            .create_virtual_output(
                &mut state.niri,
                Some(1920),
                Some(1080),
                Some(60),
                Some(name.to_owned()),
            )
            .unwrap();
        state.apply_transient_output_config(
            name,
            niri_ipc::OutputAction::CustomMode {
                mode: niri_ipc::ConfiguredMode {
                    width: 1280,
                    height: 720,
                    refresh: Some(60.0),
                },
            },
        );
        state
            .backend
            .remove_virtual_output(&mut state.niri, name)
            .unwrap();
        state
            .backend
            .create_virtual_output(
                &mut state.niri,
                Some(2560),
                Some(1440),
                Some(120),
                Some(name.to_owned()),
            )
            .unwrap();
        state.reload_output_config();
    }

    let output = f
        .niri()
        .global_space
        .outputs()
        .find(|o| o.name() == name)
        .unwrap()
        .clone();
    let mode = output.current_mode().unwrap();
    assert_eq!(mode.size.w, 2560);
    assert_eq!(mode.size.h, 1440);
    assert_eq!(mode.refresh, 120_000);
}

#[test]
fn virtual_output_redraw_waits_for_virtual_vblank() {
    let mut f = Fixture::new();

    let name = {
        let state = f.niri_state();
        state
            .backend
            .create_virtual_output(
                &mut state.niri,
                Some(1920),
                Some(1080),
                Some(60),
                Some("virt".to_owned()),
            )
            .unwrap()
    };

    let output = f
        .niri()
        .global_space
        .outputs()
        .find(|o| o.name() == name)
        .unwrap()
        .clone();

    {
        let state = f.niri_state();
        state.niri.redraw_queued_outputs(&mut state.backend);
        assert!(matches!(
            state.niri.output_state[&output].redraw_state,
            RedrawState::WaitingForVirtualVBlank {
                redraw_needed: false,
                ..
            }
        ));

        state.niri.queue_redraw(&output);
        assert!(matches!(
            state.niri.output_state[&output].redraw_state,
            RedrawState::WaitingForVirtualVBlank {
                redraw_needed: true,
                ..
            }
        ));

        let seq_before = state.niri.output_state[&output].frame_callback_sequence;
        state.niri.redraw_queued_outputs(&mut state.backend);
        assert_eq!(
            state.niri.output_state[&output].frame_callback_sequence,
            seq_before
        );
    }
}

#[test]
fn touch_input_map_to_focused_output_targets_virtual_output() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));

    let first = f
        .niri()
        .global_space
        .outputs()
        .next()
        .unwrap()
        .clone();

    let name = {
        let state = f.niri_state();
        state
            .backend
            .create_virtual_output(
                &mut state.niri,
                Some(1920),
                Some(1080),
                Some(60),
                Some("virt".to_owned()),
            )
            .unwrap()
    };

    let virt = f
        .niri()
        .global_space
        .outputs()
        .find(|o| o.name() == name)
        .unwrap()
        .clone();

    f.niri().layout.focus_output(&virt);

    assert_eq!(f.niri().output_for_touch().unwrap().clone(), first);

    f.niri().config.borrow_mut().input.touch.map_to_focused_output = true;
    assert_eq!(f.niri().output_for_touch().unwrap().clone(), virt);
}
