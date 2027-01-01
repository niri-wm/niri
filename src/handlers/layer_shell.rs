use niri_config::animations::LayerCloseAnim;
use smithay::desktop::{layer_map_for_output, LayerSurface, PopupKind, WindowSurfaceType};
use smithay::output::Output;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Rectangle, Scale};
use smithay::wayland::compositor::{
    add_pre_commit_hook, get_parent, with_states, BufferAssignment, HookId, SurfaceAttributes,
};
use smithay::wayland::shell::wlr_layer::{
    self, Layer, LayerSurface as WlrLayerSurface, LayerSurfaceCachedState, LayerSurfaceData,
    WlrLayerShellHandler, WlrLayerShellState,
};
use smithay::wayland::shell::xdg::PopupSurface;

use crate::animation::Animation;
use crate::layer::closing_layer::ClosingLayer;
use crate::layer::mapped::LayerSurfaceRenderSnapshot;
use crate::layer::{MappedLayer, ResolvedLayerRules};
use crate::niri::State;
use crate::utils::{is_mapped, output_size, send_scale_transform};

impl WlrLayerShellHandler for State {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.niri.layer_shell_state
    }

    fn new_layer_surface(
        &mut self,
        surface: WlrLayerSurface,
        wl_output: Option<WlOutput>,
        _layer: Layer,
        namespace: String,
    ) {
        let output = if let Some(wl_output) = &wl_output {
            self.niri.output_from_resource(wl_output)
        } else {
            self.niri.layout.active_output().cloned()
        };
        let Some(output) = output else {
            warn!("no output for new layer surface, closing");
            surface.send_close();
            return;
        };

        let wl_surface = surface.wl_surface().clone();
        let is_new = self.niri.unmapped_layer_surfaces.insert(wl_surface);
        assert!(is_new);

        let mut map = layer_map_for_output(&output);
        map.map_layer(&LayerSurface::new(surface, namespace))
            .unwrap();
    }

    fn layer_destroyed(&mut self, surface: WlrLayerSurface) {
        let wl_surface = surface.wl_surface();
        self.niri.unmapped_layer_surfaces.remove(wl_surface);

        let found = self.niri.layout.outputs().find_map(|o| {
            let map = layer_map_for_output(o);
            let layer = map
                .layers()
                .find(|&layer| layer.layer_surface() == &surface)
                .cloned()?;
            Some((o.clone(), layer))
        });

        let output = if let Some((output, layer)) = found {
            let mut map = layer_map_for_output(&output);
            let geo = map.layer_geometry(&layer);

            if let Some(mut mapped) = self.niri.mapped_layer_surfaces.remove(&layer) {
                if let Some(geo) = geo {
                    self.backend.with_primary_renderer(|renderer| {
                        mapped.store_unmap_snapshot_if_empty(renderer, geo.size.to_f64());
                    });
                    let snapshot = mapped.take_unmap_snapshot();
                    let anim_config = {
                        let config = self.niri.config.borrow();
                        mapped.rules().effective_layer_close(&config.animations)
                    };
                    let for_backdrop = mapped.place_within_backdrop();
                    self.start_close_animation_for_layer(
                        &output,
                        &layer,
                        geo,
                        snapshot,
                        &anim_config,
                        for_backdrop,
                    );
                }
            }

            map.unmap_layer(&layer);
            drop(map);
            Some(output)
        } else {
            // This might be a previously-mapped layer that got destroyed after its output.
            // The Output object and its layer map may still be alive for a bit, but inert.
            self.niri
                .mapped_layer_surfaces
                .retain(|l, _| *l.layer_surface() != surface);

            None
        };
        if let Some(output) = output {
            self.niri.output_resized(&output);
        }
    }

    fn new_popup(&mut self, _parent: WlrLayerSurface, popup: PopupSurface) {
        self.unconstrain_popup(&PopupKind::Xdg(popup));
    }
}

impl State {
    pub fn layer_shell_handle_commit(&mut self, surface: &WlSurface) -> bool {
        let mut root_surface = surface.clone();
        while let Some(parent) = get_parent(&root_surface) {
            root_surface = parent;
        }

        let output = self
            .niri
            .layout
            .outputs()
            .find(|o| {
                let map = layer_map_for_output(o);
                map.layer_for_surface(&root_surface, WindowSurfaceType::TOPLEVEL)
                    .is_some()
            })
            .cloned();
        let Some(output) = output else {
            return false;
        };

        if surface != &root_surface {
            // This is an unsync layer-shell subsurface.
            self.niri.queue_redraw(&output);
            return true;
        }

        let mut map = layer_map_for_output(&output);

        let layer = map
            .layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)
            .unwrap()
            .clone();

