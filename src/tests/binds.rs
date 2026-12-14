use std::fmt::Write as _;

use insta::assert_snapshot;
use niri_config::{Action, BoundAction, Config};
use smithay::backend::input::{InputEvent, InputTime, KeyState, Keycode};
use smithay::input::keyboard::keysyms::{KEY_Shift_L, KEY_Super_L, KEY_q, KEY_w, KEY_KP_1};
use smithay::input::keyboard::xkb::Keymap;
use wayland_client::protocol::wl_pointer;
use wayland_client::protocol::wl_surface::WlSurface;

use crate::protocols::raw::xx_hotkey::v1::client::xx_hotkey_manager_v1::Modifiers as HotkeyModifiers;
use crate::tests::client::{ClientId, State};
use crate::tests::fixture::Fixture;
use crate::tests::test_input_backend::{TestInputBackend, TestKeyboardKeyEvent};

#[derive(Clone, Copy)]
enum Op {
    Press(Keycode),
    Release(Keycode),
    MouseButton {
        name: &'static str,
        code: u32,
        state: wl_pointer::ButtonState,
    },
    /// A scroll tick. Scrolls are momentary events, so they have no press or release.
    Scroll {
        name: &'static str,
        source: wl_pointer::AxisSource,
        /// Positive scrolls down.
        amount: f64,
    },
}

/// Mouse buttons that can be pressed and released, named after the binds that trigger them.
const MOUSE_BUTTONS: &[(&str, u32)] = &[
    ("MouseLeft", 0x110),
    ("MouseRight", 0x111),
    ("MouseMiddle", 0x112),
    ("MouseBack", 0x113),
    ("MouseForward", 0x114),
];

/// Scrolls, named after the binds that trigger them.
const SCROLLS: &[(&str, wl_pointer::AxisSource, f64)] = &[
    ("WheelScrollDown", wl_pointer::AxisSource::Wheel, 10.),
    ("WheelScrollUp", wl_pointer::AxisSource::Wheel, -10.),
];

fn parse(keymap: &Keymap, input: &str) -> Vec<Op> {
    let mut ops = Vec::new();
    for part in input.split_ascii_whitespace() {
        // Scrolls are momentary, so they are written without a prefix.
        let (pressed, name) = match part.as_bytes().first() {
            Some(b'+') => (Some(true), &part[1..]),
            Some(b'-') => (Some(false), &part[1..]),
            _ => (None, part),
        };

        if let Some((name, source, amount)) = SCROLLS.iter().copied().find(|(n, _, _)| *n == name) {
            assert!(
                pressed.is_none(),
                "scrolls have no press or release: {part}"
            );
            ops.push(Op::Scroll {
                name,
                source,
                amount,
            });
            continue;
        }

        if let Some((name, code)) = MOUSE_BUTTONS.iter().copied().find(|(n, _)| *n == name) {
            let state = match pressed {
                Some(true) => wl_pointer::ButtonState::Pressed,
                Some(false) => wl_pointer::ButtonState::Released,
                None => panic!("a mouse button needs a + or - prefix: {part}"),
            };
            ops.push(Op::MouseButton { name, code, state });
            continue;
        }

        let Some(key) = keymap.key_by_name(name) else {
            panic!("unknown key {name}");
        };

        let op = match pressed {
            Some(true) => Op::Press(key),
            Some(false) => Op::Release(key),
            None => panic!("a key needs a + or - prefix: {part}"),
        };

        ops.push(op);
    }
    ops
}

fn set_up(config: &str) -> (Fixture, ClientId, WlSurface) {
    let mut config = Config::parse_mem(config).unwrap();

    for bind in &mut config.binds.0 {
        let actions = match &mut bind.action {
            BoundAction::Press(press) => [Some(press), None],
            BoundAction::Release(release) => [None, Some(release)],
            BoundAction::Both { press, release } => [Some(press), Some(release)],
        };
        for action in actions.into_iter().flatten() {
            // knuffel doesn't understand #[cfg(test)]...
            if !matches!(action, Action::Screenshot(_, _, _)) {
                *action = Action::TestAction;
            }
        }
    }

    let mut f = Fixture::with_config(config);
    f.add_output(1, (1920, 1080));

    let id = f.add_client();
    let window = f.client(id).create_window();
    let surface = window.surface.clone();
    window.commit();
    f.roundtrip(id);

    let window = f.client(id).window(&surface);
    window.attach_new_buffer();
    window.ack_last_and_commit();
    f.roundtrip(id);

    let _ = f.client(id).state.recent_keyboard_events(&surface);

    (f, id, surface)
}

fn run_f(f: &mut Fixture, id: ClientId, surface: &WlSurface, input: &str) -> String {
    let state = f.niri_state();
    let keyboard = state.niri.seat.get_keyboard().unwrap();
    let ops = keyboard.with_xkb_state(state, |xkb| {
        let xkb = xkb.xkb().lock().unwrap();
        let keymap = unsafe { xkb.keymap() };
        parse(keymap, input)
    });

    let mut rv = String::new();
    for event in f.client(id).state.recent_hotkey_events() {
        let _ = writeln!(&mut rv, "    hotkey {event}");
    }
    for event in f.client(id).state.recent_keyboard_events(surface) {
        let _ = writeln!(&mut rv, "    surface {event}");
    }

    for op in ops {
        let prev = f.niri().test_action_count;

        match op {
            Op::Press(code) | Op::Release(code) => {
                let key_state = match op {
                    Op::Press(_) => KeyState::Pressed,
                    Op::Release(_) => KeyState::Released,
                    _ => unreachable!(),
                };

                let state = f.niri_state();
                let keyboard = state.niri.seat.get_keyboard().unwrap();
                keyboard.with_xkb_state(state, |xkb| {
                    let xkb = xkb.xkb().lock().unwrap();
                    let xkb_state = unsafe { xkb.state() };
                    let keymap = xkb_state.get_keymap();

                    let c = match key_state {
                        KeyState::Pressed => "+",
                        KeyState::Released => "-",
                    };

                    let name = keymap.key_get_name(code).unwrap_or("None");
                    let keysym = xkb_state.key_get_one_sym(code);

                    let _ = writeln!(&mut rv, "{c}{name} {:>3} {keysym:?}", code.raw());
                });

                let state = f.niri_state();
                state.process_input_event(InputEvent::<TestInputBackend>::Keyboard {
                    event: TestKeyboardKeyEvent {
                        time: InputTime::from_micros(0),
                        code,
                        state: key_state,
                        count: 1, // niri doesn't use this
                    },
                });
            }
            Op::MouseButton {
                name,
                code,
                state: button_state,
            } => {
                let c = match button_state {
                    wl_pointer::ButtonState::Pressed => "+",
                    wl_pointer::ButtonState::Released => "-",
                    _ => unreachable!(),
                };
                let _ = writeln!(&mut rv, "{c}{name}");

                let pointer = f.client(id).state.virtual_pointer();
                pointer.button(0, code, button_state);
                pointer.frame();
            }
            Op::Scroll {
                name,
                source,
                amount,
            } => {
                let _ = writeln!(&mut rv, "{name}");

                let pointer = f.client(id).state.virtual_pointer();
                pointer.axis_source(source);
                pointer.axis(0, wl_pointer::Axis::VerticalScroll, amount);
                pointer.frame();
            }
        }

        f.roundtrip(id);

        let diff = f.niri().test_action_count - prev;
        for _ in 0..diff {
            let _ = writeln!(&mut rv, "    niri test-action");
        }

        for event in f.client(id).state.recent_hotkey_events() {
            let _ = writeln!(&mut rv, "    hotkey {event}");
        }

        for event in f.client(id).state.recent_keyboard_events(surface) {
            let _ = writeln!(&mut rv, "    surface {event}");
        }
    }

    rv
}

fn run(config: &str, input: &str) -> String {
    let (mut f, id, surface) = set_up(config);
    run_f(&mut f, id, &surface, input)
}

#[test]
fn combos() {
    let c = "
    binds {
        Mod+Ctrl+Q { close-window; }
        Mod+Ctrl+W { close-window; }
    }
    ";

    // Action press/release.
    assert_snapshot!(
        run(c, "+LWIN +LCTL +LatQ -LatQ -LCTL -LWIN"),
        @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=68, latched=0, locked=0, group=0
    +AD01  24 XK_q
        niri test-action
    -AD01  24 XK_q
    -LCTL  37 XK_Control_L
        surface key released: 29
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    "
    );

    // Two actions interleaved.
    assert_snapshot!(
        run(c, "+LWIN +LCTL +LatQ +LatW -LatQ -LatW -LCTL -LWIN"),
        @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=68, latched=0, locked=0, group=0
    +AD01  24 XK_q
        niri test-action
    +AD02  25 XK_w
        niri test-action
    -AD01  24 XK_q
    -AD02  25 XK_w
    -LCTL  37 XK_Control_L
        surface key released: 29
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    "
    );

    // Extra Alt = no action.
    assert_snapshot!(
        run(c, "+LWIN +LCTL +LALT +LatQ -LALT -LatQ -LCTL -LWIN"),
        @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=68, latched=0, locked=0, group=0
    +LALT  64 XK_Alt_L
        surface key pressed: 56
        surface modifiers: depressed=76, latched=0, locked=0, group=0
    +AD01  24 XK_q
        surface key pressed: 16
    -LALT  64 XK_Alt_L
        surface key released: 56
        surface modifiers: depressed=68, latched=0, locked=0, group=0
    -AD01  24 XK_q
        surface key released: 16
    -LCTL  37 XK_Control_L
        surface key released: 29
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    "
    );

    // Key that doesn't correspond to any bind.
    assert_snapshot!(
        run(c, "+LWIN +LCTL +LatA -LatA -LCTL -LWIN"),
        @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=68, latched=0, locked=0, group=0
    +AC01  38 XK_a
        surface key pressed: 30
    -AC01  38 XK_a
        surface key released: 30
    -LCTL  37 XK_Control_L
        surface key released: 29
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    "
    );

    // Press action, press arbitrary, release action, release arbitrary.
    assert_snapshot!(
        run(c, "+LWIN +LCTL +LatQ +LatA -LatQ -LatA -LCTL -LWIN"),
        @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=68, latched=0, locked=0, group=0
    +AD01  24 XK_q
        niri test-action
    +AC01  38 XK_a
        surface key pressed: 30
    -AD01  24 XK_q
    -AC01  38 XK_a
        surface key released: 30
    -LCTL  37 XK_Control_L
        surface key released: 29
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    "
    );

    // Press arbitrary, press action, release arbitrary, release action.
    assert_snapshot!(
        run(c, "+LWIN +LCTL +LatA +LatQ -LatA -LatQ -LCTL -LWIN"),
        @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=68, latched=0, locked=0, group=0
    +AC01  38 XK_a
        surface key pressed: 30
    +AD01  24 XK_q
        niri test-action
    -AC01  38 XK_a
        surface key released: 30
    -AD01  24 XK_q
    -LCTL  37 XK_Control_L
        surface key released: 29
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    "
    );

    // Trigger action then release mods.
    assert_snapshot!(
        run(c, "+LWIN +LCTL +LatQ -LCTL -LWIN -LatQ"),
        @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=68, latched=0, locked=0, group=0
    +AD01  24 XK_q
        niri test-action
    -LCTL  37 XK_Control_L
        surface key released: 29
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    -AD01  24 XK_q
    "
    );

    // Modifiers after trigger key don't trigger the action.
    assert_snapshot!(
        run(c, "+LWIN +LatQ +LCTL -LCTL -LatQ -LWIN"),
        @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +AD01  24 XK_q
        surface key pressed: 16
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=68, latched=0, locked=0, group=0
    -LCTL  37 XK_Control_L
        surface key released: 29
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -AD01  24 XK_q
        surface key released: 16
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    "
    );
}

