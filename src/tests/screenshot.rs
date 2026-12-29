use niri_config::Config;

use super::*;

fn set_up(config: Config) -> Fixture {
    let mut f = Fixture::with_config(config);
    f.niri_state().backend.headless().add_renderer().unwrap();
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

    f
}

#[test]
fn ipc_window_capture_reports_missing_windows() {
    use clap::Parser as _;
    use niri_ipc::Action;

    let mut f = Fixture::new();
    let focused = Action::try_parse_from(["action", "screenshot-window"]).unwrap();
    assert_eq!(
        ipc_action(&mut f, focused).unwrap_err(),
        "no focused window"
    );

    let by_id = Action::try_parse_from(["action", "screenshot-window", "--id", "42"]).unwrap();
    assert_eq!(
        ipc_action(&mut f, by_id).unwrap_err(),
        "window 42 not found"
    );
}

fn ipc_action(f: &mut Fixture, action: niri_ipc::Action) -> niri_ipc::Reply {
    use futures_util::FutureExt as _;

    let server = &mut f.state.server;
    let handle = server.event_loop.handle();
    let mut reply = std::pin::pin!(crate::ipc::server::process_action(&handle, action));
    assert!(reply.as_mut().now_or_never().is_none());
    server.dispatch();
    async_io::block_on(reply)
}

#[test]
fn included_bind_can_use_a_style_defined_in_the_parent_file() {
    let dir = xshell::Shell::new().unwrap().create_temp_dir().unwrap();
    std::fs::write(
        dir.path().join("binds.kdl"),
        r#"binds { Alt+Print { screenshot-window style="pretty"; }; }"#,
    )
    .unwrap();
    let config = Config::parse(
        &dir.path().join("config.kdl"),
        r#"
        include "./binds.kdl"
        screenshot-style "pretty" { padding 24; }
        "#,
    )
    .config
    .unwrap();
    let Some(niri_config::Action::ScreenshotWindow(bind)) = config.binds.0[0].press_action() else {
        panic!("expected screenshot-window")
    };
    let style = bind.resolve_style(&config).unwrap();
    let pad = style.padding.unwrap();
    assert_eq!([pad.top, pad.right, pad.bottom, pad.left], [24.; 4]);
}

#[test]
fn ipc_waits_for_screenshot_writes_and_reports_failures() {
    use niri_ipc::{Action, Response};

    let mut f = set_up(Config::default());
    let dir = xshell::Shell::new().unwrap().create_temp_dir().unwrap();
    for (window, name) in [(true, "window.png"), (false, "screen.png")] {
        let path = dir.path().join(name);
        let capture = |path: &std::path::Path, write_to_disk| {
            let path = Some(path.to_str().unwrap().to_owned());
            if window {
                Action::ScreenshotWindow {
                    id: None,
                    write_to_disk,
                    show_pointer: false,
                    send_notification: true,
                    path,
                    style: None,
                    window_background: None,
                    padding: None,
                    padding_background: None,
                    blur: None,
                    include_shadows: None,
                    clip_to_geometry: None,
                }
            } else {
                Action::ScreenshotScreen {
                    write_to_disk,
                    show_pointer: false,
                    send_notification: true,
                    path,
                }
            }
        };
        let missing = dir.path().join("missing").join(name);
        let error = ipc_action(&mut f, capture(&missing, true)).unwrap_err();
        assert!(error.contains(missing.to_str().unwrap()), "{error}");
        assert!(matches!(
            ipc_action(&mut f, capture(&missing, false)),
            Ok(Response::Handled)
        ));
        assert!(matches!(
            ipc_action(&mut f, capture(&path, true)),
            Ok(Response::Handled)
        ));
        let png = std::fs::read(path).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(png.ends_with(b"IEND\xaeB\x60\x82"));
    }
}

#[test]
fn ipc_screen_capture_requires_an_unlocked_output() {
    use smithay::reexports::wayland_server::backend::ObjectId;
    use smithay::reexports::wayland_server::Resource;

    let mut f = Fixture::new();
    let action = niri_ipc::Action::ScreenshotScreen {
        write_to_disk: true,
        show_pointer: false,
        send_notification: true,
        path: None,
    };
    assert_eq!(
        ipc_action(&mut f, action.clone()).unwrap_err(),
        "no active output"
    );

    f.add_output(1, (100, 100));
    let lock = Resource::from_id(&f.niri().display_handle, ObjectId::null()).unwrap();
    f.niri().lock_state = crate::niri::LockState::Locked(lock);
    assert_eq!(
        ipc_action(&mut f, action).unwrap_err(),
        "cannot capture the screen while locked"
    );
}

#[test]
fn ipc_screenshot_uses_the_configured_path() {
    let mut f = Fixture::new();
    f.niri_state().backend.headless().add_renderer().unwrap();
    f.add_output(1, (100, 100));
    let dir = xshell::Shell::new().unwrap().create_temp_dir().unwrap();
    let path = dir.path().join("shots/screen.png");
    let action = niri_ipc::Action::ScreenshotScreen {
        write_to_disk: true,
        show_pointer: false,
        send_notification: true,
        path: None,
    };
    f.niri().config.borrow_mut().screenshot_path.0 = Some(path.to_str().unwrap().to_owned());
    ipc_action(&mut f, action.clone()).unwrap();
    assert!(std::fs::read(&path)
        .unwrap()
        .ends_with(b"IEND\xaeB\x60\x82"));

    let invalid = path.join("screen.png");
    f.niri().config.borrow_mut().screenshot_path.0 = Some(invalid.to_str().unwrap().to_owned());
    let error = ipc_action(&mut f, action.clone()).unwrap_err();
    assert!(
        error.contains("error creating screenshot directory"),
        "{error}"
    );

    f.niri().config.borrow_mut().screenshot_path.0 = Some("invalid\0path".into());
    let error = ipc_action(&mut f, action).unwrap_err();
    assert!(error.contains("path must not contain nul bytes"), "{error}");
}
