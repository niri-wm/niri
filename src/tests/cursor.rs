use niri_config::Action;
use smithay::backend::input::InputTime;
use smithay::utils::{Logical, Point};

use super::*;
use crate::utils::center;

fn set_up() -> Fixture {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    f.add_output(2, (1280, 720));
    f.niri_focus_output(1);
    f
}

fn cursor_location(f: &mut Fixture) -> Point<f64, Logical> {
    f.niri().seat.get_pointer().unwrap().current_location()
}

fn focus_monitor(f: &mut Fixture, name: &str) {
    f.niri_state().do_action(
        Action::FocusMonitor(String::from(name)),
        false,
        InputTime::now(),
    );
}

#[test]
fn focus_monitor_keeps_cursor_already_on_target() {
    let mut f = set_up();
    let output = f.niri_output(2);
    let geo = f.niri().global_space.output_geometry(&output).unwrap();
    let pos = (geo.loc + Point::from((10, 10))).to_f64();
    f.niri_state().move_cursor(pos);

    focus_monitor(&mut f, "headless-2");

    assert_eq!(f.niri().layout.active_output(), Some(&output));
    assert_eq!(cursor_location(&mut f), pos);
}

#[test]
fn focus_monitor_centers_cursor_coming_from_other_output() {
    let mut f = set_up();
    let output = f.niri_output(2);
    let geo = f.niri().global_space.output_geometry(&output).unwrap();
    let other = f.niri_output(1);
    let other_geo = f.niri().global_space.output_geometry(&other).unwrap();
    f.niri_state()
        .move_cursor((other_geo.loc + Point::from((10, 10))).to_f64());

    focus_monitor(&mut f, "headless-2");

    assert_eq!(f.niri().layout.active_output(), Some(&output));
    assert_eq!(cursor_location(&mut f), center(geo).to_f64());
}