#[test]
fn inhibiting() {
    let config = "
    binds {
        Q { close-window; }
        U allow-inhibiting=false { close-window; }
    }
    ";

    let (mut f, id, surface) = set_up(config);

    let inhibitor = f.client(id).state.inhibit_shortcuts(&surface);
    f.roundtrip(id);

    // While inhibiting, we don't intercept the shortcut.
    assert_snapshot!(
        run_f(&mut f, id, &surface, "+LatQ -LatQ"),
        @"
    +AD01  24 XK_q
        surface key pressed: 16
    -AD01  24 XK_q
        surface key released: 16
    "
    );

    // allow-inhibiting=false still triggers.
    assert_snapshot!(
        run_f(&mut f, id, &surface, "+LatU -LatU"),
        @"
    +AD07  30 XK_u
        niri test-action
    -AD07  30 XK_u
    "
    );

    // Toggle it off after pressing the shortcut.
    assert_snapshot!(
        run_f(&mut f, id, &surface, "+LatQ"),
        @"
    +AD01  24 XK_q
        surface key pressed: 16
    "
    );

    inhibitor.destroy();
    f.roundtrip(id);

    // The surface must get key release since it got the key press.
    assert_snapshot!(
        run_f(&mut f, id, &surface, "-LatQ"),
        @"
    -AD01  24 XK_q
        surface key released: 16
    "
    );

    // Toggle it on after pressing the shortcut.
    assert_snapshot!(
        run_f(&mut f, id, &surface, "+LatQ"),
        @"
    +AD01  24 XK_q
        niri test-action
    "
    );

    let _inhibitor = f.client(id).state.inhibit_shortcuts(&surface);
    f.roundtrip(id);

    // The surface must not get key release since there was no key press.
    assert_snapshot!(
        run_f(&mut f, id, &surface, "-LatQ"),
        @"-AD01  24 XK_q"
    );
}

