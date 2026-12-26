use std::cell::RefCell;
use std::cmp::max;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::iter::zip;
use std::rc::Rc;

use niri_config::input::{EdgeZone, ScreenEdge};
use niri_config::{
    Action, Bind, Config, Key, ModKey, Modifiers, PinchDirection, RotateDirection, SwipeDirection,
    Trigger,
};
use pangocairo::cairo::{self, ImageSurface};
use pangocairo::pango::{AttrColor, AttrInt, AttrList, AttrString, FontDescription, Weight};
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
use smithay::input::keyboard::xkb::keysym_get_name;
use smithay::output::{Output, WeakOutput};
use smithay::reexports::gbm::Format as Fourcc;
use smithay::utils::{Scale, Transform};

use crate::render_helpers::primary_gpu_texture::PrimaryGpuTextureRenderElement;
use crate::render_helpers::renderer::NiriRenderer;
use crate::render_helpers::texture::{TextureBuffer, TextureRenderElement};
use crate::utils::{output_size, to_physical_precise_round};

const PADDING: i32 = 8;
// const MARGIN: i32 = PADDING * 2;
const FONT: &str = "sans 14px";
const BORDER: i32 = 4;
const LINE_INTERVAL: i32 = 2;
const TITLE: &str = "Important Hotkeys";

pub struct HotkeyOverlay {
    is_open: bool,
    config: Rc<RefCell<Config>>,
    mod_key: ModKey,
    buffers: RefCell<HashMap<WeakOutput, RenderedOverlay>>,
}

pub struct RenderedOverlay {
    buffer: Option<TextureBuffer<GlesTexture>>,
}

impl HotkeyOverlay {
    pub fn new(config: Rc<RefCell<Config>>, mod_key: ModKey) -> Self {
        Self {
            is_open: false,
            config,
            mod_key,
            buffers: RefCell::new(HashMap::new()),
        }
    }

    pub fn show(&mut self) -> bool {
        if !self.is_open {
            self.is_open = true;
            true
        } else {
            false
        }
    }

    pub fn hide(&mut self) -> bool {
        if self.is_open {
            self.is_open = false;
            true
        } else {
            false
        }
    }

    pub fn is_open(&self) -> bool {
        self.is_open
    }

    pub fn on_hotkey_config_updated(&mut self, mod_key: ModKey) {
        self.mod_key = mod_key;
        self.buffers.borrow_mut().clear();
    }

    pub fn render<R: NiriRenderer>(
        &self,
        renderer: &mut R,
        output: &Output,
    ) -> Option<PrimaryGpuTextureRenderElement> {
        if !self.is_open {
            return None;
        }

        let scale = output.current_scale().fractional_scale();
        let output_size = output_size(output);

        let mut buffers = self.buffers.borrow_mut();
        buffers.retain(|output, _| output.is_alive());

        // FIXME: should probably use the working area rather than view size.
        let weak = output.downgrade();
        if let Some(rendered) = buffers.get(&weak) {
            if let Some(buffer) = &rendered.buffer {
                if buffer.texture_scale() != Scale::from(scale) {
                    buffers.remove(&weak);
                }
            }
        }

        let rendered = buffers.entry(weak).or_insert_with(|| {
            let renderer = renderer.as_gles_renderer();
            render(renderer, &self.config.borrow(), self.mod_key, scale)
                .unwrap_or_else(|_| RenderedOverlay { buffer: None })
        });
        let buffer = rendered.buffer.as_ref()?;

        let size = buffer.logical_size();
        let location = (output_size.to_f64().to_point() - size.to_point()).downscale(2.);
        let mut location = location.to_physical_precise_round(scale).to_logical(scale);
        location.x = f64::max(0., location.x);
        location.y = f64::max(0., location.y);

        let elem = TextureRenderElement::from_texture_buffer(
            buffer.clone(),
            location,
            0.9,
            None,
            None,
            Kind::Unspecified,
        );

        Some(PrimaryGpuTextureRenderElement(elem))
    }

    pub fn a11y_text(&self) -> String {
        let config = self.config.borrow();
        let actions = collect_actions(&config);

        let mut buf = String::new();
        writeln!(&mut buf, "{TITLE}").unwrap();

        for action in actions {
            let Some((key, action)) = format_bind(&config.binds.0, action) else {
                continue;
            };

            let key = key.map(|key| key_name(true, self.mod_key, &key));
            let key = key.as_deref().unwrap_or("not bound");

            let action = match pango::parse_markup(&action, '\0') {
                Ok((_attrs, text, _accel)) => text,
                Err(_) => action.into(),
            };

            writeln!(&mut buf, "{key} {action}").unwrap();
        }

        buf
    }
}

