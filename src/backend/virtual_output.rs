use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use niri_config::{Config, OutputName};
use smithay::output::{Mode, Output, PhysicalProperties, Subpixel};
use smithay::utils::Size;

use super::{IpcOutputMap, OutputId, VirtualOutputMarker};
use crate::frame_clock::FrameClock;
use crate::niri::Niri;
use crate::utils::logical_output;

pub(super) fn refresh_interval_from_millihz(refresh_millihz: u64) -> Duration {
    let refresh_millihz = refresh_millihz.max(1);
    let interval_nanos = 1_000_000_000_000 / refresh_millihz;

    if interval_nanos >= 1_000_000_000 {
        Duration::from_micros(16_667)
    } else {
        Duration::from_nanos(interval_nanos)
    }
}

fn set_virtual_output_mode_single(output: &Output, mode: Mode) {
    // Prune historical modes so clients only see the active synthetic mode.
    output.set_preferred(mode);
    output.change_current_state(Some(mode), None, None, None);

    for other in output.modes() {
        if other != mode {
            output.delete_mode(other);
        }
    }
}

fn output_name_exists(
    niri: &Niri,
    ipc_outputs: &Arc<Mutex<IpcOutputMap>>,
    outputs: &HashMap<String, (Output, OutputId)>,
    name: &str,
) -> bool {
    outputs.contains_key(name)
        || niri.global_space.outputs().any(|o| o.name() == name)
        || ipc_outputs.lock().unwrap().values().any(|o| o.name == name)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn create_virtual_output(
    niri: &mut Niri,
    ipc_outputs: &Arc<Mutex<IpcOutputMap>>,
    outputs: &mut HashMap<String, (Output, OutputId)>,
    counter: &mut u32,
    width: Option<u16>,
    height: Option<u16>,
    refresh_rate: Option<u32>,
    name: Option<String>,
) -> Result<String, String> {
    if width == Some(0) {
        return Err("width must be greater than 0".to_string());
    }
    if height == Some(0) {
        return Err("height must be greater than 0".to_string());
    }
    if refresh_rate == Some(0) {
        return Err("refresh rate must be greater than 0".to_string());
    }

    let connector = if let Some(name) = name {
        if name.trim().is_empty() {
            return Err("virtual output name cannot be empty".to_string());
        }
        if output_name_exists(niri, ipc_outputs, outputs, &name) {
            return Err(format!("output '{name}' already exists"));
        }
        name
    } else {
        loop {
            *counter = counter
                .checked_add(1)
                .ok_or_else(|| "virtual output counter overflow".to_string())?;
            let candidate = format!("HEADLESS-{counter}");
            if !output_name_exists(niri, ipc_outputs, outputs, &candidate) {
                break candidate;
            }
        }
    };

    let lookup_name = OutputName {
        connector: connector.clone(),
        make: None,
        model: None,
        serial: None,
    };

    let has_explicit_mode = width.is_some() || height.is_some() || refresh_rate.is_some();
    let (should_connect, resolved_width, resolved_height, resolved_refresh_millihz) = {
        let mut config = niri.config.borrow_mut();
        let output_config = config.outputs.find_mut(&lookup_name);
        let should_connect = !output_config.as_deref().is_some_and(|c| c.off);
        let cfg_mode = output_config.as_deref().and_then(|c| c.mode);

        let resolved_width = width
            .or_else(|| cfg_mode.map(|m| m.mode.width))
            .unwrap_or(1920);
        let resolved_height = height
            .or_else(|| cfg_mode.map(|m| m.mode.height))
            .unwrap_or(1080);
        let resolved_refresh_millihz = refresh_rate
            .map(|r| r.saturating_mul(1000))
            .or_else(|| {
                cfg_mode.map(|m| {
                    let refresh_hz = m.mode.refresh.unwrap_or(60.0);
                    (refresh_hz * 1000.0).round().clamp(1.0, i32::MAX as f64) as u32
                })
            })
            .unwrap_or(60_000);

        if resolved_width == 0 || resolved_height == 0 {
            return Err("width and height must be greater than 0".to_string());
        }

        if has_explicit_mode {
            if let Some(output_config) = output_config {
                output_config.mode = Some(niri_config::output::Mode {
                    custom: true,
                    mode: niri_ipc::ConfiguredMode {
                        width: resolved_width,
                        height: resolved_height,
                        refresh: Some(resolved_refresh_millihz as f64 / 1000.0),
                    },
                });
            }
        }

        (
            should_connect,
            resolved_width,
            resolved_height,
            resolved_refresh_millihz.clamp(1, i32::MAX as u32) as i32,
        )
    };

    let model = connector.clone();
    let make = "niri".to_string();

    let output = Output::new(
        connector.clone(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: make.clone(),
            model: model.clone(),
            serial_number: String::new(),
        },
    );

    let mode = Mode {
        size: Size::from((i32::from(resolved_width), i32::from(resolved_height))),
        refresh: resolved_refresh_millihz,
    };
    set_virtual_output_mode_single(&output, mode);

    output.user_data().insert_if_missing(|| OutputName {
        connector: connector.clone(),
        make: Some(make),
        model: Some(model),
        serial: None,
    });

    output
        .user_data()
        .insert_if_missing(VirtualOutputMarker::default);

    let output_id = OutputId::next();
    let refresh_interval =
        refresh_interval_from_millihz(u64::from(resolved_refresh_millihz as u32));

    let physical_properties = output.physical_properties();
    let ipc_output = niri_ipc::Output {
        name: output.name(),
        make: physical_properties.make,
        model: physical_properties.model,
        serial: None,
        physical_size: None,
        modes: vec![niri_ipc::Mode {
            width: resolved_width,
            height: resolved_height,
            refresh_rate: resolved_refresh_millihz as u32,
            is_preferred: true,
        }],
        current_mode: should_connect.then_some(0),
        is_custom_mode: true,
        vrr_supported: false,
        vrr_enabled: false,
        logical: should_connect.then(|| logical_output(&output)),
        max_bpc: None,
    };

    ipc_outputs.lock().unwrap().insert(output_id, ipc_output);
    outputs.insert(connector.clone(), (output.clone(), output_id));

    if should_connect {
        niri.add_output(output, Some(refresh_interval), false);
    }

    niri.ipc_outputs_changed = true;
    Ok(connector)
}

pub(super) fn remove_virtual_output_from_map(
    niri: &mut Niri,
    ipc_outputs: &Arc<Mutex<IpcOutputMap>>,
    outputs: &mut HashMap<String, (Output, OutputId)>,
    name: &str,
    kind: &str,
) -> Result<(), String> {
    let lookup_name = OutputName {
        connector: name.to_string(),
        make: None,
        model: None,
        serial: None,
    };

    if niri
        .config
        .borrow()
        .outputs
        .find(&lookup_name)
        .is_some_and(|output| output.create_virtual)
    {
        return Err(format!(
            "output '{name}' has create-virtual in config; remove create-virtual from config first or set it off"
        ));
    }

    let (output, output_id) = outputs
        .remove(name)
        .ok_or_else(|| format!("{kind} '{name}' not found"))?;

    ipc_outputs.lock().unwrap().remove(&output_id);

    if niri.output_exists(&output) {
        niri.remove_output(&output);
    }

    niri.ipc_outputs_changed = true;
    Ok(())
}

pub(super) fn apply_config_to_managed_virtual_outputs(
    niri: &mut Niri,
    outputs: &mut HashMap<String, (Output, OutputId)>,
    ipc_outputs: Option<&Arc<Mutex<IpcOutputMap>>>,
    config: &Rc<RefCell<Config>>,
) {
    let config = config.borrow();
    let mut resized_outputs = Vec::new();

    for (output_name, (output, output_id)) in outputs.iter_mut() {
        let name = output.user_data().get::<OutputName>().unwrap();
        let output_config = config.outputs.find(name);

        let is_off = output_config.is_some_and(|c| c.off);
        let new_mode = output_config.and_then(|config| {
            config.mode.as_ref().and_then(|mode_config| {
                if mode_config.mode.width == 0 || mode_config.mode.height == 0 {
                    return None;
                }
                let refresh_hz = mode_config.mode.refresh.unwrap_or(60.0);
                let refresh_millihz =
                    (refresh_hz * 1000.0).round().clamp(1.0, i32::MAX as f64) as i32;
                Some(Mode {
                    size: Size::from((
                        i32::from(mode_config.mode.width),
                        i32::from(mode_config.mode.height),
                    )),
                    refresh: refresh_millihz,
                })
            })
        });

        let mut mode_changed = false;
        if let Some(new_mode) = new_mode {
            if output.current_mode() != Some(new_mode) {
                set_virtual_output_mode_single(output, new_mode);
                mode_changed = true;

                if let Some(ipc_outputs) = ipc_outputs {
                    if let Some(ipc_output) = ipc_outputs.lock().unwrap().get_mut(output_id) {
                        ipc_output.modes = vec![niri_ipc::Mode {
                            width: new_mode.size.w as u16,
                            height: new_mode.size.h as u16,
                            refresh_rate: new_mode.refresh as u32,
                            is_preferred: true,
                        }];
                        ipc_output.is_custom_mode = true;
                    }
                }
            }
        }

        let was_connected = niri
            .global_space
            .outputs()
            .any(|o| o.name() == *output_name);

        match (is_off, was_connected) {
            (true, true) => {
                niri.remove_output(output);
                niri.ipc_outputs_changed = true;
            }
            (false, false) => {
                let refresh_millihz = output
                    .current_mode()
                    .map(|m| m.refresh.max(1) as u64)
                    .unwrap_or(60_000);
                let refresh_interval = refresh_interval_from_millihz(refresh_millihz);
                niri.add_output(output.clone(), Some(refresh_interval), false);
                niri.ipc_outputs_changed = true;
                resized_outputs.push(output.clone());
            }
            _ => {}
        }

        let is_connected = niri
            .global_space
            .outputs()
            .any(|o| o.name() == *output_name);

        if mode_changed && !is_off && is_connected {
            if let Some(new_mode) = output.current_mode() {
                if let Some(output_state) = niri.output_state.get_mut(output) {
                    let refresh_millihz = new_mode.refresh.max(1) as u64;
                    let refresh_interval = refresh_interval_from_millihz(refresh_millihz);
                    output_state.frame_clock = FrameClock::new(Some(refresh_interval), false);
                }
            }

            resized_outputs.push(output.clone());
        }

        if let Some(ipc_outputs) = ipc_outputs {
            if let Some(ipc_output) = ipc_outputs.lock().unwrap().get_mut(output_id) {
                ipc_output.logical = is_connected.then(|| logical_output(output));
                ipc_output.current_mode = is_connected.then_some(0);
            }
        }
    }

    if !resized_outputs.is_empty() {
        niri.ipc_outputs_changed = true;
        for output in resized_outputs {
            if niri.output_state.contains_key(&output) {
                niri.output_resized(&output);
                niri.queue_redraw(&output);
            }
        }
    }
}