#[test]
fn layouts() {
    let c = r#"
    input {
        keyboard {
            xkb {
                layout "us,ru"
                options "grp:lalt_toggle"
            }
        }
    }

    binds {
        Q { close-window; }
        Shift+Slash { close-window; }
        Cyrillic_ya { close-window; }
        Shift+Cyrillic_che { close-window; }
        Shift+Cyrillic_ES { close-window; }
    }
    "#;

    // On a cyrillic layout (ru), an ascii bind is searched in the ascii layout (us).
    assert_snapshot!(
        run(c, "+LALT -LALT +LatQ -LatQ"),
        @"
    +LALT  64 XK_ISO_Next_Group
        surface key pressed: 56
        surface modifiers: depressed=0, latched=0, locked=0, group=1
    -LALT  64 XK_ISO_Next_Group
        surface key released: 56
    +AD01  24 XK_Cyrillic_shorti
        niri test-action
    -AD01  24 XK_Cyrillic_shorti
    "
    );

    // The slash key has . , in ru, and pressing those shouldn't search another layout.
    assert_snapshot!(
        run(
            c,
            "
            +LFSH +AB10 -AB10 -LFSH \
            +LALT -LALT \
            +LFSH +AB10 -AB10 -LFSH
            "
        ),
        @"
    +LFSH  50 XK_Shift_L
        surface key pressed: 42
        surface modifiers: depressed=1, latched=0, locked=0, group=0
    +AB10  61 XK_question
        niri test-action
    -AB10  61 XK_question
    -LFSH  50 XK_Shift_L
        surface key released: 42
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    +LALT  64 XK_ISO_Next_Group
        surface key pressed: 56
        surface modifiers: depressed=0, latched=0, locked=0, group=1
    -LALT  64 XK_ISO_Next_Group
        surface key released: 56
    +LFSH  50 XK_Shift_L
        surface key pressed: 42
        surface modifiers: depressed=1, latched=0, locked=0, group=1
    +AB10  61 XK_comma
        surface key pressed: 53
    -AB10  61 XK_comma
        surface key released: 53
    -LFSH  50 XK_Shift_L
        surface key released: 42
        surface modifiers: depressed=0, latched=0, locked=0, group=1
    "
    );

    // In ru, / is on the \ / key (so, Shift + \). So, Shift + \ inputs / and triggers
    // the Shift + / bind.
    assert_snapshot!(
        run(c, "+LALT -LALT +LFSH +BKSL -BKSL -LFSH"),
        @"
    +LALT  64 XK_ISO_Next_Group
        surface key pressed: 56
        surface modifiers: depressed=0, latched=0, locked=0, group=1
    -LALT  64 XK_ISO_Next_Group
        surface key released: 56
    +LFSH  50 XK_Shift_L
        surface key pressed: 42
        surface modifiers: depressed=1, latched=0, locked=0, group=1
    +BKSL  51 XK_slash
        niri test-action
    -BKSL  51 XK_slash
    -LFSH  50 XK_Shift_L
        surface key released: 42
        surface modifiers: depressed=0, latched=0, locked=0, group=1
    "
    );

    // Я should trigger the Cyrillic_ya bind. (Nobody binds keys like this in Russia,
    // but people do in other countries with their non-ASCII characters.)
    assert_snapshot!(
        run(c, "+LALT -LALT +LatZ -LatZ"),
        @"
    +LALT  64 XK_ISO_Next_Group
        surface key pressed: 56
        surface modifiers: depressed=0, latched=0, locked=0, group=1
    -LALT  64 XK_ISO_Next_Group
        surface key released: 56
    +AB01  52 XK_Cyrillic_ya
        niri test-action
    -AB01  52 XK_Cyrillic_ya
    "
    );

    // Non-ASCII binds should also be case-insensitive where reasonable, just like ASCII ones. Or,
    // more accurately, the trigger key for a Modifier+key bind should be Modifier-insensitive.
    assert_snapshot!(
        run(c, "+LALT -LALT +LFSH +LatX -LatX -LFSH"),
        @"
    +LALT  64 XK_ISO_Next_Group
        surface key pressed: 56
        surface modifiers: depressed=0, latched=0, locked=0, group=1
    -LALT  64 XK_ISO_Next_Group
        surface key released: 56
    +LFSH  50 XK_Shift_L
        surface key pressed: 42
        surface modifiers: depressed=1, latched=0, locked=0, group=1
    +AB02  53 XK_Cyrillic_CHE
        niri test-action
    -AB02  53 XK_Cyrillic_CHE
    -LFSH  50 XK_Shift_L
        surface key released: 42
        surface modifiers: depressed=0, latched=0, locked=0, group=1
    "
    );
    assert_snapshot!(
        run(c, "+LALT -LALT +LFSH +LatC -LatC -LFSH"),
        @"
    +LALT  64 XK_ISO_Next_Group
        surface key pressed: 56
        surface modifiers: depressed=0, latched=0, locked=0, group=1
    -LALT  64 XK_ISO_Next_Group
        surface key released: 56
    +LFSH  50 XK_Shift_L
        surface key pressed: 42
        surface modifiers: depressed=1, latched=0, locked=0, group=1
    +AB03  54 XK_Cyrillic_ES
        niri test-action
    -AB03  54 XK_Cyrillic_ES
    -LFSH  50 XK_Shift_L
        surface key released: 42
        surface modifiers: depressed=0, latched=0, locked=0, group=1
    "
    );

    // ASCII binds on Russian should search the configured ASCII layout, not QWERTY.
    // LatR corresponds to P on colemak_dh_ortho.
    let c = r#"
    input {
        keyboard {
            xkb {
                layout "us,ru"
                variant "colemak_dh_ortho,"
                options "grp:lalt_toggle"
            }
        }
    }

    binds {
        P { close-window; }
    }
    "#;
    assert_snapshot!(run(c, "+LALT -LALT +LatR -LatR"),
    @"
    +LALT  64 XK_ISO_Next_Group
        surface key pressed: 56
        surface modifiers: depressed=0, latched=0, locked=0, group=1
    -LALT  64 XK_ISO_Next_Group
        surface key released: 56
    +AD04  27 XK_Cyrillic_ka
        niri test-action
    -AD04  27 XK_Cyrillic_ka
    ");

    // ASCII fallback should find the first configured ASCII layout.
    let c = r#"
    input {
        keyboard {
            xkb {
                layout "ru,us,us"
                variant ",colemak_dh_ortho,"
                options "grp:lalt_toggle"
            }
        }
    }

    binds {
        P { close-window; }
    }
    "#;
    // Input in ru (should fall back to us-colemak),
    // then input in us-colemak (no fallback, works),
    // then input in us-qwerty (no fallback, no bind).
    assert_snapshot!(run(c, "+LatR -LatR +LALT -LALT +LatR -LatR +LALT -LALT +LatR -LatR"),
    @"
    +AD04  27 XK_Cyrillic_ka
        niri test-action
    -AD04  27 XK_Cyrillic_ka
    +LALT  64 XK_ISO_Next_Group
        surface key pressed: 56
        surface modifiers: depressed=0, latched=0, locked=0, group=1
    -LALT  64 XK_ISO_Next_Group
        surface key released: 56
    +AD04  27 XK_p
        niri test-action
    -AD04  27 XK_p
    +LALT  64 XK_ISO_Next_Group
        surface key pressed: 56
        surface modifiers: depressed=0, latched=0, locked=0, group=2
    -LALT  64 XK_ISO_Next_Group
        surface key released: 56
    +AD04  27 XK_r
        surface key pressed: 19
    -AD04  27 XK_r
        surface key released: 19
    ");

    // ASCII fallback should include non-alphabetic characters so more binds keep working on us,ru.
    let c = r#"
    input {
        keyboard {
            xkb {
                layout "ru,us"
            }
        }
    }

    binds {
        Comma { close-window; }
        BracketLeft { close-window; }
    }
    "#;
    assert_snapshot!(run(c, "+AD11 -AD11 +AB08 -AB08"),
    @"
    +AD11  34 XK_Cyrillic_ha
        niri test-action
    -AD11  34 XK_Cyrillic_ha
    +AB08  59 XK_Cyrillic_be
        niri test-action
    -AB08  59 XK_Cyrillic_be
    ");

    // Non-alphabetic ASCII characters shouldn't fallback to other layouts to avoid surprises.
    // Q is ' on US Dvorak.
    let c = r#"
    input {
        keyboard {
            xkb {
                layout "us,us"
                variant "dvorak,"
                options "grp:lalt_toggle"
            }
        }
    }

    binds {
        Q { close-window; }
    }
    "#;
    assert_snapshot!(run(c, "+LatQ -LatQ +LALT +LALT +LatQ -LatQ"),
    @"
    +AD01  24 XK_apostrophe
        surface key pressed: 16
    -AD01  24 XK_apostrophe
        surface key released: 16
    +LALT  64 XK_ISO_Next_Group
        surface key pressed: 56
        surface modifiers: depressed=0, latched=0, locked=0, group=1
    +LALT  64 XK_ISO_Next_Group
    +AD01  24 XK_q
        niri test-action
    -AD01  24 XK_q
    ");

    // ASCII fallback shouldn't depend on holding modifiers like Shift so that binds with these
    // modifiers can reliably be fallen back to.
    //
    // On il, the ; : key is hebrew_finalpe :, meaning that ; is not ASCII but Shift+; is.
    // We don't want the fallback to differ in this case.
    let c = r#"
    input {
        keyboard {
            xkb {
                layout "il,us"
            }
        }
    }

    binds {
        Semicolon { close-window; }
        Shift+Semicolon { close-window; }
    }
    "#;
    assert_snapshot!(run(c, "+AC10 -AC10 +LFSH +AC10 -AC10"),
    @"
    +AC10  47 XK_hebrew_finalpe
        niri test-action
    -AC10  47 XK_hebrew_finalpe
    +LFSH  50 XK_Shift_L
        surface key pressed: 42
        surface modifiers: depressed=1, latched=0, locked=0, group=0
    +AC10  47 XK_colon
        niri test-action
    -AC10  47 XK_colon
    ");

    // ASCII fallback should work on dead keys too.
    //
    // Greek has a dead key on ;.
    let c = r#"
    input {
        keyboard {
            xkb {
                layout "gr,us"
            }
        }
    }

    binds {
        Semicolon { close-window; }
    }
    "#;
    assert_snapshot!(run(c, "+AC10 -AC10"),
    @"
    +AC10  47 XK_dead_acute
        niri test-action
    -AC10  47 XK_dead_acute
    ");

    // US '?' needs Shift, whether or not the bind includes it.
    let c = r#"
    input {
        keyboard {
            xkb {
                layout "us"
            }
        }
    }

    binds {
        Ctrl+question { close-window; }
        Super+Shift+question { close-window; }
    }
    "#;
    assert_snapshot!(run(c, "+LCTL +AB10 -AB10 +LFSH +AB10 -AB10"),
    @"
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=4, latched=0, locked=0, group=0
    +AB10  61 XK_slash
        surface key pressed: 53
    -AB10  61 XK_slash
        surface key released: 53
    +LFSH  50 XK_Shift_L
        surface key pressed: 42
        surface modifiers: depressed=5, latched=0, locked=0, group=0
    +AB10  61 XK_question
        niri test-action
    -AB10  61 XK_question
    ");
    assert_snapshot!(run(c, "+LWIN +LFSH +AB10 -AB10"),
    @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +LFSH  50 XK_Shift_L
        surface key pressed: 42
        surface modifiers: depressed=65, latched=0, locked=0, group=0
    +AB10  61 XK_question
        niri test-action
    -AB10  61 XK_question
    ");

    // Keep explicit Mod5 binds working on BÉPO.
    let c = r#"
    input {
        keyboard {
            xkb {
                layout "fr"
                variant "bepo"
            }
        }
    }

    binds {
        Super+Mod5+guillemotleft { close-window; }
        Ctrl+Mod5+less { close-window; }
    }
    "#;
    assert_snapshot!(run(c, "+LWIN +RALT +AE02"),
    @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +RALT 108 XK_ISO_Level3_Shift
        surface key pressed: 100
        surface modifiers: depressed=192, latched=0, locked=0, group=0
    +AE02  11 XK_less
        niri test-action
    ");
    assert_snapshot!(run(c, "+LCTL +RALT +AE02"),
    @"
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=4, latched=0, locked=0, group=0
    +RALT 108 XK_ISO_Level3_Shift
        surface key pressed: 100
        surface modifiers: depressed=132, latched=0, locked=0, group=0
    +AE02  11 XK_less
        niri test-action
    ");
}

#[test]
fn release_binds() {
    let c = "
    binds {
        Mod {
            release { toggle-overview; }
        }
        Mod+Q {
            release { close-window; }
        }
        Mod+U { center-column; }
        Ctrl+Alt_L {
            release { switch-layout \"next\"; }
        }
        Ctrl+Alt+U { close-window; }
    }
    ";

    // Releasing Mod by itself runs its release action.
    assert_snapshot!(run(c, "+LWIN -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        niri test-action
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // Pressing another key in between cancels a modifier-only release bind.
    assert_snapshot!(run(c, "+LWIN +LatA -LatA -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +AC01  38 XK_a
        surface key pressed: 30
    -AC01  38 XK_a
        surface key released: 30
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // Pressing a key that triggers its own bind cancels the pending release bind.
    assert_snapshot!(run(c, "+LWIN +LatU -LatU -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +AD07  30 XK_u
        niri test-action
    -AD07  30 XK_u
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // A key that was already held when the bind was pressed doesn't cancel it: only input in
    // between does.
    assert_snapshot!(run(c, "+LatA +LWIN -LatA -LWIN"), @"
    +AC01  38 XK_a
        surface key pressed: 30
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -AC01  38 XK_a
        surface key released: 30
    -LWIN 133 XK_Super_L
        niri test-action
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // A release-only bind on a regular key.
    assert_snapshot!(run(c, "+LWIN +LatQ -LatQ -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +AD01  24 XK_q
        surface key pressed: 16
    -AD01  24 XK_q
        niri test-action
        surface key released: 16
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // The release action runs even if the modifiers are released before the trigger key.
    assert_snapshot!(run(c, "+LWIN +LatQ -LWIN -LatQ"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +AD01  24 XK_q
        surface key pressed: 16
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    -AD01  24 XK_q
        niri test-action
        surface key released: 16
    ");

    // Another key in between cancels it, no matter the trigger.
    assert_snapshot!(run(c, "+LWIN +LatQ +LatA -LatA -LWIN -LatQ"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +AD01  24 XK_q
        surface key pressed: 16
    +AC01  38 XK_a
        surface key pressed: 30
    -AC01  38 XK_a
        surface key released: 30
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    -AD01  24 XK_q
        surface key released: 16
    ");

    // Ctrl+Alt_L is a modifier-only bind: its whole key consists of modifiers, so releasing the
    // combo on its own runs its release action.
    assert_snapshot!(run(c, "+LCTL +LALT -LALT -LCTL"), @"
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=4, latched=0, locked=0, group=0
    +LALT  64 XK_Alt_L
        surface key pressed: 56
        surface modifiers: depressed=12, latched=0, locked=0, group=0
    -LALT  64 XK_Alt_L
        niri test-action
        surface key released: 56
        surface modifiers: depressed=4, latched=0, locked=0, group=0
    -LCTL  37 XK_Control_L
        surface key released: 29
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // Pressing another key in between cancels it, so using Ctrl+Alt+A as an app shortcut does not
    // additionally switch the layout.
    assert_snapshot!(run(c, "+LCTL +LALT +LatA -LatA -LALT -LCTL"), @"
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=4, latched=0, locked=0, group=0
    +LALT  64 XK_Alt_L
        surface key pressed: 56
        surface modifiers: depressed=12, latched=0, locked=0, group=0
    +AC01  38 XK_a
        surface key pressed: 30
    -AC01  38 XK_a
        surface key released: 30
    -LALT  64 XK_Alt_L
        surface key released: 56
        surface modifiers: depressed=4, latched=0, locked=0, group=0
    -LCTL  37 XK_Control_L
        surface key released: 29
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // Pressing a key that triggers its own bind cancels the Ctrl+Alt_L release bind.
    assert_snapshot!(run(c, "+LCTL +LALT +LatU -LatU -LALT -LCTL"), @"
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=4, latched=0, locked=0, group=0
    +LALT  64 XK_Alt_L
        surface key pressed: 56
        surface modifiers: depressed=12, latched=0, locked=0, group=0
    +AD07  30 XK_u
        niri test-action
    -AD07  30 XK_u
    -LALT  64 XK_Alt_L
        surface key released: 56
        surface modifiers: depressed=4, latched=0, locked=0, group=0
    -LCTL  37 XK_Control_L
        surface key released: 29
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

#[test]
fn press_and_release_binds() {
    let c = "
    binds {
        Mod+Q {
            press { close-window; }
            release { center-column; }
        }
    }
    ";

    // Both actions run, and the key never reaches the surface.
    assert_snapshot!(run(c, "+LWIN +LatQ -LatQ -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +AD01  24 XK_q
        niri test-action
    -AD01  24 XK_q
        niri test-action
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // The release action runs even if the modifiers are released first.
    assert_snapshot!(run(c, "+LWIN +LatQ -LWIN -LatQ"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +AD01  24 XK_q
        niri test-action
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    -AD01  24 XK_q
        niri test-action
    ");

    // Extra modifiers held at release don't stop the release action either.
    assert_snapshot!(run(c, "+LWIN +LatQ +LCTL +LFSH -LatQ -LFSH -LCTL -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +AD01  24 XK_q
        niri test-action
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=68, latched=0, locked=0, group=0
    +LFSH  50 XK_Shift_L
        surface key pressed: 42
        surface modifiers: depressed=69, latched=0, locked=0, group=0
    -AD01  24 XK_Q
        niri test-action
    -LFSH  50 XK_Shift_L
        surface key released: 42
        surface modifiers: depressed=68, latched=0, locked=0, group=0
    -LCTL  37 XK_Control_L
        surface key released: 29
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // Push-to-talk: other input in between doesn't cancel the release action.
    assert_snapshot!(run(c, "+LWIN +LatQ +LatA -LatA -LatQ -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +AD01  24 XK_q
        niri test-action
    +AC01  38 XK_a
        surface key pressed: 30
    -AC01  38 XK_a
        surface key released: 30
    -AD01  24 XK_q
        niri test-action
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // Pressing the key without the mod key held doesn't run either action.
    assert_snapshot!(run(c, "+LatQ +LWIN -LatQ -LWIN"), @"
    +AD01  24 XK_q
        surface key pressed: 16
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -AD01  24 XK_q
        surface key released: 16
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

#[test]
fn generic_modifier_press_release() {
    let c = "
    binds {
        Super+Shift {
            press { close-window; }
            release { center-column; }
        }

        Ctrl+Shift {
            release { close-window; }
        }
    }
    ";

    // Press Super and then two Shifts.
    assert_snapshot!(run(c, "+LWIN +LFSH +RTSH -RTSH -LFSH -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +LFSH  50 XK_Shift_L
        niri test-action
        surface modifiers: depressed=65, latched=0, locked=0, group=0
    +RTSH  62 XK_Shift_R
        niri test-action
    -RTSH  62 XK_Shift_R
        niri test-action
    -LFSH  50 XK_Shift_L
        niri test-action
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // Other release order.
    assert_snapshot!(run(c, "+LWIN +LFSH +RTSH -LFSH -RTSH -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +LFSH  50 XK_Shift_L
        niri test-action
        surface modifiers: depressed=65, latched=0, locked=0, group=0
    +RTSH  62 XK_Shift_R
        niri test-action
    -LFSH  50 XK_Shift_L
        niri test-action
    -RTSH  62 XK_Shift_R
        niri test-action
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // Same but release-only.
    assert_snapshot!(run(c, "+LCTL +LFSH +RTSH -RTSH -LFSH -LCTL"), @"
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=4, latched=0, locked=0, group=0
    +LFSH  50 XK_Shift_L
        surface key pressed: 42
        surface modifiers: depressed=5, latched=0, locked=0, group=0
    +RTSH  62 XK_Shift_R
        surface key pressed: 54
    -RTSH  62 XK_Shift_R
        niri test-action
        surface key released: 54
    -LFSH  50 XK_Shift_L
        surface key released: 42
        surface modifiers: depressed=4, latched=0, locked=0, group=0
    -LCTL  37 XK_Control_L
        surface key released: 29
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // Other release order (release-only).
    assert_snapshot!(run(c, "+LCTL +LFSH +RTSH -LFSH -RTSH -LCTL"), @"
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=4, latched=0, locked=0, group=0
    +LFSH  50 XK_Shift_L
        surface key pressed: 42
        surface modifiers: depressed=5, latched=0, locked=0, group=0
    +RTSH  62 XK_Shift_R
        surface key pressed: 54
    -LFSH  50 XK_Shift_L
        surface key released: 42
    -RTSH  62 XK_Shift_R
        niri test-action
        surface key released: 54
        surface modifiers: depressed=4, latched=0, locked=0, group=0
    -LCTL  37 XK_Control_L
        surface key released: 29
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // Now, Shift first.
    assert_snapshot!(run(c, "+LFSH +LWIN -LWIN -LFSH"), @"
    +LFSH  50 XK_Shift_L
        surface key pressed: 42
        surface modifiers: depressed=1, latched=0, locked=0, group=0
    +LWIN 133 XK_Super_L
        niri test-action
        surface modifiers: depressed=65, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        niri test-action
        surface modifiers: depressed=1, latched=0, locked=0, group=0
    -LFSH  50 XK_Shift_L
        surface key released: 42
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // Two Supers.
    assert_snapshot!(run(c, "+LFSH +LWIN +RWIN -RWIN -LWIN -LFSH"), @"
    +LFSH  50 XK_Shift_L
        surface key pressed: 42
        surface modifiers: depressed=1, latched=0, locked=0, group=0
    +LWIN 133 XK_Super_L
        niri test-action
        surface modifiers: depressed=65, latched=0, locked=0, group=0
    +RWIN 134 XK_Super_R
        niri test-action
    -RWIN 134 XK_Super_R
        niri test-action
    -LWIN 133 XK_Super_L
        niri test-action
        surface modifiers: depressed=1, latched=0, locked=0, group=0
    -LFSH  50 XK_Shift_L
        surface key released: 42
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // Unrelated modifier in the middle.
    assert_snapshot!(run(c, "+LWIN +LCTL +LFSH -LCTL -LFSH -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=68, latched=0, locked=0, group=0
    +LFSH  50 XK_Shift_L
        surface key pressed: 42
        surface modifiers: depressed=69, latched=0, locked=0, group=0
    -LCTL  37 XK_Control_L
        surface key released: 29
        surface modifiers: depressed=65, latched=0, locked=0, group=0
    -LFSH  50 XK_Shift_L
        surface key released: 42
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // Regressions.
    let c = "
    binds {
        Shift+Mod { close-window; }
        Ctrl+Super { close-window; }
    }
    ";

    assert_snapshot!(run(c, "+LFSH -LFSH"), @"
    +LFSH  50 XK_Shift_L
        surface key pressed: 42
        surface modifiers: depressed=1, latched=0, locked=0, group=0
    -LFSH  50 XK_Shift_L
        surface key released: 42
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    assert_snapshot!(run(c, "+LFSH +LWIN -LWIN -LFSH"), @"
    +LFSH  50 XK_Shift_L
        surface key pressed: 42
        surface modifiers: depressed=1, latched=0, locked=0, group=0
    +LWIN 133 XK_Super_L
        niri test-action
        surface modifiers: depressed=65, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        surface modifiers: depressed=1, latched=0, locked=0, group=0
    -LFSH  50 XK_Shift_L
        surface key released: 42
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    assert_snapshot!(run(c, "+LCTL -LCTL"), @"
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=4, latched=0, locked=0, group=0
    -LCTL  37 XK_Control_L
        surface key released: 29
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    assert_snapshot!(run(c, "+LCTL +LWIN -LWIN -LCTL"), @"
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=4, latched=0, locked=0, group=0
    +LWIN 133 XK_Super_L
        niri test-action
        surface modifiers: depressed=68, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        surface modifiers: depressed=4, latched=0, locked=0, group=0
    -LCTL  37 XK_Control_L
        surface key released: 29
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

#[test]
fn pass_through() {
    // A normal press-only bind runs its action and forwards the key.
    let c = "
    binds {
        Mod+Q pass-through=true { close-window; }
    }
    ";

    assert_snapshot!(run(c, "+LWIN +LatQ -LatQ -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +AD01  24 XK_q
        niri test-action
        surface key pressed: 16
    -AD01  24 XK_q
        surface key released: 16
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // A modifier-only press-and-release bind runs both actions and forwards the key.
    let c = "
    binds {
        Mod pass-through=true {
            press { close-window; }
            release { center-column; }
        }
    }
    ";

    assert_snapshot!(run(c, "+LWIN -LWIN"), @"
    +LWIN 133 XK_Super_L
        niri test-action
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        niri test-action
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // A bind on cooldown does not run its action, but still forwards the key.
    let c = "
    binds {
        Mod+Q pass-through=true cooldown-ms=1000 { close-window; }
    }
    ";

    assert_snapshot!(run(c, "+LWIN +LatQ -LatQ +LatQ -LatQ -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +AD01  24 XK_q
        niri test-action
        surface key pressed: 16
    -AD01  24 XK_q
        surface key released: 16
    +AD01  24 XK_q
        surface key pressed: 16
    -AD01  24 XK_q
        surface key released: 16
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

#[test]
fn mod_key_press_and_release_bind() {
    let c = "
    binds {
        Mod {
            press { close-window; }
            release { center-column; }
        }
    }
    ";

    // Both actions run, and the window doesn't see the key press or release themselves, only the
    // modifier state.
    assert_snapshot!(run(c, "+LWIN -LWIN"), @"
    +LWIN 133 XK_Super_L
        niri test-action
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        niri test-action
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // Other input in between doesn't cancel the release action.
    assert_snapshot!(run(c, "+LWIN +LatA -LatA -LWIN"), @"
    +LWIN 133 XK_Super_L
        niri test-action
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +AC01  38 XK_a
        surface key pressed: 30
    -AC01  38 XK_a
        surface key released: 30
    -LWIN 133 XK_Super_L
        niri test-action
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

#[test]
fn mod_key_press_and_release_bind_focus_change() {
    let c = "
    binds {
        Mod {
            press { close-window; }
            release { center-column; }
        }
    }
    ";

    let (mut f, id, surface) = set_up(c);

    // Hold mod: the press action runs, and the window sees the modifier state.
    run_f(&mut f, id, &surface, "+LWIN");

    // A new window takes the keyboard focus while mod is held.
    let window = f.client(id).create_window();
    let surface2 = window.surface.clone();
    window.commit();
    f.roundtrip(id);
    let window = f.client(id).window(&surface2);
    window.attach_new_buffer();
    window.ack_last_and_commit();
    f.roundtrip(id);

    // The new window doesn't see the key press or release, but the focus change and the
    // intercepted release still update its modifier state, so it doesn't get stuck with mod held.
    assert_snapshot!(run_f(&mut f, id, &surface2, "-LWIN +LatA -LatA"), @"
        surface enter: []
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        niri test-action
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    +AC01  38 XK_a
        surface key pressed: 30
    -AC01  38 XK_a
        surface key released: 30
    ");
}

#[test]
fn modifier_key_trigger_binds() {
    let c = "
    binds {
        Mod+Control_L {
            press { close-window; }
            release { center-column; }
        }
        Alt+Control_L { close-window; }
    }
    ";

    // A modifier key used as the trigger is intercepted, so the window doesn't see the key press
    // and release, only the modifier state; both actions run.
    assert_snapshot!(run(c, "+LWIN +LCTL -LCTL -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +LCTL  37 XK_Control_L
        niri test-action
        surface modifiers: depressed=68, latched=0, locked=0, group=0
    -LCTL  37 XK_Control_L
        niri test-action
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // Without the mod key held the bind doesn't match.
    assert_snapshot!(run(c, "+LCTL -LCTL"), @"
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=4, latched=0, locked=0, group=0
    -LCTL  37 XK_Control_L
        surface key released: 29
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // With Alt held instead, the Control_L press is intercepted, and only the press action runs.
    assert_snapshot!(run(c, "+LALT +LCTL -LCTL -LALT"), @"
    +LALT  64 XK_Alt_L
        surface key pressed: 56
        surface modifiers: depressed=8, latched=0, locked=0, group=0
    +LCTL  37 XK_Control_L
        niri test-action
        surface modifiers: depressed=12, latched=0, locked=0, group=0
    -LCTL  37 XK_Control_L
        surface modifiers: depressed=8, latched=0, locked=0, group=0
    -LALT  64 XK_Alt_L
        surface key released: 56
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

#[test]
fn release_bind_on_modifier_key() {
    let c = "
    binds {
        Mod+Control_L {
            release { close-window; }
        }
    }
    ";

    // The press is forwarded so that apps see the modifier, and the release action runs when the
    // modifier is released on its own.
    assert_snapshot!(run(c, "+LWIN +LCTL -LCTL -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=68, latched=0, locked=0, group=0
    -LCTL  37 XK_Control_L
        niri test-action
        surface key released: 29
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // Pressing another key in between cancels the release action.
    assert_snapshot!(run(c, "+LWIN +LCTL +LFSH -LCTL -LFSH -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=68, latched=0, locked=0, group=0
    +LFSH  50 XK_Shift_L
        surface key pressed: 42
        surface modifiers: depressed=69, latched=0, locked=0, group=0
    -LCTL  37 XK_Control_L
        surface key released: 29
        surface modifiers: depressed=65, latched=0, locked=0, group=0
    -LFSH  50 XK_Shift_L
        surface key released: 42
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

#[test]
fn modifier_key_and_keysym_triggers() {
    // `Ctrl` is not the mod key, so it is matched by keysym directly: both Control_L and
    // Control_R trigger it.
    let by_modifier = "
    binds {
        Ctrl {
            release { close-window; }
        }
    }
    ";

    assert_snapshot!(run(by_modifier, "+LCTL -LCTL"), @"
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=4, latched=0, locked=0, group=0
    -LCTL  37 XK_Control_L
        niri test-action
        surface key released: 29
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    assert_snapshot!(run(by_modifier, "+RCTL -RCTL"), @"
    +RCTL 105 XK_Control_R
        surface key pressed: 97
        surface modifiers: depressed=4, latched=0, locked=0, group=0
    -RCTL 105 XK_Control_R
        niri test-action
        surface key released: 97
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // `Control_L` is a specific key instead, so it doesn't trigger on Control_R, which reaches
    // the window instead.
    let by_keysym = "
    binds {
        Control_L {
            release { close-window; }
        }
    }
    ";

    assert_snapshot!(run(by_keysym, "+LCTL -LCTL"), @"
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=4, latched=0, locked=0, group=0
    -LCTL  37 XK_Control_L
        niri test-action
        surface key released: 29
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    assert_snapshot!(run(by_keysym, "+RCTL -RCTL"), @"
    +RCTL 105 XK_Control_R
        surface key pressed: 97
        surface modifiers: depressed=4, latched=0, locked=0, group=0
    -RCTL 105 XK_Control_R
        surface key released: 97
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

#[test]
fn mod_key_trigger_with_own_modifier() {
    // The trigger is the configured mod key, and has Mod at a modifier.
    let bind_by_mod = "
    binds {
        Mod+Super_L { close-window; }
    }
    ";

    assert_snapshot!(run(bind_by_mod, "+LWIN -LWIN"), @"
    +LWIN 133 XK_Super_L
        niri test-action
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    let bind_by_keysym = "
    binds {
        Super_L { close-window; }
    }
    ";

    assert_snapshot!(run(bind_by_keysym, "+LWIN -LWIN"), @"
    +LWIN 133 XK_Super_L
        niri test-action
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    let bind_by_generic = "
    binds {
        Mod+Super { close-window; }
    }
    ";

    assert_snapshot!(run(bind_by_generic, "+LWIN -LWIN"), @"
    +LWIN 133 XK_Super_L
        niri test-action
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

#[test]
fn release_bind_requires_matching_modifiers_on_press() {
    let c = "
    binds {
        Mod+Ctrl+Q {
            release { close-window; }
        }
    }
    ";

    // Pressing Q without the mod key held forwards it and doesn't arm the release action, even if
    // the mod key is held by the time Q is released.
    assert_snapshot!(run(c, "+LCTL +LatQ +LWIN -LatQ -LWIN -LCTL"), @"
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=4, latched=0, locked=0, group=0
    +AD01  24 XK_q
        surface key pressed: 16
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=68, latched=0, locked=0, group=0
    -AD01  24 XK_q
        surface key released: 16
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=4, latched=0, locked=0, group=0
    -LCTL  37 XK_Control_L
        surface key released: 29
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

/// `Mod` and `Mod+Q` release-only binds, used by the inhibitor tests below.
const INHIBITING_BINDS: &str = "
    binds {
        Mod {
            release { toggle-overview; }
        }
        Mod+Q {
            release { close-window; }
        }
    }
";

#[test]
fn inhibiting_release_binds() {
    let (mut f, id, surface) = set_up(INHIBITING_BINDS);
    let _inhibitor = f.client(id).state.inhibit_shortcuts(&surface);
    f.roundtrip(id);

    // While inhibiting, release binds don't run, and the whole key is forwarded to the window.
    assert_snapshot!(run_f(&mut f, id, &surface, "+LWIN +LatQ -LatQ -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +AD01  24 XK_q
        surface key pressed: 16
    -AD01  24 XK_q
        surface key released: 16
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

#[test]
fn release_binds_run_after_the_inhibitor_is_gone() {
    let (mut f, id, surface) = set_up(INHIBITING_BINDS);
    let inhibitor = f.client(id).state.inhibit_shortcuts(&surface);
    f.roundtrip(id);
    inhibitor.destroy();
    f.roundtrip(id);

    assert_snapshot!(run_f(&mut f, id, &surface, "+LWIN +LatQ -LatQ -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +AD01  24 XK_q
        surface key pressed: 16
    -AD01  24 XK_q
        niri test-action
        surface key released: 16
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

#[test]
fn deactivating_the_inhibitor_does_not_arm_a_release_bind_retroactively() {
    let (mut f, id, surface) = set_up(INHIBITING_BINDS);
    let inhibitor = f.client(id).state.inhibit_shortcuts(&surface);
    f.roundtrip(id);

    // The press while inhibiting is forwarded and arms nothing.
    run_f(&mut f, id, &surface, "+LWIN +LatQ");

    inhibitor.destroy();
    f.roundtrip(id);

    // The release is still forwarded, and still runs no action.
    assert_snapshot!(run_f(&mut f, id, &surface, "-LatQ -LWIN"), @"
    -AD01  24 XK_q
        surface key released: 16
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

#[test]
fn activating_the_inhibitor_keeps_an_armed_release_bind() {
    let (mut f, id, surface) = set_up(INHIBITING_BINDS);

    // The press while not inhibiting is intercepted and arms the release action.
    run_f(&mut f, id, &surface, "+LWIN +LatQ");

    let _inhibitor = f.client(id).state.inhibit_shortcuts(&surface);
    f.roundtrip(id);

    // The release stays intercepted, and still runs the armed release action.
    assert_snapshot!(run_f(&mut f, id, &surface, "-LatQ -LWIN"), @"
    -AD01  24 XK_q
        niri test-action
        surface key released: 16
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

#[test]
fn inhibiting_a_modifier_press_still_forwards_it() {
    let (mut f, id, surface) = set_up(INHIBITING_BINDS);
    let _inhibitor = f.client(id).state.inhibit_shortcuts(&surface);
    f.roundtrip(id);

    // A modifier press is forwarded either way; the inhibitor only decides whether it arms the
    // release action, and here it doesn't.
    assert_snapshot!(run_f(&mut f, id, &surface, "+LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    ");
}

#[test]
fn armed_modifier_release_runs_after_the_inhibitor_activates() {
    let (mut f, id, surface) = set_up(INHIBITING_BINDS);

    // The modifier press while not inhibiting arms its release action.
    run_f(&mut f, id, &surface, "+LWIN");

    let _inhibitor = f.client(id).state.inhibit_shortcuts(&surface);
    f.roundtrip(id);

    assert_snapshot!(run_f(&mut f, id, &surface, "-LWIN"), @"
    -LWIN 133 XK_Super_L
        niri test-action
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

#[test]
fn egl_release_action_runs_when_press_opens_screenshot_ui() {
    // Release actions must always run if their press action ran,
    // including if the screenshot UI is opened before the key is released.
    let c = "
    binds {
        Mod+Q {
            press { screenshot; }
            release { close-window; }
        }
    }
    ";

    let (mut f, id, surface) = set_up(c);
    f.niri_state().backend.headless().add_renderer().unwrap();

    assert_snapshot!(run_f(&mut f, id, &surface, "+LWIN +LatQ -LatQ -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +AD01  24 XK_q
        surface leave
    -AD01  24 XK_q
        niri test-action
    -LWIN 133 XK_Super_L
    ");
    assert!(f.niri().screenshot_ui.is_open());
}

#[test]
fn cooldown_skips_whole_bind() {
    // A bind on cooldown is skipped entirely: its press runs no action, and no release action is
    // recorded, so its release runs no action either.
    let c = "
    binds {
        Mod+MouseLeft cooldown-ms=1000 {
            press { close-window; }
            release { center-column; }
        }
    }
    ";

    assert_snapshot!(run(c, "+LWIN +MouseLeft -MouseLeft +MouseLeft -MouseLeft -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +MouseLeft
        niri test-action
    -MouseLeft
        niri test-action
    +MouseLeft
    -MouseLeft
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

#[test]
fn cooldown_only_skips_the_action() {
    let c = "
    binds {
        Mod+Control_L cooldown-ms=1000 { close-window; }
    }
    ";

    // The cooldown only skips the action: the second press runs no action, but it is still
    // intercepted and hidden from the window, only advertising the modifier state.
    assert_snapshot!(run(c, "+LWIN +LCTL -LCTL +LCTL"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +LCTL  37 XK_Control_L
        niri test-action
        surface modifiers: depressed=68, latched=0, locked=0, group=0
    -LCTL  37 XK_Control_L
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +LCTL  37 XK_Control_L
        surface modifiers: depressed=68, latched=0, locked=0, group=0
    ");
}

#[test]
fn cooldown_applies_to_release_action_of_release_only_bind() {
    // The release action is what starts this bind, so the cooldown rate-limits it: it runs for the
    // first release, and not for the second while the bind is on cooldown.
    let c = "
    binds {
        Mod cooldown-ms=1000 {
            release { toggle-overview; }
        }
    }
    ";

    assert_snapshot!(run(c, "+LWIN -LWIN +LWIN -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        niri test-action
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

#[test]
fn cooldown_applies_to_press_action_only() {
    // The cooldown applies to the press action only, and the release action runs only if its press
    // action ran, so the second press runs no action at all.
    let c = "
    binds {
        Mod+Q cooldown-ms=1000 {
            press { close-window; }
            release { center-column; }
        }
    }
    ";

    assert_snapshot!(run(c, "+LWIN +LatQ -LatQ +LatQ -LatQ -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +AD01  24 XK_q
        niri test-action
    -AD01  24 XK_q
        niri test-action
    +AD01  24 XK_q
    -AD01  24 XK_q
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

#[test]
fn release_bind_runs_when_mru_closes() {
    // `Alt` is a push-to-talk bind: the default Alt+Tab opens the MRU, and releasing Alt closes it
    // instead of going through the regular bind lookup, so its release action must still run.
    let c = "
    binds {
        Alt {
            press { spawn \"ptt-toggle\"; }
            release { spawn \"ptt-toggle\"; }
        }
    }
    ";

    assert_snapshot!(run(c, "+LALT +TAB -LALT"), @"
    +LALT  64 XK_Alt_L
        niri test-action
        surface modifiers: depressed=8, latched=0, locked=0, group=0
    +TAB  23 XK_Tab
        surface leave
    -LALT  64 XK_Alt_L
        niri test-action
        surface enter: []
        surface modifiers: depressed=0, latched=0, locked=0, group=0
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

#[test]
fn mru_close_forwards_key_release_without_bind() {
    // No bind is recorded for Alt, so releasing it while the MRU is open closes the MRU and the
    // release is forwarded to the window like any other unsuppressed key.
    let c = "
    binds {
        Mod+Q { close-window; }
    }
    ";

    assert_snapshot!(run(c, "+LALT +TAB -LALT"), @"
    +LALT  64 XK_Alt_L
        surface key pressed: 56
        surface modifiers: depressed=8, latched=0, locked=0, group=0
    +TAB  23 XK_Tab
        surface leave
    -LALT  64 XK_Alt_L
        surface enter: [56]
        surface modifiers: depressed=0, latched=0, locked=0, group=0
        surface key released: 56
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

#[test]
fn mru_ignores_generic_modifier_binds() {
    let c = "
    binds {
        Alt+Ctrl { screenshot; }
    }
    ";

    // If a press runs the screenshot action,
    // we will get surface enter after it.
    assert_snapshot!(run(c, "+LALT +TAB -TAB +LFSH -LFSH -LALT"), @"
    +LALT  64 XK_Alt_L
        surface key pressed: 56
        surface modifiers: depressed=8, latched=0, locked=0, group=0
    +TAB  23 XK_Tab
        surface leave
    -TAB  23 XK_Tab
    +LFSH  50 XK_Shift_L
    -LFSH  50 XK_Shift_L
    -LALT  64 XK_Alt_L
        surface enter: [56]
        surface modifiers: depressed=0, latched=0, locked=0, group=0
        surface key released: 56
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    assert_snapshot!(run(c, "+LALT +TAB -TAB +LCTL -LCTL -LALT"), @"
    +LALT  64 XK_Alt_L
        surface key pressed: 56
        surface modifiers: depressed=8, latched=0, locked=0, group=0
    +TAB  23 XK_Tab
        surface leave
    -TAB  23 XK_Tab
    +LCTL  37 XK_Control_L
    -LCTL  37 XK_Control_L
    -LALT  64 XK_Alt_L
        surface enter: [56]
        surface modifiers: depressed=0, latched=0, locked=0, group=0
        surface key released: 56
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    let c = "
    binds {
        Ctrl+Shift { screenshot; }
    }
    ";

    assert_snapshot!(run(c, "+LALT +TAB -TAB +LFSH -LFSH -LALT"), @"
    +LALT  64 XK_Alt_L
        surface key pressed: 56
        surface modifiers: depressed=8, latched=0, locked=0, group=0
    +TAB  23 XK_Tab
        surface leave
    -TAB  23 XK_Tab
    +LFSH  50 XK_Shift_L
    -LFSH  50 XK_Shift_L
    -LALT  64 XK_Alt_L
        surface enter: [56]
        surface modifiers: depressed=0, latched=0, locked=0, group=0
        surface key released: 56
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    assert_snapshot!(run(c, "+LALT +TAB -TAB +LCTL +LFSH -LFSH -LCTL -LALT"), @"
    +LALT  64 XK_Alt_L
        surface key pressed: 56
        surface modifiers: depressed=8, latched=0, locked=0, group=0
    +TAB  23 XK_Tab
        surface leave
    -TAB  23 XK_Tab
    +LCTL  37 XK_Control_L
    +LFSH  50 XK_Shift_L
    -LFSH  50 XK_Shift_L
    -LCTL  37 XK_Control_L
    -LALT  64 XK_Alt_L
        surface enter: [56]
        surface modifiers: depressed=0, latched=0, locked=0, group=0
        surface key released: 56
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // Now with a normal trigger.
    let c = "
    binds {
        Alt+Control_L { screenshot; }
    }
    ";

    assert_snapshot!(run(c, "+LALT +TAB -TAB +LFSH -LFSH -LALT"), @"
    +LALT  64 XK_Alt_L
        surface key pressed: 56
        surface modifiers: depressed=8, latched=0, locked=0, group=0
    +TAB  23 XK_Tab
        surface leave
    -TAB  23 XK_Tab
    +LFSH  50 XK_Shift_L
    -LFSH  50 XK_Shift_L
    -LALT  64 XK_Alt_L
        surface enter: [56]
        surface modifiers: depressed=0, latched=0, locked=0, group=0
        surface key released: 56
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    assert_snapshot!(run(c, "+LALT +TAB -TAB +LCTL -LCTL -LALT"), @"
    +LALT  64 XK_Alt_L
        surface key pressed: 56
        surface modifiers: depressed=8, latched=0, locked=0, group=0
    +TAB  23 XK_Tab
        surface leave
    -TAB  23 XK_Tab
    +LCTL  37 XK_Control_L
        surface enter: [56]
        surface modifiers: depressed=12, latched=0, locked=0, group=0
    -LCTL  37 XK_Control_L
        surface modifiers: depressed=8, latched=0, locked=0, group=0
    -LALT  64 XK_Alt_L
        surface key released: 56
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    let c = "
    binds {
        Ctrl+Shift_L { screenshot; }
    }
    ";

    assert_snapshot!(run(c, "+LALT +TAB -TAB +LFSH -LFSH -LALT"), @"
    +LALT  64 XK_Alt_L
        surface key pressed: 56
        surface modifiers: depressed=8, latched=0, locked=0, group=0
    +TAB  23 XK_Tab
        surface leave
    -TAB  23 XK_Tab
    +LFSH  50 XK_Shift_L
        surface enter: [56]
        surface modifiers: depressed=9, latched=0, locked=0, group=0
    -LFSH  50 XK_Shift_L
        surface modifiers: depressed=8, latched=0, locked=0, group=0
    -LALT  64 XK_Alt_L
        surface key released: 56
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    assert_snapshot!(run(c, "+LALT +TAB -TAB +LCTL +LFSH -LFSH -LCTL -LALT"), @"
    +LALT  64 XK_Alt_L
        surface key pressed: 56
        surface modifiers: depressed=8, latched=0, locked=0, group=0
    +TAB  23 XK_Tab
        surface leave
    -TAB  23 XK_Tab
    +LCTL  37 XK_Control_L
    +LFSH  50 XK_Shift_L
        surface enter: [29, 56]
        surface modifiers: depressed=13, latched=0, locked=0, group=0
    -LFSH  50 XK_Shift_L
        surface modifiers: depressed=12, latched=0, locked=0, group=0
    -LCTL  37 XK_Control_L
        surface key released: 29
        surface modifiers: depressed=8, latched=0, locked=0, group=0
    -LALT  64 XK_Alt_L
        surface key released: 56
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

#[test]
fn vt_switch_runs_release_actions_of_held_binds() {
    // A VT switch can take the input away without ever delivering the releases of everything held
    // down, so the held binds are treated as released rather than forgotten.
    let c = "
    binds {
        Mod+Q {
            press { close-window; }
            release { center-column; }
        }
        Mod+MouseLeft {
            press { close-window; }
            release { center-column; }
        }
    }
    ";

    let (mut f, id, surface) = set_up(c);

    // Hold a key and a mouse button, both with press and release actions.
    run_f(&mut f, id, &surface, "+LWIN +LatQ +MouseLeft");
    assert_eq!(f.niri().test_action_count, 2);

    // The VT switch runs both release actions.
    f.niri_state()
        .do_action(Action::ChangeVt(1), false, InputTime::now());
    assert_eq!(f.niri().test_action_count, 4);

    // If the releases arrive anyway, they run nothing.
    run_f(&mut f, id, &surface, "-LatQ -MouseLeft");
    assert_eq!(f.niri().test_action_count, 4);
}

#[test]
fn other_input_cancels_release_only_mouse_bind() {
    // A release-only mouse bind is cancelled by other input in between, just like a release-only
    // keyboard bind.
    let c = "
    binds {
        Mod+MouseLeft {
            release { close-window; }
        }
    }
    ";

    // Pressing a key in between cancels it.
    assert_snapshot!(run(c, "+LWIN +MouseLeft +LatA -LatA -MouseLeft -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +MouseLeft
    +AC01  38 XK_a
        surface key pressed: 30
    -AC01  38 XK_a
        surface key released: 30
    -MouseLeft
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // Pressing another mouse button in between cancels it.
    assert_snapshot!(run(c, "+LWIN +MouseLeft +MouseRight -MouseRight -MouseLeft -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +MouseLeft
    +MouseRight
    -MouseRight
    -MouseLeft
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // With nothing else in between, the release action runs.
    assert_snapshot!(run(c, "+LWIN +MouseLeft -MouseLeft -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +MouseLeft
    -MouseLeft
        niri test-action
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

#[test]
fn mouse_button_press_cancels_release_only_key_bind() {
    // A mouse button press is other input, so it interrupts a pending release-only keyboard bind,
    // including one on a bare modifier. Only the mouse bind's press action runs.
    let c = "
    binds {
        Mod {
            release { center-column; }
        }
        Mod+MouseLeft { close-window; }
    }
    ";

    assert_snapshot!(run(c, "+LWIN +MouseLeft -MouseLeft -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +MouseLeft
        niri test-action
    -MouseLeft
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

#[test]
fn scroll_cancels_release_only_key_bind() {
    // Scrolling is input, so it cancels a pending release-only bind. Here there is no scroll bind
    // for the held modifiers.
    let c = "
    binds {
        Mod {
            release { center-column; }
        }
    }
    ";

    // The scroll in between cancels the pending release bind, so the release runs no action.
    assert_snapshot!(run(c, "+LWIN WheelScrollDown -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    WheelScrollDown
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // Without a scroll in between, the release action runs.
    assert_snapshot!(run(c, "+LWIN -LWIN"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        niri test-action
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

#[test]
fn redundant_modifier_binds() {
    // Binds should behave identically with or without redundant modifiers.
    let input = "+LALT -LALT";
    assert_eq!(
        run("binds { Alt_L { release { close-window; }; }; }", input),
        run("binds { Alt+Alt_L { release { close-window; }; }; }", input)
    );

    let input = "+LALT +LatQ -LatQ -LALT";
    assert_eq!(
        run("binds { Alt+Q { release { close-window; }; }; }", input),
        run("binds { Alt+Alt+Q { release { close-window; }; }; }", input)
    );
}

fn run_hotkeys<T>(config: &str, bind: impl FnOnce(&State) -> T, input: &str) -> String {
    let (mut f, id, surface) = set_up(config);

    // Keep the hotkeys bound until the end.
    let _hotkeys = bind(&f.client(id).state);
    f.roundtrip(id);

    run_f(&mut f, id, &surface, input)
}

fn run_hotkey(keysym: u32, modifiers: HotkeyModifiers, input: &str) -> String {
    run_hotkeys("", |state| state.bind_key_hotkey(keysym, modifiers), input)
}

#[test]
fn hotkey_key() {
    // A regular key consumes its press and release.
    assert_snapshot!(run_hotkey(KEY_q, HotkeyModifiers::Super, "+LWIN +LatQ -LatQ -LWIN"), @"
        hotkey bound
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +AD01  24 XK_q
        hotkey triggered
    -AD01  24 XK_q
        hotkey released
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

#[test]
fn hotkey_modifier_tap() {
    // A tap fires on release and isn't consumed.
    assert_snapshot!(run_hotkey(KEY_Super_L, HotkeyModifiers::empty(), "+LWIN -LWIN"), @"
        hotkey bound
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        hotkey triggered
        hotkey released
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // Any other input in between cancels the tap.
    assert_snapshot!(run_hotkey(KEY_Super_L, HotkeyModifiers::empty(), "+LWIN +LatQ -LatQ -LWIN"), @"
        hotkey bound
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +AD01  24 XK_q
        surface key pressed: 16
    -AD01  24 XK_q
        surface key released: 16
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
    assert_snapshot!(run_hotkey(KEY_Super_L, HotkeyModifiers::empty(), "+LWIN +MouseLeft -MouseLeft -LWIN"), @"
        hotkey bound
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +MouseLeft
    -MouseLeft
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
    assert_snapshot!(run_hotkey(KEY_Super_L, HotkeyModifiers::empty(), "+LWIN WheelScrollDown -LWIN"), @"
        hotkey bound
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    WheelScrollDown
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // The modifiers are matched exactly, as the state before the key press.
    assert_snapshot!(run_hotkey(KEY_Super_L, HotkeyModifiers::empty(), "+LFSH +LWIN -LWIN -LFSH"), @"
        hotkey bound
    +LFSH  50 XK_Shift_L
        surface key pressed: 42
        surface modifiers: depressed=1, latched=0, locked=0, group=0
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=65, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=1, latched=0, locked=0, group=0
    -LFSH  50 XK_Shift_L
        surface key released: 42
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
    assert_snapshot!(run_hotkey(KEY_Shift_L, HotkeyModifiers::Ctrl, "+LFSH -LFSH +LCTL +LFSH -LFSH -LCTL"), @"
        hotkey bound
    +LFSH  50 XK_Shift_L
        surface key pressed: 42
        surface modifiers: depressed=1, latched=0, locked=0, group=0
    -LFSH  50 XK_Shift_L
        surface key released: 42
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=4, latched=0, locked=0, group=0
    +LFSH  50 XK_Shift_L
        surface key pressed: 42
        surface modifiers: depressed=5, latched=0, locked=0, group=0
    -LFSH  50 XK_Shift_L
        hotkey triggered
        hotkey released
        surface key released: 42
        surface modifiers: depressed=4, latched=0, locked=0, group=0
    -LCTL  37 XK_Control_L
        surface key released: 29
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    // Like release binds, only presses cancel the tap.
    assert_snapshot!(run_hotkey(KEY_Shift_L, HotkeyModifiers::Ctrl, "+LCTL +LFSH -LCTL -LFSH"), @"
        hotkey bound
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=4, latched=0, locked=0, group=0
    +LFSH  50 XK_Shift_L
        surface key pressed: 42
        surface modifiers: depressed=5, latched=0, locked=0, group=0
    -LCTL  37 XK_Control_L
        surface key released: 29
        surface modifiers: depressed=1, latched=0, locked=0, group=0
    -LFSH  50 XK_Shift_L
        hotkey triggered
        hotkey released
        surface key released: 42
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

#[test]
fn hotkey_button() {
    // A button fires with its exact modifiers only.
    let bind = |state: &State| state.bind_button_hotkey(0x110, HotkeyModifiers::Super);
    assert_snapshot!(run_hotkeys("", bind, "+LWIN +MouseLeft -MouseLeft -LWIN +MouseLeft -MouseLeft"), @"
        hotkey bound
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +MouseLeft
        hotkey triggered
    -MouseLeft
        hotkey released
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    +MouseLeft
    -MouseLeft
    ");

    // Every button needs a modifier.
    let bind = |state: &State| state.bind_button_hotkey(0x113, HotkeyModifiers::empty());
    assert_snapshot!(run_hotkeys("", bind, "+MouseBack -MouseBack"), @"
        hotkey denied: Ctrl, Alt or Super is required for mouse buttons
    +MouseBack
    -MouseBack
    ");
}

#[test]
fn hotkey_keypad() {
    // Num Lock doesn't affect the match.
    assert_snapshot!(run_hotkey(KEY_KP_1, HotkeyModifiers::empty(), "+KP1 -KP1 +NMLK -NMLK +KP1 -KP1"), @"
        hotkey bound
    +KP1  87 XK_KP_End
        hotkey triggered
    -KP1  87 XK_KP_End
        hotkey released
    +NMLK  77 XK_Num_Lock
        surface key pressed: 69
        surface modifiers: depressed=16, latched=0, locked=16, group=0
    -NMLK  77 XK_Num_Lock
        surface key released: 69
        surface modifiers: depressed=0, latched=0, locked=16, group=0
    +KP1  87 XK_KP_1
        hotkey triggered
    -KP1  87 XK_KP_1
        hotkey released
    ");
}

#[test]
fn hotkey_shared_trigger() {
    // Every hotkey bound to the trigger fires.
    let bind = |state: &State| {
        [
            state.bind_key_hotkey(KEY_q, HotkeyModifiers::Super),
            state.bind_key_hotkey(KEY_q, HotkeyModifiers::Super),
        ]
    };
    assert_snapshot!(run_hotkeys("", bind, "+LWIN +LatQ -LWIN -LatQ"), @"
        hotkey bound
        hotkey bound
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +AD01  24 XK_q
        hotkey triggered
        hotkey triggered
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    -AD01  24 XK_q
        hotkey released
        hotkey released
    ");
}

#[test]
fn hotkey_denied_by_config_bind() {
    let bind = |state: &State| state.bind_key_hotkey(KEY_q, HotkeyModifiers::Super);
    assert_snapshot!(run_hotkeys("binds { Mod+Q { close-window; }; }", bind, "+LWIN +LatQ -LatQ -LWIN"), @"
        hotkey denied: This shortcut is already bound by niri
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +AD01  24 XK_q
        niri test-action
    -AD01  24 XK_q
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    let bind = |state: &State| state.bind_key_hotkey(KEY_Super_L, HotkeyModifiers::empty());
    assert_snapshot!(run_hotkeys("binds { Mod { release { close-window; }; }; }", bind, "+LWIN -LWIN"), @"
        hotkey denied: This shortcut is already bound by niri
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    -LWIN 133 XK_Super_L
        niri test-action
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");

    let bind = |state: &State| state.bind_button_hotkey(0x110, HotkeyModifiers::Super);
    assert_snapshot!(run_hotkeys("binds { Mod+MouseLeft { close-window; }; }", bind, ""), @"
    hotkey denied: This shortcut is already bound by niri
    ");
}

#[test]
fn hotkey_revoked_by_config_reload() {
    let (mut f, id, surface) = set_up("");
    let _hotkey = f
        .client(id)
        .state
        .bind_key_hotkey(KEY_q, HotkeyModifiers::Super);
    f.roundtrip(id);

    let mut reload = |config: &str| {
        let config = Config::parse_mem(config).unwrap();
        f.niri_state().reload_config(Ok(config));
    };
    reload("binds { Mod+Q { close-window; }; }");
    // The hotkey doesn't come back when the config stops binding its trigger.
    reload("");
    f.roundtrip(id);

    assert_snapshot!(run_f(&mut f, id, &surface, "+LWIN +LatQ -LatQ -LWIN"), @"
        hotkey bound
        hotkey revoked: This shortcut is now bound by niri
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +AD01  24 XK_q
        surface key pressed: 16
    -AD01  24 XK_q
        surface key released: 16
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

#[test]
fn hotkey_recommit_while_held() {
    let (mut f, id, surface) = set_up("");
    let hotkey = f
        .client(id)
        .state
        .bind_key_hotkey(KEY_q, HotkeyModifiers::Super);
    f.roundtrip(id);

    let mut output = run_f(&mut f, id, &surface, "+LWIN +LatQ");

    hotkey.set_key_trigger(KEY_w, HotkeyModifiers::Super);
    hotkey.commit();
    f.roundtrip(id);

    // Pressed binds must not lose release events.
    output.push_str(&run_f(
        &mut f,
        id,
        &surface,
        "+LatW -LatW -LatQ +LatW -LatW -LWIN",
    ));

    assert_snapshot!(output, @"
        hotkey bound
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +AD01  24 XK_q
        hotkey triggered
        hotkey bound
    +AD02  25 XK_w
    -AD02  25 XK_w
    -AD01  24 XK_q
        hotkey released
    +AD02  25 XK_w
        hotkey triggered
    -AD02  25 XK_w
        hotkey released
    -LWIN 133 XK_Super_L
        surface key released: 125
        surface modifiers: depressed=0, latched=0, locked=0, group=0
    ");
}

fn us_xkb_config(config: &str) -> String {
    format!(
        r#"
        input {{
            keyboard {{
                xkb {{
                    rules "evdev"
                    model "pc105"
                    layout "us"
                    variant "basic"
                    options ""
                }}
            }}
        }}
        {config}
        "#
    )
}

fn run_us_xkb(config: &str, input: &str) -> String {
    run(&us_xkb_config(config), input)
}

#[test]
fn hotkeys_keep_explicit_modifiers() {
    use smithay::input::keyboard::keysyms::{KEY_equal, KEY_plus};

    let input = "+LWIN +LFSH +AE12 -AE12";
    let bind = |state: &State| state.bind_key_hotkey(KEY_plus, HotkeyModifiers::Super);
    let events = run_hotkeys(&us_xkb_config(""), bind, input);
    assert!(events.contains("hotkey bound"), "{events}");
    assert!(!events.contains("hotkey triggered"), "{events}");
    assert!(!events.contains("hotkey released"), "{events}");
    assert!(events.contains("surface key pressed: 13"), "{events}");
    assert!(events.contains("surface key released: 13"), "{events}");

    let config = us_xkb_config("binds { Mod+plus { close-window; }; }");
    let events = run_hotkeys(&config, bind, input);
    assert!(events.contains("hotkey denied"), "{events}");
    assert!(events.contains("niri test-action"), "{events}");

    let bind = |state: &State| {
        state.bind_key_hotkey(KEY_equal, HotkeyModifiers::Super | HotkeyModifiers::Shift)
    };
    let events = run_hotkeys(&config, bind, input);
    assert!(events.contains("hotkey triggered"), "{events}");
    assert!(events.contains("hotkey released"), "{events}");
    assert!(!events.contains("niri test-action"), "{events}");
}

#[test]
fn consumed_modifiers_keep_shift_for_letters() {
    let c = r#"
    input {
        keyboard {
            xkb {
                rules "evdev"
                model "pc105"
                layout "us"
                variant "basic"
                options "caps:capslock"
            }
        }
    }
    binds {
        Mod+Q { close-window; }
    }
    "#;

    for (caps, keysym) in [("", "XK_Q"), ("+CAPS -CAPS ", "XK_q")] {
        let events = run(c, &format!("{caps}+LWIN +LFSH +AD01 -AD01"));
        let expected_key = format!("+AD01  24 {keysym}\n");
        assert!(events.contains(&expected_key), "{events}");
        assert!(events.contains("surface key pressed: 16"), "{events}");
        assert!(events.contains("surface key released: 16"), "{events}");
        assert!(!events.contains("niri test-action"), "{events}");
    }
}

#[test]
fn consumed_modifiers_keep_explicit_binds() {
    insta::allow_duplicates! {
        for explicit in ["Mod+Shift+plus", "Mod+Shift+equal"] {
            // Pass-through makes the selected bind visible in client events.
            let specific = format!("{explicit} pass-through=true {{ close-window; }}");
            let generic = "Mod+plus { close-window; }";
            for binds in [
                format!("{generic}\n{specific}"),
                format!("{specific}\n{generic}"),
            ] {
                let c = format!("binds {{\n{binds}\n}}");
                assert_snapshot!(run_us_xkb(&c, "+LWIN +LFSH +AE12 -AE12"), @"
                +LWIN 133 XK_Super_L
                    surface key pressed: 125
                    surface modifiers: depressed=64, latched=0, locked=0, group=0
                +LFSH  50 XK_Shift_L
                    surface key pressed: 42
                    surface modifiers: depressed=65, latched=0, locked=0, group=0
                +AE12  21 XK_plus
                    niri test-action
                    surface key pressed: 13
                -AE12  21 XK_plus
                    surface key released: 13
                ");
            }
        }
    }
}

#[test]
fn consumed_modifiers() {
    let c = r#"
    binds {
        Mod+equal pass-through=true { focus-column-right; }
        Mod+plus { close-window; }
        Mod+Up { focus-window-up; }
        Ctrl+Alt+BackSpace { quit; }
    }
    "#;

    assert_snapshot!(run_us_xkb(c, "+LWIN +LFSH +AE12 -AE12"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +LFSH  50 XK_Shift_L
        surface key pressed: 42
        surface modifiers: depressed=65, latched=0, locked=0, group=0
    +AE12  21 XK_plus
        niri test-action
    -AE12  21 XK_plus
    ");

    assert_snapshot!(run_us_xkb(c, "+LWIN +AE12 -AE12"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +AE12  21 XK_equal
        niri test-action
        surface key pressed: 13
    -AE12  21 XK_equal
        surface key released: 13
    ");

    assert_snapshot!(run_us_xkb(c, "+LWIN +LFSH +UP -UP"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +LFSH  50 XK_Shift_L
        surface key pressed: 42
        surface modifiers: depressed=65, latched=0, locked=0, group=0
    +UP 111 XK_Up
        surface key pressed: 103
    -UP 111 XK_Up
        surface key released: 103
    ");

    assert_snapshot!(run_us_xkb(c, "+BKSP -BKSP"), @"
    +BKSP  22 XK_BackSpace
        surface key pressed: 14
    -BKSP  22 XK_BackSpace
        surface key released: 14
    ");

    assert_snapshot!(run_us_xkb(c, "+LCTL +LALT +BKSP -BKSP"), @"
    +LCTL  37 XK_Control_L
        surface key pressed: 29
        surface modifiers: depressed=4, latched=0, locked=0, group=0
    +LALT  64 XK_Alt_L
        surface key pressed: 56
        surface modifiers: depressed=12, latched=0, locked=0, group=0
    +BKSP  22 XK_BackSpace
        niri test-action
    -BKSP  22 XK_BackSpace
    ");
}

#[test]
fn consumed_modifiers_do_not_match_raw_keysyms() {
    let c = "binds { Mod+equal { close-window; }; }";
    let events = run_us_xkb(c, "+LWIN +LFSH +AE12 -AE12");
    assert!(events.contains("+AE12  21 XK_plus\n"), "{events}");
    assert!(events.contains("surface key pressed: 13\n"), "{events}");
    assert!(events.contains("surface key released: 13\n"), "{events}");
    assert!(!events.contains("niri test-action"), "{events}");
}

#[test]
fn consumed_modifiers_altgr() {
    let c = r#"
    input {
        keyboard {
            xkb {
                rules "evdev"
                model "pc105"
                layout "fr"
                variant "bepo"
                options ""
            }
        }
    }

    binds {
        Mod+bar { close-window; }
        Mod+Up { focus-window-up; }
    }
    "#;

    assert_snapshot!(run(c, "+LWIN +RALT +AD01 -AD01"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +RALT 108 XK_ISO_Level3_Shift
        surface key pressed: 100
        surface modifiers: depressed=192, latched=0, locked=0, group=0
    +AD01  24 XK_bar
        niri test-action
    -AD01  24 XK_bar
    ");

    assert_snapshot!(run(c, "+LWIN +RALT +UP -UP"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +RALT 108 XK_ISO_Level3_Shift
        surface key pressed: 100
        surface modifiers: depressed=192, latched=0, locked=0, group=0
    +UP 111 XK_Up
        surface key pressed: 103
    -UP 111 XK_Up
        surface key released: 103
    ");
}

#[test]
fn consumed_modifiers_keep_extra_shift_and_altgr() {
    for (layout, bind, keys, extra, keysym, code) in [
        (
            "de",
            "EuroSign",
            "+RALT +AD03 -AD03",
            "+LFSH",
            "XK_EuroSign",
            18,
        ),
        (
            "gb",
            "sterling",
            "+LFSH +AE03 -AE03",
            "+RALT",
            "XK_sterling",
            4,
        ),
    ] {
        let config = format!(
            r#"
            input {{
                keyboard {{
                    xkb {{
                        rules "evdev"
                        model "pc105"
                        layout "us,{layout}"
                        variant "basic,basic"
                        options "grp:lalt_toggle,caps:capslock"
                    }}
                }}
            }}
            binds {{
                Mod+{bind} {{ close-window; }}
            }}
            "#
        );
        let prefix = "+LALT -LALT +CAPS -CAPS +LWIN";
        let events = run(&config, &format!("{prefix} {keys}"));
        assert!(events.contains("locked=2, group=1"), "{layout}\n{events}");
        assert!(events.contains(keysym), "{layout}\n{events}");
        assert!(events.contains("niri test-action"), "{layout}\n{events}");
        assert!(
            !events.contains(&format!("surface key pressed: {code}\n")),
            "{layout}\n{events}"
        );

        let events = run(&config, &format!("{prefix} {extra} {keys}"));
        assert!(events.contains("locked=2, group=1"), "{layout}\n{events}");
        assert!(events.contains(keysym), "{layout}\n{events}");
        assert!(
            events.contains(&format!("surface key pressed: {code}\n")),
            "{layout}\n{events}"
        );
        assert!(
            events.contains(&format!("surface key released: {code}\n")),
            "{layout}\n{events}"
        );
        assert!(!events.contains("niri test-action"), "{layout}\n{events}");
    }
}

#[test]
fn consumed_modifiers_level5_preserve_extra_shift() {
    let c = r#"
    input {
        keyboard {
            xkb {
                rules "evdev"
                model "pc105"
                layout "de"
                variant "neo"
                options ""
            }
        }
    }
    binds {
        Mod+Up { close-window; }
        Mod+exclamdown { close-window; }
    }
    "#;

    for (keys, symbol) in [("+AD03 -AD03", "XK_Up"), ("+AD06 -AD06", "XK_exclamdown")] {
        let events = run(c, &format!("+LWIN +RALT {keys}"));
        assert!(events.contains(symbol), "{events}");
        assert!(events.contains("niri test-action"), "{events}");
    }

    for (keys, symbol, code) in [
        ("+AD03 -AD03", "XK_Up", 18),
        ("+AD06 -AD06", "XK_NoSymbol", 21),
    ] {
        let events = run(c, &format!("+LWIN +RALT +LFSH {keys}"));
        assert!(events.contains(symbol), "{events}");
        assert!(
            events.contains(&format!("surface key pressed: {code}\n")),
            "{events}"
        );
        assert!(
            events.contains(&format!("surface key released: {code}\n")),
            "{events}"
        );
        assert!(!events.contains("niri test-action"), "{events}");
    }
}

#[test]
fn consumed_modifiers_copilot() {
    let keymap = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/tests/copilot.xkb");
    let c = &format!(
        r#"
    input {{
        keyboard {{
            xkb {{
                rules "evdev"
                model "pc105"
                layout "us"
                variant "basic"
                options ""
                file {keymap:?}
            }}
        }}
    }}
    binds {{
        XF86Assistant {{ close-window; }}
        XF86TouchpadOff pass-through=true {{ close-window; }}
    }}
    "#
    );

    // Some keyboards send Super+Shift+F23 for the Copilot key.
    assert_snapshot!(run(c, "+LWIN +LFSH +FK23 -FK23"), @"
    +LWIN 133 XK_Super_L
        surface key pressed: 125
        surface modifiers: depressed=64, latched=0, locked=0, group=0
    +LFSH  50 XK_Shift_L
        surface key pressed: 42
        surface modifiers: depressed=65, latched=0, locked=0, group=0
    +FK23 201 XF86XK_Assistant
        niri test-action
    -FK23 201 XF86XK_Assistant
    ");

    assert_snapshot!(run(c, "+FK23 -FK23"), @"
    +FK23 201 XF86XK_TouchpadOff
        niri test-action
        surface key pressed: 193
    -FK23 201 XF86XK_TouchpadOff
        surface key released: 193
    ");

    for (input, symbol) in [
        ("+LFSH +FK23 -FK23", "XF86XK_TouchpadOff"),
        ("+LWIN +FK23 -FK23", "XF86XK_TouchpadOff"),
        ("+LCTL +LWIN +LFSH +FK23 -FK23", "XF86XK_Assistant"),
    ] {
        let events = run(c, input);
        assert!(events.contains(symbol), "{events}");
        assert!(events.contains("surface key pressed: 193\n"), "{events}");
        assert!(events.contains("surface key released: 193\n"), "{events}");
        assert!(!events.contains("niri test-action"), "{events}");
    }
}