/// Returns the actions that a bind triggers.
fn bind_actions(bind: &Bind) -> impl Iterator<Item = &Action> {
    bind.press_action().into_iter().chain(bind.release_action())
}

/// Whether the bind triggers the action, on press or on release.
fn bind_triggers(bind: &Bind, action: &Action) -> bool {
    bind.press_action() == Some(action) || bind.release_action() == Some(action)
}

/// Returns the first action in `actions` that can be triggered by a bind in `binds`.
/// Returns `None` if no such action exists.
fn find_bound_action(binds: &[Bind], actions: &[&'static Action]) -> Option<&'static Action> {
    actions
        .iter()
        .copied()
        .find(|action| binds.iter().any(|bind| bind_triggers(bind, action)))
}

fn format_bind(binds: &[Bind], action: &Action) -> Option<(Option<Key>, String)> {
    let mut bind_with_non_null = None;
    let mut bind_with_custom_title = None;
    let mut found_null_title = false;

    for bind in binds {
        if !bind_triggers(bind, action) {
            continue;
        }

        match &bind.hotkey_overlay_title {
            Some(Some(_)) => {
                bind_with_custom_title.get_or_insert(bind);
            }
            Some(None) => {
                found_null_title = true;
            }
            None => {
                bind_with_non_null.get_or_insert(bind);
            }
        }
    }

    if bind_with_custom_title.is_none() && found_null_title {
        return None;
    }

    let mut title = None;
    let key = if let Some(bind) = bind_with_custom_title.or(bind_with_non_null) {
        if let Some(Some(custom)) = &bind.hotkey_overlay_title {
            title = Some(custom.clone());
        }

        Some(bind.key)
    } else {
        None
    };
    let title = title.unwrap_or_else(|| action_name(action));

    Some((key, title))
}

fn collect_actions(config: &Config) -> Vec<&Action> {
    let binds = &config.binds.0;

    // Collect actions that we want to show.
    let mut actions = vec![&Action::ShowHotkeyOverlay];

    // Prefer Quit(false) if found, otherwise try Quit(true), and if there's neither, fall back to
    // Quit(false).
    actions.push(
        find_bound_action(binds, &[&Action::Quit(false), &Action::Quit(true)])
            .unwrap_or(&Action::Quit(false)),
    );

    let action_move_column_left = find_bound_action(
        binds,
        &[
            &Action::MoveColumnLeft(true),
            &Action::MoveColumnLeft(false),
        ],
    )
    .unwrap_or(&Action::MoveColumnLeft(true));

    let action_move_column_right = find_bound_action(
        binds,
        &[
            &Action::MoveColumnRight(true),
            &Action::MoveColumnRight(false),
        ],
    )
    .unwrap_or(&Action::MoveColumnRight(true));

    let action_focus_workspace_down = find_bound_action(
        binds,
        &[
            &Action::FocusWorkspaceDown(false),
            &Action::FocusWorkspaceDown(true),
        ],
    )
    .unwrap_or(&Action::FocusWorkspaceDown(false));

    let action_focus_workspace_up = find_bound_action(
        binds,
        &[
            &Action::FocusWorkspaceUp(false),
            &Action::FocusWorkspaceUp(true),
        ],
    )
    .unwrap_or(&Action::FocusWorkspaceUp(false));

    actions.extend(&[
        &Action::CloseWindow,
        &Action::FocusColumnLeft,
        &Action::FocusColumnRight,
        action_move_column_left,
        action_move_column_right,
        action_focus_workspace_down,
        action_focus_workspace_up,
    ]);

    // Prefer move-column-to-workspace-down, but fall back to move-window-to-workspace-down.
    actions.push(
        find_bound_action(
            binds,
            &[
                &Action::MoveColumnToWorkspaceDown(true),
                &Action::MoveColumnToWorkspaceDown(false),
                &Action::MoveWindowToWorkspaceDown(true),
                &Action::MoveWindowToWorkspaceDown(false),
            ],
        )
        .unwrap_or(&Action::MoveColumnToWorkspaceDown(true)),
    );

    // Same for -up.
    actions.push(
        find_bound_action(
            binds,
            &[
                &Action::MoveColumnToWorkspaceUp(true),
                &Action::MoveColumnToWorkspaceUp(false),
                &Action::MoveWindowToWorkspaceUp(true),
                &Action::MoveWindowToWorkspaceUp(false),
            ],
        )
        .unwrap_or(&Action::MoveColumnToWorkspaceUp(true)),
    );

    actions.extend(&[
        &Action::SwitchPresetColumnWidth,
        &Action::MaximizeColumn,
        &Action::ConsumeOrExpelWindowLeft,
        &Action::ConsumeOrExpelWindowRight,
        &Action::ToggleWindowFloating,
        &Action::SwitchFocusBetweenFloatingAndTiling,
        &Action::ToggleOverview,
    ]);

    // Screenshot is not as important, can omit if not bound.
    if let Some(action) = binds
        .iter()
        .flat_map(bind_actions)
        .find(|action| matches!(action, Action::Screenshot(_, _, _)))
    {
        actions.push(action);
    }

    // Add actions with a custom hotkey-overlay-title.
    for bind in binds {
        if matches!(bind.hotkey_overlay_title, Some(Some(_))) {
            // Avoid duplicate actions.
            if let Some(action) = bind_actions(bind).next() {
                if !actions.contains(&action) {
                    actions.push(action);
                }
            }
        }
    }

    // Add the spawn actions.
    for action in binds.iter().filter_map(|bind| {
        // Includes the trigger's implied modifier.
        let modifiers = bind.key.modifiers;

        // Only show binds with Mod or Super to filter out stuff like volume up/down.
        // Also filter out wheel and touchpad scroll binds.
        if bind.key.trigger.is_keyboard()
            && modifiers.intersects(Modifiers::COMPOSITOR | Modifiers::SUPER)
        {
            bind_actions(bind)
                .find(|action| matches!(action, Action::Spawn(_) | Action::SpawnSh(_)))
        } else {
            None
        }
    }) {
        // We only show one bind for each action, so we need to deduplicate the Spawn actions.
        if !actions.contains(&action) {
            actions.push(action);
        }
    }

    if config.hotkey_overlay.hide_not_bound {
        // Only keep actions that have been bound
        actions.retain(|&action| binds.iter().any(|bind| bind_triggers(bind, action)))
    }

    actions
}

fn render(
    renderer: &mut GlesRenderer,
    config: &Config,
    mod_key: ModKey,
    scale: f64,
) -> anyhow::Result<RenderedOverlay> {
    let _span = tracy_client::span!("hotkey_overlay::render");

    // let margin = MARGIN * scale;
    let padding: i32 = to_physical_precise_round(scale, PADDING);
    let line_interval: i32 = to_physical_precise_round(scale, LINE_INTERVAL);

    // FIXME: if it doesn't fit, try splitting in two columns or something.
    // let mut target_size = output_size;
    // target_size.w -= margin * 2;
    // target_size.h -= margin * 2;
    // anyhow::ensure!(target_size.w > 0 && target_size.h > 0);

    let strings = collect_actions(config)
        .into_iter()
        .filter_map(|action| format_bind(&config.binds.0, action))
        .map(|(key, action)| {
            let key = key.map(|key| key_name(false, mod_key, &key));
            let key = key.as_deref().unwrap_or("(not bound)");
            let key = format!(" {key} ");
            (key, action)
        })
        .collect::<Vec<_>>();

    let mut font = FontDescription::from_string(FONT);
    font.set_absolute_size(to_physical_precise_round(scale, font.size()));

    let surface = ImageSurface::create(cairo::Format::ARgb32, 0, 0)?;
    let cr = cairo::Context::new(&surface)?;
    let layout = pangocairo::functions::create_layout(&cr);
    layout.context().set_round_glyph_positions(false);
    layout.set_font_description(Some(&font));

    let bold = AttrList::new();
    bold.insert(AttrInt::new_weight(Weight::Bold));
    layout.set_attributes(Some(&bold));
    layout.set_text(TITLE);
    let title_size = layout.pixel_size();

    let attrs = AttrList::new();
    attrs.insert(AttrString::new_family("Monospace"));
    attrs.insert(AttrColor::new_background(12000, 12000, 12000));

    layout.set_attributes(Some(&attrs));
    let key_sizes = strings
        .iter()
        .map(|(key, _)| {
            layout.set_text(key);
            layout.pixel_size()
        })
        .collect::<Vec<_>>();

    layout.set_attributes(None);
    let action_sizes = strings
        .iter()
        .map(|(_, action)| {
            layout.set_markup(action);
            layout.pixel_size()
        })
        .collect::<Vec<_>>();

    let key_width = key_sizes.iter().map(|(w, _)| w).max().unwrap();
    let action_width = action_sizes.iter().map(|(w, _)| w).max().unwrap();
    let mut width = key_width + padding + action_width;

    let mut height = zip(&key_sizes, &action_sizes)
        .map(|((_, key_h), (_, act_h))| max(key_h, act_h))
        .sum::<i32>()
        + (key_sizes.len() - 1) as i32 * line_interval
        + title_size.1
        + padding;

    width += padding * 2;
    height += padding * 2;

    let surface = ImageSurface::create(cairo::Format::ARgb32, width, height)?;
    let cr = cairo::Context::new(&surface)?;
    cr.set_source_rgb(0.1, 0.1, 0.1);
    cr.paint()?;

    cr.move_to(padding.into(), padding.into());
    let layout = pangocairo::functions::create_layout(&cr);
    layout.context().set_round_glyph_positions(false);
    layout.set_font_description(Some(&font));

    cr.set_source_rgb(1., 1., 1.);

    cr.move_to(((width - title_size.0) / 2).into(), padding.into());
    layout.set_attributes(Some(&bold));
    layout.set_text(TITLE);
    pangocairo::functions::show_layout(&cr, &layout);

    cr.move_to(padding.into(), (padding + title_size.1 + padding).into());

    for ((key, action), ((_, key_h), (_, act_h))) in zip(&strings, zip(&key_sizes, &action_sizes)) {
        layout.set_attributes(Some(&attrs));
        layout.set_text(key);
        pangocairo::functions::show_layout(&cr, &layout);

        cr.rel_move_to((key_width + padding).into(), 0.);

        let (attrs, text) = match pango::parse_markup(action, '\0') {
            Ok((attrs, text, _accel)) => (Some(attrs), text),
            Err(err) => {
                warn!("error parsing markup for key {key}: {err}");
                (None, action.into())
            }
        };

        layout.set_attributes(attrs.as_ref());
        layout.set_text(&text);
        pangocairo::functions::show_layout(&cr, &layout);

        cr.rel_move_to(
            (-(key_width + padding)).into(),
            (max(key_h, act_h) + line_interval).into(),
        );
    }

    cr.move_to(0., 0.);
    cr.line_to(width.into(), 0.);
    cr.line_to(width.into(), height.into());
    cr.line_to(0., height.into());
    cr.line_to(0., 0.);
    cr.set_source_rgb(0.5, 0.8, 1.0);
    // Keep the border width even to avoid blurry edges.
    cr.set_line_width((f64::from(BORDER) / 2. * scale).round() * 2.);
    cr.stroke()?;
    drop(cr);

    let data = surface.take_data().unwrap();
    let buffer = TextureBuffer::from_memory(
        renderer,
        &data,
        Fourcc::Argb8888,
        (width, height),
        false,
        scale,
        Transform::Normal,
        Vec::new(),
    )?;

    Ok(RenderedOverlay {
        buffer: Some(buffer),
    })
}

fn action_name(action: &Action) -> String {
    match action {
        Action::Quit(_) => String::from("Exit niri"),
        Action::ShowHotkeyOverlay => String::from("Show Important Hotkeys"),
        Action::CloseWindow => String::from("Close Focused Window"),
        Action::FocusColumnLeft => String::from("Focus Column to the Left"),
        Action::FocusColumnRight => String::from("Focus Column to the Right"),
        Action::MoveColumnLeft(_) => String::from("Move Column Left"),
        Action::MoveColumnRight(_) => String::from("Move Column Right"),
        Action::FocusWorkspaceDown(_) => String::from("Switch Workspace Down"),
        Action::FocusWorkspaceUp(_) => String::from("Switch Workspace Up"),
        Action::MoveColumnToWorkspaceDown(_) => String::from("Move Column to Workspace Down"),
        Action::MoveColumnToWorkspaceUp(_) => String::from("Move Column to Workspace Up"),
        Action::MoveWindowToWorkspaceDown(_) => String::from("Move Window to Workspace Down"),
        Action::MoveWindowToWorkspaceUp(_) => String::from("Move Window to Workspace Up"),
        Action::SwitchPresetColumnWidth => String::from("Switch Preset Column Widths"),
        Action::MaximizeColumn => String::from("Maximize Column"),
        Action::ConsumeOrExpelWindowLeft => String::from("Consume or Expel Window Left"),
        Action::ConsumeOrExpelWindowRight => String::from("Consume or Expel Window Right"),
        Action::ToggleWindowFloating => String::from("Move Window Between Floating and Tiling"),
        Action::SwitchFocusBetweenFloatingAndTiling => {
            String::from("Switch Focus Between Floating and Tiling")
        }
        Action::ToggleOverview => String::from("Open the Overview"),
        Action::Screenshot(_, _, _) => String::from("Take a Screenshot"),
        Action::Spawn(args) => format!(
            "Spawn <span face='monospace' bgcolor='#000000'>{}</span>",
            args.first().unwrap_or(&String::new())
        ),
        Action::SpawnSh(command) => format!(
            "Spawn <span face='monospace' bgcolor='#000000'>{}</span>",
            // Fairly crude but should get the job done in most cases.
            command.split_ascii_whitespace().next().unwrap_or("")
        ),
        _ => String::from("FIXME: Unknown"),
    }
}

fn key_name(screen_reader: bool, mod_key: ModKey, key: &Key) -> String {
    let mut name = String::new();

    // Do not show modifiers implied by the trigger.
    let mut implied = key.trigger.implied_modifier();
    // Spellings of the mod key also imply the compositor modifier (e.g. Mod+Super_L).
    let mod_modifiers = Modifiers::COMPOSITOR | mod_key.to_modifiers();
    if implied.intersects(mod_modifiers) {
        implied |= mod_modifiers;
    }
    let modifiers = key.modifiers & !implied;

    let has_comp_mod = modifiers.contains(Modifiers::COMPOSITOR);

    let mod_key_pretty = modifier_name(mod_key);

    // Compositor mod goes first.
    if has_comp_mod {
        name.push_str(mod_key_pretty);
        name.push_str(" + ");
    }

    const MOD_KEYS: [ModKey; 6] = [
        ModKey::Super,
        ModKey::Ctrl,
        ModKey::Shift,
        ModKey::Alt,
        ModKey::IsoLevel3Shift,
        ModKey::IsoLevel5Shift,
    ];

    for m in MOD_KEYS {
        if modifiers.contains(m.to_modifiers()) && !(has_comp_mod && mod_key == m) {
            name.push_str(modifier_name(m));
            name.push_str(" + ");
        }
    }

    let pretty = match key.trigger {
        Trigger::Keysym(keysym) => prettify_keysym_name(screen_reader, &keysym_get_name(keysym)),
        Trigger::CompositorMod => mod_key_pretty.into(),
        Trigger::Modifier(modifier) => modifier_name(modifier).into(),
        Trigger::MouseLeft => String::from("Mouse Left"),
        Trigger::MouseRight => String::from("Mouse Right"),
        Trigger::MouseMiddle => String::from("Mouse Middle"),
        Trigger::MouseBack => String::from("Mouse Back"),
        Trigger::MouseForward => String::from("Mouse Forward"),
        Trigger::WheelScrollDown => String::from("Wheel Scroll Down"),
        Trigger::WheelScrollUp => String::from("Wheel Scroll Up"),
        Trigger::WheelScrollLeft => String::from("Wheel Scroll Left"),
        Trigger::WheelScrollRight => String::from("Wheel Scroll Right"),
        Trigger::TouchpadScrollDown => String::from("Touchpad Scroll Down"),
        Trigger::TouchpadScrollUp => String::from("Touchpad Scroll Up"),
        Trigger::TouchpadScrollLeft => String::from("Touchpad Scroll Left"),
        Trigger::TouchpadScrollRight => String::from("Touchpad Scroll Right"),
        Trigger::TabletStylusButton1 => String::from("Tablet Stylus Button 1"),
        Trigger::TabletStylusButton2 => String::from("Tablet Stylus Button 2"),
        Trigger::TabletStylusButton3 => String::from("Tablet Stylus Button 3"),
        Trigger::TouchpadSwipe { fingers, direction } => {
            format!(
                "Touchpad {fingers}-Finger Swipe {}",
                swipe_dir_label(direction)
            )
        }
        Trigger::TouchpadTapHold { fingers } => {
            format!("Touchpad {fingers}-Finger Tap-Hold")
        }
        Trigger::TouchpadTapHoldDrag { fingers } => {
            format!("Touchpad {fingers}-Finger Tap-Hold-Drag")
        }
        Trigger::TouchpadPinch { fingers, direction } => {
            format!(
                "Touchpad {fingers}-Finger Pinch {}",
                pinch_dir_label(direction)
            )
        }
        Trigger::TouchSwipe { fingers, direction } => {
            format!(
                "Touch {fingers}-Finger Swipe {}",
                swipe_dir_label(direction)
            )
        }
        Trigger::TouchPinch { fingers, direction } => {
            format!(
                "Touch {fingers}-Finger Pinch {}",
                pinch_dir_label(direction)
            )
        }
        Trigger::TouchRotate { fingers, direction } => {
            format!(
                "Touch {fingers}-Finger Rotate {}",
                rotate_dir_label(direction)
            )
        }
        Trigger::TouchTap { fingers } => {
            format!("Touch {fingers}-Finger Tap")
        }
        Trigger::TouchTapHoldDrag { fingers, direction } => match direction {
            Some(d) => format!(
                "Touch {fingers}-Finger Tap-Hold-Drag {}",
                swipe_dir_label(d)
            ),
            None => format!("Touch {fingers}-Finger Tap-Hold-Drag"),
        },
        Trigger::TouchEdge { edge, zone } => format_touch_edge_label(edge, zone),
    };
    name.push_str(&pretty);

    name
}

fn modifier_name(modifier: ModKey) -> &'static str {
    match modifier {
        ModKey::Super => "Super",
        ModKey::Alt => "Alt",
        ModKey::Shift => "Shift",
        ModKey::Ctrl => "Ctrl",
        ModKey::IsoLevel3Shift => "Mod5",
        ModKey::IsoLevel5Shift => "Mod3",
    }
}

fn swipe_dir_label(d: SwipeDirection) -> &'static str {
    match d {
        SwipeDirection::Up => "Up",
        SwipeDirection::Down => "Down",
        SwipeDirection::Left => "Left",
        SwipeDirection::Right => "Right",
    }
}