        if is_mapped(surface) {
            let was_mapped = self.niri.mapped_layer_surfaces.contains_key(&layer);

            // A remapped surface cancels its close animation.
            self.niri.closing_layers.retain(|_, closings| {
                closings.retain(|closing| !closing.matches_surface(&layer));
                !closings.is_empty()
            });

            // Handle map edge: create state and start the open animation once.
            // And then resolve rules for newly mapped layer surfaces.
            if !was_mapped {
                self.niri.unmapped_layer_surfaces.remove(surface);

                let config = self.niri.config.borrow();

                let rules = &config.layer_rules;
                let rules = ResolvedLayerRules::compute(rules, &layer, self.niri.is_at_startup);
                let anim_config = rules.effective_layer_open(&config.animations);

                let output_size = output_size(&output);
                let scale = output.current_scale().fractional_scale();

                let hook = add_mapped_layer_pre_commit_hook(&layer);
                let mut mapped = MappedLayer::new(
                    layer.clone(),
                    hook,
                    rules,
                    output_size,
                    scale,
                    self.niri.clock.clone(),
                    &config,
                );

                // Start the open animation immediately on map.
                mapped.start_open_animation(&anim_config, anim_config.custom_shader.clone());

                // Arrange after the open animation started so the client gets a configure
                // for the arranged size. Exclusive zones are (re)computed here; every path
                // through this handler ends in output_resized(), which arranges again.
                map.arrange();

                let prev = self
                    .niri
                    .mapped_layer_surfaces
                    .insert(layer.clone(), mapped);
                if prev.is_some() {
                    error!("MappedLayer was present for an unmapped surface");
                }
            } else {
                // The surface remains mapped.

                // Arrange first so geometry and exclusives pick up any size the client just
                // committed.
                map.arrange();

                if let Some(mapped) = self.niri.mapped_layer_surfaces.get_mut(&layer) {
                    // Check if the layer changed.
                    if mapped.take_recompute_rules_on_commit() {
                        let config = self.niri.config.borrow();
                        if mapped
                            .recompute_layer_rules(&config.layer_rules, self.niri.is_at_startup)
                        {
                            mapped.update_config(&config);
                        }
                    }
                } else {
                    error!("MappedLayer missing for a mapped surface");
                }
            }

            // Give focus to newly mapped on-demand surfaces. Some launchers like lxqt-runner rely
            // on this behavior. While this behavior doesn't make much sense for other clients like
            // panels, the consensus seems to be that it's not a big deal since panels generally
            // only open once at the start of the session.
            //
            // Note that:
            // 1) Exclusive layer surfaces already get focus automatically in
            //    update_keyboard_focus().
            // 2) Same-layer exclusive layer surfaces are already preferred to on-demand surfaces in
            //    update_keyboard_focus(), so we don't need to check for that here.
            //
            // https://github.com/niri-wm/niri/issues/641
            let on_demand = layer.cached_state().keyboard_interactivity
                == wlr_layer::KeyboardInteractivity::OnDemand;
            if !was_mapped && on_demand {
                // I guess it'd make sense to check that no higher-layer on-demand surface
                // has focus, but Smithay's Layer doesn't implement Ord so this would be a
                // little annoying.
                self.niri.layer_shell_on_demand_focus = Some(layer.clone());
            }

            // If a mapped surface switches from on-demand to none, drop its focus immediately,
            // because otherwise when a surface switches back and forth in a single event loop
            // cycle, the focus will never get dropped.
            let none = layer.cached_state().keyboard_interactivity
                == wlr_layer::KeyboardInteractivity::None;
            if none && self.niri.layer_shell_on_demand_focus.as_ref() == Some(&layer) {
                self.niri.layer_shell_on_demand_focus = None;
            }
        } else {
            // The surface is unmapped.

            // Geometry here is the last arranged one: this path deliberately skips
            // arrange() so a teardown-shrunk size can't poison the close animation.
            // (output_resized() below arranges again for everyone else.)
            // ClosingLayer::new still keeps its snapshot-size fallback for safety.
            let geo = map.layer_geometry(&layer);
            if let Some(mapped) = self.niri.mapped_layer_surfaces.remove(&layer) {
                let mut mapped = mapped;
                if mapped.take_recompute_rules_on_commit() {
                    let config = self.niri.config.borrow();
                    if mapped.recompute_layer_rules(&config.layer_rules, self.niri.is_at_startup) {
                        mapped.update_config(&config);
                    }
                }

                if let Some(geo) = geo {
                    let snapshot = mapped.take_unmap_snapshot();
                    let anim_config = {
                        let config = self.niri.config.borrow();
                        mapped.rules().effective_layer_close(&config.animations)
                    };
                    let for_backdrop = mapped.place_within_backdrop();
                    self.start_close_animation_for_layer(
                        &output,
                        &layer,
                        geo,
                        snapshot,
                        &anim_config,
                        for_backdrop,
                    );
                } else {
                    warn!(
                        layer = ?layer.wl_surface(),
                        namespace = layer.namespace(),
                        "skipping layer close animation: missing geometry on unmap"
                    );
                }

                // A mapped surface got unmapped via a null commit. Now it needs to do a new
                // initial commit again.
                self.niri.unmapped_layer_surfaces.insert(surface.clone());
            } else {
                // An unmapped surface remains unmapped.

                // Arrange first so a first configure carries the arranged size (this path never
                // handles mapped surfaces, so no close-animation geometry is at
                // stake here).
                map.arrange();

                // If we haven't sent an initial configure yet, we should do so.
                let initial_configure_sent = with_states(surface, |states| {
                    states
                        .data_map
                        .get::<LayerSurfaceData>()
                        .unwrap()
                        .lock()
                        .unwrap()
                        .initial_configure_sent
                });
                if !initial_configure_sent {
                    let scale = output.current_scale();
                    let transform = output.current_transform();
                    with_states(surface, |data| {
                        send_scale_transform(surface, data, scale, transform);
                    });

                    layer.layer_surface().send_configure();
                }
                // If we already sent an initial configure, then map.arrange() above had just sent
                // it a new configure, if needed.
            }
        }