fn pinch_dir_label(d: PinchDirection) -> &'static str {
    match d {
        PinchDirection::In => "In",
        PinchDirection::Out => "Out",
    }
}

fn rotate_dir_label(d: RotateDirection) -> &'static str {
    match d {
        RotateDirection::Cw => "CW",
        RotateDirection::Ccw => "CCW",
    }
}

fn format_touch_edge_label(edge: ScreenEdge, zone: Option<EdgeZone>) -> String {
    // Use niri_config's shared edge/zone naming, capitalized for display.
    let edge_name = capitalize_first(edge.as_kdl_name());
    match zone {
        None => format!("Touch Edge {edge_name}"),
        Some(z) => {
            let zone_name = capitalize_first(niri_config::input::zone_kdl_name(edge, z));
            format!("Touch Edge {edge_name}-{zone_name}")
        }
    }
}

fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        None => String::new(),
        Some(c) => c.to_ascii_uppercase().to_string() + chars.as_str(),
    }
}

fn prettify_keysym_name(screen_reader: bool, name: &str) -> String {
    let name = if screen_reader {
        name
    } else {
        match name {
            "slash" => "/",
            "comma" => ",",
            "period" => ".",
            "minus" => "-",
            "equal" => "=",
            "grave" => "`",
            "bracketleft" => "[",
            "bracketright" => "]",
            "adiaeresis" => "Ä",
            "ediaeresis" => "Ë",
            "idiaeresis" => "Ï",
            "odiaeresis" => "Ö",
            "udiaeresis" => "Ü",
            "ydiaeresis" => "Ÿ",
            "wdiaeresis" => "Ẅ",
            _ => name,
        }
    };

    let name = match name {
        "Next" => "Page Down",
        "Prior" => "Page Up",
        "Print" => "PrtSc",
        "Return" => "Enter",
        "space" => "Space",
        _ => name,
    };

    if name.len() == 1 && name.is_ascii() {
        name.to_ascii_uppercase()
    } else {
        name.into()
    }
}

#[cfg(test)]
mod tests {
    use insta::assert_snapshot;

    use super::*;

    #[track_caller]
    fn check(config: &str, action: Action) -> String {
        let config = Config::parse_mem(config).unwrap();
        if let Some((key, title)) = format_bind(&config.binds.0, &action) {
            let key = key.map(|key| key_name(false, ModKey::Super, &key));
            let key = key.as_deref().unwrap_or("(not bound)");
            format!(" {key} : {title}")
        } else {
            String::from("None")
        }
    }

    #[test]
    fn test_format_bind() {
        // Not bound.
        assert_snapshot!(check("", Action::Screenshot(true, true, None)), @" (not bound) : Take a Screenshot");

        // Bare modifier binds.
        assert_snapshot!(
            check(
                r#"binds {
                    Alt { close-window; }
                }"#,
                Action::CloseWindow,
            ),
            @" Alt : Close Focused Window"
        );
        assert_snapshot!(
            check(
                r#"binds {
                    Ctrl { close-window; }
                    Shift { close-window; }
                }"#,
                Action::CloseWindow,
            ),
            @" Ctrl : Close Focused Window"
        );
        assert_snapshot!(
            check(
                r#"binds {
                    Mod5 { close-window; }
                    Mod3 { close-window; }
                }"#,
                Action::CloseWindow,
            ),
            @" Mod5 : Close Focused Window"
        );
        assert_snapshot!(
            check(
                r#"binds {
                    Super { close-window; }
                }"#,
                Action::CloseWindow,
            ),
            @" Super : Close Focused Window"
        );

        // Modifier + modifier binds: a held modifier key with another modifier key as the trigger.
        assert_snapshot!(
            check(
                r#"binds {
                    Ctrl+Alt_L { close-window; }
                }"#,
                Action::CloseWindow,
            ),
            @" Ctrl + Alt_L : Close Focused Window"
        );
        assert_snapshot!(
            check(
                r#"binds {
                    Alt+Ctrl { close-window; }
                }"#,
                Action::CloseWindow,
            ),
            @" Alt + Ctrl : Close Focused Window"
        );

        // A Ctrl keysym names only one side of the keyboard, so it keeps its exact name instead of
        // being shortened to `Ctrl`.
        assert_snapshot!(
            check(
                r#"binds {
                    Control_L { close-window; }
                }"#,
                Action::CloseWindow,
            ),
            @" Control_L : Close Focused Window"
        );
        assert_snapshot!(
            check(
                r#"binds {
                    Mod+Control_R { close-window; }
                }"#,
                Action::CloseWindow,
            ),
            @" Super + Control_R : Close Focused Window"
        );

        // A release bind is shown too.
        assert_snapshot!(
            check(
                r#"binds {
                    Mod {
                        release { toggle-overview; }
                    }
                }"#,
                Action::ToggleOverview,
            ),
            @" Super : Open the Overview"
        );

        // Same for the release action of a bind with both actions.
        assert_snapshot!(
            check(
                r#"binds {
                    Mod+Shift+Q {
                        press { close-window; }
                        release { toggle-overview; }
                    }
                }"#,
                Action::ToggleOverview,
            ),
            @" Super + Shift + Q : Open the Overview"
        );

        // Bound with a default title.
        assert_snapshot!(
            check(
                r#"binds {
                    Mod+P { screenshot; }
                }"#,
                Action::Screenshot(true, true, None),
            ),
            @" Super + P : Take a Screenshot"
        );

        // Custom title.
        assert_snapshot!(
            check(
                r#"binds {
                    Mod+P hotkey-overlay-title="Hello" { screenshot; }
                }"#,
                Action::Screenshot(true, true, None),
            ),
            @" Super + P : Hello"
        );

        // Prefer first bind.
        assert_snapshot!(
            check(
                r#"binds {
                    Mod+P { screenshot; }
                    Print { screenshot; }
                }"#,
                Action::Screenshot(true, true, None),
            ),
            @" Super + P : Take a Screenshot"
        );

        // Prefer bind with custom title.
        assert_snapshot!(
            check(
                r#"binds {
                    Mod+P { screenshot; }
                    Print hotkey-overlay-title="My Cool Bind" { screenshot; }
                }"#,
                Action::Screenshot(true, true, None),
            ),
            @" PrtSc : My Cool Bind"
        );

        // Prefer first bind with custom title.
        assert_snapshot!(
            check(
                r#"binds {
                    Mod+P hotkey-overlay-title="First" { screenshot; }
                    Print hotkey-overlay-title="My Cool Bind" { screenshot; }
                }"#,
                Action::Screenshot(true, true, None),
            ),
            @" Super + P : First"
        );

        // Any bind with null title hides it.
        assert_snapshot!(
            check(
                r#"binds {
                    Mod+P { screenshot; }
                    Print hotkey-overlay-title=null { screenshot; }
                }"#,
                Action::Screenshot(true, true, None),
            ),
            @"None"
        );

        // Custom title takes preference over null.
        assert_snapshot!(
            check(
                r#"binds {
                    Mod+P hotkey-overlay-title="Hello" { screenshot; }
                    Print hotkey-overlay-title=null { screenshot; }
                }"#,
                Action::Screenshot(true, true, None),
            ),
            @" Super + P : Hello"
        );

        // Mod overlapping with trigger.
        assert_snapshot!(
            check(
                r#"binds {
                    Mod+Super_L { screenshot; }
                }"#,
                Action::Screenshot(true, true, None),
            ),
            @" Super_L : Take a Screenshot"
        );
        assert_snapshot!(
            check(
                r#"binds {
                    Mod+Super { screenshot; }
                }"#,
                Action::Screenshot(true, true, None),
            ),
            @" Super : Take a Screenshot"
        );
        assert_snapshot!(
            check(
                r#"binds {
                    Super+Mod { screenshot; }
                }"#,
                Action::Screenshot(true, true, None),
            ),
            @" Super : Take a Screenshot"
        );
    }

    #[test]
    fn test_collect_actions() {
        // Release binds count as bound, both for the actions that are always listed and for the
        // ones that are only listed when bound.
        let config = Config::parse_mem(
            r#"binds {
                Alt {
                    release { screenshot; }
                }
                Mod {
                    release { spawn "foot"; }
                }
            }"#,
        )
        .unwrap();

        let actions = collect_actions(&config);
        assert!(actions.contains(&&Action::Screenshot(true, true, None)));
        assert!(actions.contains(&&Action::Spawn(vec![String::from("foot")])));

        // Release binds keep actions in the list with hide-not-bound.
        let config = Config::parse_mem(
            r#"binds {
                Mod {
                    release { toggle-overview; }
                }
            }
            hotkey-overlay { hide-not-bound; }"#,
        )
        .unwrap();

        assert!(collect_actions(&config).contains(&&Action::ToggleOverview));

        // A release bind with a custom title adds its action to the list.
        let config = Config::parse_mem(
            r#"binds {
                Mod+Q hotkey-overlay-title="Custom" {
                    release { center-column; }
                }
            }"#,
        )
        .unwrap();

        assert!(collect_actions(&config).contains(&&Action::CenterColumn));

        // Various filtering behavior.
        let config = Config::parse_mem(
            r#"binds {
                XF86AudioMute { spawn "Mute"; }
                Super_L { spawn "Super_L"; }
                Mod { spawn "Mod"; }
                Shift_L { spawn "Shift_L"; }
                Alt { spawn "Alt"; }
                Mod+Shift_L { spawn "Mod+Shift_L"; }
                Super+Ctrl { spawn "Super+Ctrl"; }
                Mod+Alt { spawn "Mod+Alt"; }
            }"#,
        )
        .unwrap();

        let mut snapshot = String::new();
        for action in collect_actions(&config) {
            if let Action::Spawn(args) = action {
                snapshot.push_str(&args[0]);
                snapshot.push('\n');
            }
        }
        assert_snapshot!(snapshot, @"
        Super_L
        Mod
        Mod+Shift_L
        Super+Ctrl
        Mod+Alt
        ");
    }

    #[test]
    fn test_find_bound_action() {
        let priority = [&Action::Quit(false), &Action::Quit(true)];
        for (config_text, expected_match) in [
            (
                r"binds { Mod+Q { quit skip-confirmation=true; }; }",
                Some(&Action::Quit(true)),
            ),
            (
                r"binds { Mod+Q { quit skip-confirmation=false; }; }",
                Some(&Action::Quit(false)),
            ),
            (
                r"binds {
                    Mod+Shift+Q { quit skip-confirmation=true; };
                    Mod+Q { quit skip-confirmation=false; };
                }",
                Some(&Action::Quit(false)),
            ),
            (
                r"binds {
                    Mod+Shift+Q { quit skip-confirmation=false; };
                    Mod+Q { quit skip-confirmation=true; };
                }",
                Some(&Action::Quit(false)),
            ),
            (r"binds { }", None),
        ] {
            let config = Config::parse_mem(config_text).unwrap();
            let binds = config.binds.0;

            assert_eq!(find_bound_action(&binds, &priority), expected_match)
        }
    }
}