        drop(map);

        // This will call queue_redraw() inside.
        self.niri.output_resized(&output);

        true
    }

    fn start_close_animation_for_layer(
        &mut self,
        output: &Output,
        layer: &LayerSurface,
        geo: Rectangle<i32, Logical>,
        snapshot: Option<LayerSurfaceRenderSnapshot>,
        anim_config: &LayerCloseAnim,
        for_backdrop: bool,
    ) {
        let scale = Scale::from(output.current_scale().fractional_scale());

        let Some(snapshot) = snapshot else {
            debug!("error starting layer close animation: missing layer snapshot");
            return;
        };

        if snapshot.contents.is_empty() && snapshot.blocked_out_contents.is_empty() {
            debug!("error starting layer close animation: layer snapshot is empty");
            return;
        }

        let anim = Animation::new(self.niri.clock.clone(), 0., 1., 0., anim_config.anim);

        let key = (
            output.clone(),
            ClosingLayer::level_index(layer.layer()),
            for_backdrop,
        );
        self.backend.with_primary_renderer(|renderer| {
            let res = ClosingLayer::new(
                renderer,
                snapshot,
                scale,
                geo.size.to_f64(),
                geo.loc.to_f64(),
                anim,
                anim_config.custom_shader.clone(),
                layer.clone(),
            );

            match res {
                Ok(closing) => {
                    self.niri
                        .closing_layers
                        .entry(key)
                        .or_default()
                        .push(closing);
                }
                Err(err) => warn!("error starting layer close animation: {err:?}"),
            }
        });
    }
}

fn add_mapped_layer_pre_commit_hook(layer: &LayerSurface) -> HookId {
    // NOTE: The hook closures below do an O(n) scan of mapped_layer_surfaces to find the entry
    // matching `surface`. The hook API doesn't support capturing an identity key for direct lookup.
    // With typical panel counts this is negligible; if it becomes a concern, store the LayerSurface
    // clone or a dedicated key in the closure for O(1) lookup.
    add_pre_commit_hook::<State, _>(layer.wl_surface(), move |state, _dh, surface| {
        let (layer_changed, got_unmapped) = with_states(surface, |states| {
            let layer_changed = {
                let mut guard = states.cached_state.get::<LayerSurfaceCachedState>();
                let pending_layer = guard.pending().layer;
                let current_layer = guard.current().layer;
                pending_layer != current_layer
            };

            let got_unmapped = {
                let mut guard = states.cached_state.get::<SurfaceAttributes>();
                match guard.pending().buffer.as_ref() {
                    // Null commit: surface is about to lose its buffer entirely.
                    // Snapshot now while current state is still live.
                    Some(BufferAssignment::Removed) => true,
                    _ => false,
                }
            };

            (layer_changed, got_unmapped)
        });

        if layer_changed {
            for mapped in state.niri.mapped_layer_surfaces.values_mut() {
                if mapped.surface().wl_surface() == surface {
                    mapped.set_recompute_rules_on_commit();
                    break;
                }
            }
        }

        if got_unmapped {
            // Capture while the last live buffer is still attached at pre-commit time.
            // First-wins: never overwrite a stored snapshot with a later frame.
            // The layer is still in the map here, so resolve arranged geometry directly.
            let geo_size = state.niri.layout.outputs().find_map(|o| {
                let map = layer_map_for_output(o);
                let layer = map.layers().find(|l| l.wl_surface() == surface)?;
                map.layer_geometry(layer).map(|geo| geo.size.to_f64())
            });
            let Some(geo_size) = geo_size else {
                return;
            };
            for mapped in state.niri.mapped_layer_surfaces.values_mut() {
                if mapped.surface().wl_surface() == surface {
                    state.backend.with_primary_renderer(|renderer| {
                        mapped.store_unmap_snapshot_if_empty(renderer, geo_size);
                    });
                    break;
                }
            }
        }
    })
}
