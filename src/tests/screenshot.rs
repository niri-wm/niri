use niri_config::{Color, Config, ScreenshotBackground, ScreenshotPadding, WindowScreenshotRule};
use smithay::utils::{Physical, Point, Size};

use super::*;

fn set_up_with_border(border_width: f64) -> Fixture {
    let mut config = Config::default();
    config.layout.border.off = false;
    config.layout.border.width = border_width;
    config.layout.focus_ring.off = true;
    config.layout.shadow.on = true;
    config.layout.shadow.softness = 8.0;
    config.layout.shadow.spread = 4.0;
    config.layout.shadow.draw_behind_window = false;
    config.layout.shadow.color = niri_config::Color::from_rgba8_unpremul(0, 0, 0, 128);
    set_up(config)
}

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

fn capture(
    f: &mut Fixture,
    rule: WindowScreenshotRule,
) -> anyhow::Result<(Size<i32, Physical>, Vec<u8>)> {
    let output = f.niri_output(1);
    let state = f.niri_state();
    let mapped = state.niri.layout.windows().next().unwrap().1;
    state
        .backend
        .with_primary_renderer(|renderer| {
            state
                .niri
                .render_window_screenshot(renderer, &output, mapped, false, rule)
        })
        .unwrap()
}

#[test]
fn client_shadow_is_cropped_without_cropping_the_popup() {
    use smithay::reexports::wayland_protocols::xdg::shell::client::xdg_positioner::{
        Anchor, Gravity,
    };

    let config = Config::parse_mem("window-rule { geometry-corner-radius 12; }").unwrap();
    let mut f = Fixture::with_config(config);
    f.niri_state().backend.headless().add_renderer().unwrap();
    f.add_output(1, (1920, 1080));

    let id = f.add_client();
    let window = f.client(id).create_window();
    let surface = window.surface.clone();
    window.commit();
    f.roundtrip(id);

    let window = f.client(id).window(&surface);
    let red = window
        .spbm
        .create_u32_rgba_buffer(u32::MAX, 0, 0, u32::MAX, &window.qh, ());
    window.surface.attach(Some(&red), 0, 0);
    window.set_size(120, 124);
    window.xdg_surface.set_window_geometry(8, 6, 100, 100);
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    let no_shadows = WindowScreenshotRule {
        include_shadows: Some(false),
        ..Default::default()
    };
    let with_shadows = WindowScreenshotRule {
        include_shadows: Some(true),
        ..Default::default()
    };
    let (size, pixels) = capture(&mut f, with_shadows).unwrap();
    assert_eq!(size, Size::from((120, 124)));
    assert_eq!(&pixels[..4], &[255, 0, 0, 255]);
    assert_eq!(
        capture(&mut f, no_shadows).unwrap().0,
        Size::from((100, 100))
    );

    let c = f.client(id);
    let parent = c.window(&surface).xdg_surface.clone();
    let base = c.state.xdg_wm_base.as_ref().unwrap();
    let positioner = base.create_positioner(&c.qh, ());
    positioner.set_size(20, 20);
    positioner.set_anchor_rect(0, 0, 100, 100);
    positioner.set_anchor(Anchor::TopRight);
    positioner.set_gravity(Gravity::BottomRight);

    let pop_surface = c
        .state
        .compositor
        .as_ref()
        .unwrap()
        .create_surface(&c.qh, ());
    let xdg = base.get_xdg_surface(&pop_surface, &c.qh, client::Popup);
    let _popup = xdg.get_popup(Some(&parent), &positioner, &c.qh, ());
    positioner.destroy();
    let viewport = c
        .state
        .viewporter
        .as_ref()
        .unwrap()
        .get_viewport(&pop_surface, &c.qh, ());
    let green =
        c.state
            .spbm
            .as_ref()
            .unwrap()
            .create_u32_rgba_buffer(0, u32::MAX, 0, u32::MAX, &c.qh, ());
    pop_surface.commit();
    f.double_roundtrip(id);

    viewport.set_destination(20, 20);
    pop_surface.attach(Some(&green), 0, 0);
    pop_surface.commit();
    f.double_roundtrip(id);

    let (size, pixels) = capture(&mut f, no_shadows).unwrap();
    assert_eq!(size, Size::from((120, 100)));
    let pixel = |x: usize, y: usize| &pixels[4 * (y * 120 + x)..][..4];
    assert_eq!(pixel(99, 50), &[255, 0, 0, 255]);
    assert_eq!(pixel(110, 50), &[0, 0, 0, 0]);
    assert_eq!(pixel(110, 10), &[0, 255, 0, 255]);

    let (size, cropped) = capture(
        &mut f,
        WindowScreenshotRule {
            clip_to_geometry: Some(true),
            ..with_shadows
        },
    )
    .unwrap();
    assert_eq!(size, Size::from((120, 100)));
    let pixels = cropped.as_chunks::<4>().0;
    assert_eq!(pixels[0], [0; 4]);
    assert_eq!(pixels[50 * 120 + 50], [255, 0, 0, 255]);
    assert_eq!(pixels[10 * 120 + 110], [0, 255, 0, 255]);
}

#[test]
fn capture_rounds_the_background_only_when_requested() {
    let mut f = set_up(
        Config::parse_mem(
            r#"
        window-rule {
            geometry-corner-radius 16
            clip-to-geometry true
            screenshot { clip-to-geometry true; }
        }
    "#,
        )
        .unwrap(),
    );
    f.niri_complete_animations();
    for bg in [ScreenshotBackground::Desktop, "#abcdef".parse().unwrap()] {
        let rule = WindowScreenshotRule {
            window_background: Some(bg),
            ..Default::default()
        };
        let (size, rounded) = capture(&mut f, rule).unwrap();
        assert_eq!(size, Size::from((100, 100)));
        let (_, square) = capture(
            &mut f,
            WindowScreenshotRule {
                clip_to_geometry: Some(false),
                ..rule
            },
        )
        .unwrap();
        for i in [0, 99, 9900, 9999] {
            assert_eq!(rounded[i * 4 + 3], 0);
            assert_eq!(square[i * 4 + 3], 255);
        }
        let (_, padded) = capture(
            &mut f,
            WindowScreenshotRule {
                padding_background: Some("#ff0000".parse().unwrap()),
                padding: Some("4.".parse().unwrap()),
                ..rule
            },
        )
        .unwrap();
        assert_eq!(padded.as_chunks::<4>().0[4 * 108 + 4], [255, 0, 0, 255]);
        let center = 4 * 5050;
        assert_eq!(rounded[center + 3], 255);
        assert_eq!(&rounded[center..center + 4], &square[center..center + 4]);
    }
}

#[test]
fn rounded_padding_fills_corners_without_showing_through_the_window() {
    let mut f = set_up(Config::parse_mem("window-rule { geometry-corner-radius 16; }").unwrap());
    f.niri_complete_animations();
    for (background, alpha) in [("transparent", 0), ("#00000080", 128)] {
        for padding in ["#ff0000", "desktop"] {
            let rule = WindowScreenshotRule {
                window_background: Some(background.parse().unwrap()),
                clip_to_geometry: Some(true),
                padding: Some("4.".parse().unwrap()),
                padding_background: Some(padding.parse().unwrap()),
                ..Default::default()
            };
            let (size, pixels) = capture(&mut f, rule).unwrap();
            assert_eq!(size, Size::from((108, 108)));
            let pixels = pixels.as_chunks::<4>().0;
            assert_eq!(pixels[0][3], 255);
            for y in [4, 103] {
                for x in [4, 103] {
                    assert_eq!(pixels[y * 108 + x], pixels[0], "{background} / {padding}");
                }
            }
            assert_eq!(pixels[54 * 108 + 54][3], alpha);
        }
    }
}

#[test]
fn rounded_capture_keeps_opaque_edges_at_fractional_scale() {
    let mut f = set_up(
        Config::parse_mem(
            r#"
        output "headless-1" { scale 1.25; }
        window-rule { geometry-corner-radius 16; }
    "#,
        )
        .unwrap(),
    );
    f.niri_complete_animations();
    let (size, pixels) = capture(
        &mut f,
        WindowScreenshotRule {
            window_background: Some("#0000ff".parse().unwrap()),
            padding_background: Some("#ff0000".parse().unwrap()),
            clip_to_geometry: Some(true),
            padding: Some("4.".parse().unwrap()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(size, Size::from((135, 135)));
    let pixels = pixels.as_chunks::<4>().0;
    assert!(pixels.iter().all(|p| p[3] == 255));
    assert_eq!(pixels[5 * 135 + 5], [255, 0, 0, 255]);
    assert_eq!(pixels[5 * 135 + 67], [0, 0, 255, 255]);
    assert!(pixels.iter().any(|p| p[0] > 0 && p[2] > 0));
}

#[test]
fn padding_preserves_window_transparency() {
    let mut f = set_up_with_border(6.);
    let (size, pixels) = capture(
        &mut f,
        WindowScreenshotRule {
            padding: Some(ScreenshotPadding {
                top: 18.,
                right: 24.,
                bottom: 30.,
                left: 12.,
            }),
            padding_background: Some(ScreenshotBackground::Color(Color::from_rgba8_unpremul(
                255, 0, 0, 128,
            ))),
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(size, Size::from((136, 148)));
    let (pixels, remainder) = pixels.as_chunks::<4>();
    assert!(remainder.is_empty());
    assert_eq!(pixels.len(), 136 * 148);
    for (i, pixel) in pixels.iter().enumerate() {
        let (x, y) = (i % 136, i / 136);
        let expected = if (12..112).contains(&x) && (18..118).contains(&y) {
            [0, 0, 0, 0]
        } else {
            [128, 0, 0, 128]
        };
        assert_eq!(*pixel, expected, "at ({x}, {y})");
    }
}

#[test]
fn desktop_padding_is_only_outside_the_window() {
    let mut f = set_up_with_border(6.);
    let (size, pixels) = capture(
        &mut f,
        WindowScreenshotRule {
            padding: Some("4.".parse().unwrap()),
            padding_background: Some(ScreenshotBackground::Desktop),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(size, Size::from((108, 108)));
    assert_eq!(pixels[3], 255);
    assert_eq!(pixels[4 * (54 * 108 + 54) + 3], 0);
}

#[test]
fn shadow_respects_the_content_box_and_border() {
    let mut f = set_up_with_border(6.);
    let rule = WindowScreenshotRule {
        include_shadows: Some(true),
        ..Default::default()
    };
    let (size, pixels) = capture(&mut f, rule).unwrap();
    assert!(size.w > 112 && size.h > 112);
    assert!(pixels.as_chunks::<4>().0.iter().any(|pixel| pixel[3] != 0));
    let center = (size.h / 2 * size.w + size.w / 2) as usize;
    assert_eq!(pixels[center * 4 + 3], 0);

    let (filled_size, pixels) = capture(
        &mut f,
        WindowScreenshotRule {
            window_background: Some(ScreenshotBackground::Color(Color::from_rgba8_unpremul(
                255, 255, 255, 255,
            ))),
            ..rule
        },
    )
    .unwrap();
    assert_eq!(filled_size, size);
    // The default shadow offset is (0, 5). A border must not shift the window within it.
    let x = (size.w - 100) / 2;
    let y = (size.h - 100) / 2 - 5;
    let red = |x, y| pixels[((y * size.w + x) * 4) as usize];
    assert_eq!(red(x - 1, y), 0);
    assert_eq!(red(x, y - 1), 0);
    assert_eq!(red(x, y), 255);
    assert_eq!(red(x + 99, y + 99), 255);
}

#[test]
fn expanded_window_has_no_shadow_padding() {
    use smithay::reexports::wayland_protocols::xdg::shell::client::xdg_toplevel::State;

    for mode in [State::Fullscreen, State::Maximized] {
        let mut f = set_up_with_border(6.);
        let client = f.state.clients[0].id;
        let surface = f.client(client).state.windows[0].surface.clone();
        let window = f.client(client).window(&surface);
        if mode == State::Fullscreen {
            window.set_fullscreen(None);
        } else {
            window.set_maximized();
        }
        f.double_roundtrip(client);

        let window = f.client(client).window(&surface);
        let (_, configure) = window.configures_received.last().unwrap();
        assert!(configure.states.contains(&mode));
        let (width, height) = configure.size;
        let buffer = window
            .spbm
            .create_u32_rgba_buffer(u32::MAX, 0, 0, u32::MAX, &window.qh, ());
        window.surface.attach(Some(&buffer), 0, 0);
        window.set_size(width.try_into().unwrap(), height.try_into().unwrap());
        window.ack_last_and_commit();
        f.double_roundtrip(client);
        f.niri_complete_animations();

        let (size, pixels) = capture(
            &mut f,
            WindowScreenshotRule {
                include_shadows: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(size, Size::from((width, height)), "{mode:?}");
        assert_eq!(pixels.len(), (width * height * 4) as usize);
        assert!(
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| *px == [255, 0, 0, 255]),
            "{mode:?}"
        );
    }
}

#[test]
fn transparent_shadow_has_no_shadow_padding() {
    let mut config = Config::default();
    config.layout.shadow.on = true;
    config.layout.shadow.color = "#ff000000".parse().unwrap();
    let mut f = set_up(config);
    let (size, pixels) = capture(
        &mut f,
        WindowScreenshotRule {
            include_shadows: Some(true),
            window_background: Some("#0000ff".parse().unwrap()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(size, Size::from((100, 100)));
    assert_eq!(pixels.len(), 100 * 100 * 4);
    assert!(pixels
        .as_chunks::<4>()
        .0
        .iter()
        .all(|px| *px == [0, 0, 255, 255]));
}

#[test]
fn inactive_shadow_color_changes_the_crop() {
    let rule = WindowScreenshotRule {
        include_shadows: Some(true),
        ..Default::default()
    };
    for (active, inactive) in [
        ("#ff0000", "#00ff00"),
        ("#ff0000", "transparent"),
        ("transparent", "#00ff00"),
    ] {
        let mut config = Config::default();
        config.layout.shadow.on = true;
        config.layout.shadow.softness = 0.;
        config.layout.shadow.spread = 5.;
        config.layout.shadow.color = active.parse().unwrap();
        config.layout.shadow.inactive_color = Some(inactive.parse().unwrap());
        let mut f = set_up(config);
        f.niri_complete_animations();

        f.niri_focus_output(2);
        let (size, pixels) = capture(&mut f, rule).unwrap();
        if inactive == "transparent" {
            assert_eq!(size, Size::from((100, 100)));
        } else {
            assert_eq!(size, Size::from((110, 110)));
            let left = 4 * (50 * 110 + 2);
            assert_eq!(&pixels[left..left + 4], &[0, 255, 0, 255]);
        }
    }
}

#[test]
fn desktop_capture_after_unplug_during_move() {
    let mut f = set_up(Config::default());
    f.niri_complete_animations();
    let output = f.niri_output(1);
    let layout = &mut f.niri().layout;
    let window = layout.focus().unwrap().window.clone();
    assert!(layout.interactive_move_begin(window.clone(), &output, (60., 60.).into()));
    assert!(layout.interactive_move_update(
        &window,
        (400., 0.).into(),
        output.clone(),
        (460., 60.).into(),
    ));
    assert!(layout.interactive_move_is_moving());
    f.niri().remove_output(&output);
    let rule = WindowScreenshotRule {
        window_background: Some(ScreenshotBackground::Desktop),
        ..Default::default()
    };
    let state = f.niri_state();
    // The capture request still holds the old output even if the window was moved.
    let mapped = state.niri.layout.windows().next().unwrap().1;
    let error = state
        .backend
        .with_primary_renderer(|renderer| {
            state
                .niri
                .render_window_screenshot(renderer, &output, mapped, false, rule)
        })
        .unwrap()
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "cannot capture a window on a disconnected output"
    );
}

#[test]
fn wallpaper_origin_tracks_window_geometry() {
    let mut f = set_up_with_border(6.);
    let output = f.niri_output(1);
    let other = f.niri_output(2);
    let window = f.niri().layout.windows().next().unwrap().1.window.clone();
    f.niri_complete_animations();

    let layout = &mut f.niri().layout;
    let tiled = layout
        .active_workspace()
        .unwrap()
        .active_window_visual_rectangle()
        .unwrap();
    assert_eq!(
        layout.window_pos_in_wallpaper(&output, &window),
        Some(tiled.loc)
    );
    assert_eq!(layout.window_pos_in_wallpaper(&other, &window), None);

    layout.toggle_window_floating(None);
    f.niri_complete_animations();
    let layout = &mut f.niri().layout;
    let floating = layout
        .active_workspace()
        .unwrap()
        .active_window_visual_rectangle()
        .unwrap();
    assert_eq!(
        layout.window_pos_in_wallpaper(&output, &window),
        Some(floating.loc)
    );

    let center = floating.loc + Point::from((50., 50.));
    assert!(layout.interactive_move_begin(window.clone(), &output, center));
    let cursor = Point::from((500., 400.));
    assert!(layout.interactive_move_update(&window, cursor - center, other.clone(), cursor));
    f.niri_complete_animations();
    let layout = &f.niri().layout;
    assert_eq!(layout.window_pos_in_wallpaper(&output, &window), None);
    assert_eq!(
        layout.window_pos_in_wallpaper(&other, &window),
        Some(Point::from((450., 350.)))
    );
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
fn ipc_window_style_overrides_rules_and_accepts_cli_overrides() {
    use clap::Parser as _;

    let config = Config::parse_mem(
        r##"
        screenshot { window-background "#000000"; }
        window-rule {
            screenshot { window-background "#ff0000"; padding-background "#0000ff"; }
        }
        screenshot-style "pretty" { padding 24; padding-background "#00ff00"; }
        "##,
    )
    .unwrap();
    let mut f = set_up(config);
    let dir = xshell::Shell::new().unwrap().create_temp_dir().unwrap();
    let path = dir.path().join("window.png");
    let action = |style| {
        niri_ipc::Action::try_parse_from([
            "action",
            "screenshot-window",
            "--path",
            path.to_str().unwrap(),
            "--style",
            style,
            "--padding",
            "12",
        ])
        .unwrap()
    };

    let err = ipc_action(&mut f, action("missing")).unwrap_err();
    assert!(
        err.contains(r#"unknown screenshot style "missing""#),
        "{err}"
    );
    assert!(!path.exists());

    ipc_action(&mut f, action("pretty")).unwrap();
    let png = std::fs::read(path).unwrap();
    let mut reader = png::Decoder::new(std::io::Cursor::new(png))
        .read_info()
        .unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut pixels).unwrap();
    assert_eq!((info.width, info.height), (124, 124));
    assert_eq!(&pixels[..4], &[0, 255, 0, 255]);
    let center = 4 * (62 * 124 + 62);
    assert_eq!(&pixels[center..center + 4], &[255, 0, 0, 255]);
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

#[test]
fn hidden_workspace_has_no_wallpaper_crop() {
    let mut f = set_up_with_border(6.);
    f.niri().layout.switch_workspace_down(false);
    f.niri_complete_animations();
    let id = f.niri().layout.windows().next().unwrap().1.id().get();
    let action = niri_ipc::Action::ScreenshotWindow {
        id: Some(id),
        write_to_disk: false,
        show_pointer: false,
        send_notification: true,
        path: None,
        style: None,
        window_background: Some("desktop".into()),
        padding: None,
        padding_background: None,
        blur: None,
        include_shadows: None,
        clip_to_geometry: None,
    };
    let error = ipc_action(&mut f, action).unwrap_err();
    assert_eq!(error, "cannot locate the window in its desktop wallpaper");
    let (size, _) = capture(&mut f, WindowScreenshotRule::default()).unwrap();
    assert_eq!(size, Size::from((100, 100)));
}

#[test]
fn oversized_padding_is_rejected_before_rendering() {
    let mut f = set_up_with_border(0.);
    let rule = WindowScreenshotRule {
        padding: Some("8192.".parse().unwrap()),
        ..Default::default()
    };
    let error = capture(&mut f, rule).unwrap_err();
    assert_eq!(error.to_string(), "window screenshot exceeds 64 megapixels");
}

#[test]
fn saved_png_uses_straight_alpha() {
    use std::io::Cursor;

    let mut f = set_up_with_border(6.);
    let (size, mut pixels) = capture(
        &mut f,
        WindowScreenshotRule {
            padding: Some("1.".parse().unwrap()),
            padding_background: Some("#ff000080".parse().unwrap()),
            window_background: Some("#0000ff".parse().unwrap()),
            ..Default::default()
        },
    )
    .unwrap();

    let mut encoded = Vec::new();
    crate::utils::write_png_rgba8(&mut encoded, size.w as u32, size.h as u32, &mut pixels).unwrap();
    let mut reader = png::Decoder::new(Cursor::new(encoded)).read_info().unwrap();
    let info = reader.next_frame(&mut pixels).unwrap();
    assert_eq!((info.width, info.height), (102, 102));
    assert_eq!(&pixels[..4], &[255, 0, 0, 128]);
    let center = 4 * (51 * 102 + 51);
    assert_eq!(&pixels[center..center + 4], &[0, 0, 255, 255]);
}

#[test]
fn rounding_preserves_shadow_under_translucent_background() {
    let mut f = set_up(
        Config::parse_mem(
            r##"
        layout { shadow { on; color "#00000080"; softness 0; spread 4; }; }
        window-rule { geometry-corner-radius 16; }
    "##,
        )
        .unwrap(),
    );
    f.niri_complete_animations();
    for padding in [0., 8.] {
        for clip in [false, true] {
            let (size, pixels) = capture(
                &mut f,
                WindowScreenshotRule {
                    blur: None,
                    include_shadows: Some(true),
                    window_background: Some("#ff000080".parse().unwrap()),
                    padding: Some(ScreenshotPadding {
                        top: padding,
                        right: padding,
                        bottom: padding,
                        left: padding,
                    }),
                    padding_background: Some("#ffffff".parse().unwrap()),
                    clip_to_geometry: Some(clip),
                },
            )
            .unwrap();
            let center = (size.h / 2 * size.w + size.w / 2) as usize;
            assert_eq!(
                pixels.as_chunks::<4>().0[center],
                [128, 0, 0, 192],
                "clip={clip}, padding={padding}"
            );
        }
    }
}

#[test]
fn zero_alpha_background_does_not_draw_shadow_under_the_window() {
    let mut f = set_up_with_border(6.);
    let rule = WindowScreenshotRule {
        include_shadows: Some(true),
        ..Default::default()
    };
    let (size, pixels) = capture(&mut f, rule).unwrap();
    let (other_size, other_pixels) = capture(
        &mut f,
        WindowScreenshotRule {
            window_background: Some("#ff000000".parse().unwrap()),
            ..rule
        },
    )
    .unwrap();

    assert_eq!(other_size, size);
    assert!(pixels.as_chunks::<4>().0.iter().any(|px| px[3] != 0));
    let center = 4 * (size.h as usize / 2 * size.w as usize + size.w as usize / 2);
    assert_eq!(&pixels[center..center + 4], &[0, 0, 0, 0]);
    assert_eq!(&other_pixels[center..center + 4], &[0, 0, 0, 0]);

    let (filled_size, filled) = capture(
        &mut f,
        WindowScreenshotRule {
            window_background: Some("#ff000080".parse().unwrap()),
            ..rule
        },
    )
    .unwrap();
    assert_eq!(filled_size, size);
    assert_eq!(&filled[center..center + 4], &[128, 0, 0, 192]);
}

fn paint_wallpaper(f: &mut Fixture, namespace: &str, size: (u16, u16), color: [u32; 4]) {
    use smithay::reexports::wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::Layer;
    use smithay::reexports::wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::Anchor;

    use super::client::LayerConfigureProps;

    let id = f.add_client();
    f.niri_focus_output(1);
    let layer = f
        .client(id)
        .create_layer(None, Layer::Background, namespace);
    let surface = layer.surface.clone();
    layer.set_configure_props(LayerConfigureProps {
        anchor: Some(Anchor::Top | Anchor::Left),
        size: Some((u32::from(size.0), u32::from(size.1))),
        exclusive_zone: Some(-1),
        ..Default::default()
    });
    layer.commit();
    f.double_roundtrip(id);

    let layer = f.client(id).layer(&surface);
    layer.attach_rgba_buffer(color);
    layer.set_size(size.0, size.1);
    layer.ack_last_and_commit();
    f.double_roundtrip(id);
    f.niri_complete_animations();
}

#[test]
fn desktop_capture_blurs_only_the_window_background() {
    for (blur, xray) in [(false, false), (true, false), (true, true)] {
        let mut config = Config::parse_mem(&format!(
            r##"
            layout {{ background-color "#000000"; }}
            window-rule {{ background-effect {{ blur {blur}; xray {xray}; }}; }}
            "##
        ))
        .unwrap();
        config.blur.noise = 0.;
        config.blur.saturation = 1.;
        let mut f = set_up(config);
        paint_wallpaper(&mut f, "test-wallpaper", (70, 1080), [u32::MAX; 4]);

        let rule = WindowScreenshotRule {
            padding: Some("8.".parse().unwrap()),
            padding_background: Some(ScreenshotBackground::Desktop),
            ..Default::default()
        };
        let (size, transparent) = capture(&mut f, rule).unwrap();
        assert_eq!(size, Size::from((116, 116)));
        let row = |pixels: &[u8], y: usize| {
            let start = y * 116 + 8;
            pixels.as_chunks::<4>().0[start..start + 100]
                .iter()
                .map(|p| p[0])
                .collect::<Vec<_>>()
        };
        let sharp = row(&transparent, 4);
        assert_eq!((sharp[0], sharp[99]), (255, 0));
        assert!(sharp.iter().all(|&v| v == 0 || v == 255));
        assert_eq!(transparent[4 * (58 * 116 + 58) + 3], 0);

        let (_, desktop) = capture(
            &mut f,
            WindowScreenshotRule {
                window_background: Some(ScreenshotBackground::Desktop),
                ..rule
            },
        )
        .unwrap();
        assert_eq!(row(&desktop, 4), sharp);
        let blurred = row(&desktop, 58);
        if blur {
            let edge = sharp.iter().position(|&v| v == 0).unwrap();
            assert!(blurred[edge - 1] < 255 && blurred[edge] > 0, "xray={xray}");
        } else {
            assert_eq!(blurred, sharp);
        }
    }
}

#[test]
fn screenshot_blur_is_local_to_the_capture() {
    let config = Config::parse_mem(
        r##"
        layout { background-color "#000000"; }
        blur { off; }
        window-rule { background-effect { blur false; noise 0.3; saturation 0; }; }
        screenshot {
            window-background "desktop"
            blur { on; passes 1; offset 1; noise 0; saturation 1; }
        }
        window-rule { screenshot { blur { off; }; }; }
        window-rule { screenshot { blur { passes 3; }; }; }
        binds {
            Mod+Print { screenshot-window { blur { on; }; }; }
        }
    "##,
    )
    .unwrap();
    let Some(niri_config::Action::ScreenshotWindow(bind)) = config.binds.0[0].press_action() else {
        unreachable!()
    };
    let style = bind.resolve_style(&config).unwrap();
    let mut f = set_up(config);
    paint_wallpaper(
        &mut f,
        "test-wallpaper",
        (70, 1080),
        [u32::MAX, 0, 0, u32::MAX],
    );

    let (size, sharp) = capture(&mut f, WindowScreenshotRule::default()).unwrap();
    let width = size.w as usize;
    let middle = width * (size.h as usize / 2);
    let transition_width = |pixels: &[u8]| {
        pixels.as_chunks::<4>().0[middle..middle + width]
            .iter()
            .filter(|pixel| (1..255).contains(&pixel[0]))
            .count()
    };
    assert_eq!(transition_width(&sharp), 0);
    assert_eq!(&sharp[..4], &[255, 0, 0, 255]);
    assert_eq!(&sharp[4 * width - 4..4 * width], &[0, 0, 0, 255]);

    let (_, blurred) = capture(&mut f, style).unwrap();
    let mut weak = style;
    weak.blur.as_mut().unwrap().passes = Some(1);
    let (_, weak) = capture(&mut f, weak).unwrap();
    assert!(transition_width(&weak) > 0);
    assert!(transition_width(&blurred) > transition_width(&weak));
    assert_eq!(&blurred[..4], &[255, 0, 0, 255]);

    let (_, after) = capture(&mut f, WindowScreenshotRule::default()).unwrap();
    assert_eq!(after, sharp);
}

#[test]
fn blur_parameters_alone_keep_unblurred_window_effects() {
    let config = Config::parse_mem(
        r##"
        layout { background-color "#ff0000"; }
        window-rule { background-effect { blur false; saturation 0; }; }
        screenshot { window-background "desktop"; blur { saturation 1; }; }
    "##,
    )
    .unwrap();
    let mut f = set_up(config);
    let (_, pixels) = capture(&mut f, WindowScreenshotRule::default()).unwrap();
    assert_eq!(&pixels[..4], &[54, 54, 54, 255]);
}

#[test]
fn screenshot_blur_cli_overrides_only_requested_fields() {
    use clap::Parser as _;
    use niri_config::FloatOrInt;
    use niri_ipc::Action;

    let parse = |args: &[&str]| {
        Action::try_parse_from(
            ["action", "screenshot-window"]
                .into_iter()
                .chain(args.iter().copied()),
        )
    };
    let action = parse(&["--blur-offset", "2.5", "--blur-noise", "0"]).unwrap();
    let niri_config::Action::ScreenshotWindow(capture) = action.try_into().unwrap() else {
        unreachable!()
    };
    let blur = capture
        .resolve_style(&Config::default())
        .unwrap()
        .blur
        .unwrap();
    assert!(!blur.on && !blur.off);
    assert_eq!(blur.passes, None);
    assert_eq!(blur.offset, Some(FloatOrInt(2.5)));
    assert_eq!(blur.noise, Some(FloatOrInt(0.)));
    assert_eq!(blur.saturation, None);

    assert!(parse(&["--blur-noise", "NaN"]).is_err());
    for args in [
        ["--blur-offset", "101"],
        ["--blur-noise", "1001"],
        ["--blur-saturation", "1001"],
    ] {
        assert!(niri_config::Action::try_from(parse(&args).unwrap()).is_err());
    }
}

#[test]
fn desktop_capture_in_overview_samples_workspace_wallpaper() {
    let mut f = set_up_with_border(6.);
    paint_wallpaper(
        &mut f,
        "test-wallpaper",
        (80, 1080),
        [u32::MAX, 0, 0, u32::MAX],
    );

    let rule = WindowScreenshotRule {
        window_background: Some(ScreenshotBackground::Desktop),
        ..Default::default()
    };
    let (size, normal) = capture(&mut f, rule).unwrap();
    assert_eq!(size, Size::from((100, 100)));
    assert_eq!(&normal[..4], &[255, 0, 0, 255]);
    assert_ne!(&normal[396..400], &[255, 0, 0, 255]);

    assert!(f.niri().layout.open_overview());
    f.niri_complete_animations();
    assert!(f.niri().layout.overview_zoom() < 1.);
    let (zoomed_size, overview) = capture(&mut f, rule).unwrap();
    assert_eq!(zoomed_size, size);
    assert_eq!(&overview[..4], &[255, 0, 0, 255]);
    assert_eq!(overview, normal);
}

#[test]
fn desktop_capture_keeps_backdrop_below_workspace_background() {
    let config = Config::parse_mem(
        r##"
        layout { background-color "#0000ff80"; }
        layer-rule {
            match namespace="^test-backdrop$"
            place-within-backdrop true
        }
        "##,
    )
    .unwrap();
    let mut f = set_up(config);
    paint_wallpaper(
        &mut f,
        "test-backdrop",
        (1920, 1080),
        [u32::MAX, 0, 0, u32::MAX],
    );
    let half = u32::MAX / 2 + 1;
    paint_wallpaper(&mut f, "test-wallpaper", (80, 1080), [0, half, 0, half]);

    let rule = WindowScreenshotRule {
        window_background: Some(ScreenshotBackground::Desktop),
        ..Default::default()
    };
    let matches = |actual: &[u8], expected: [u8; 4]| {
        actual[3] == expected[3]
            && actual[..3]
                .iter()
                .zip(expected)
                .all(|(a, b)| a.abs_diff(b) <= 1)
    };
    let assert_wallpaper = |pixels: &[u8]| {
        // Drawing the green layer twice would raise its channel from 128 to about 192.
        assert!(
            matches(&pixels[396..400], [127, 0, 128, 255]),
            "{:?}",
            &pixels[396..400]
        );
        assert!(
            matches(&pixels[..4], [63, 128, 64, 255]),
            "{:?}",
            &pixels[..4]
        );
    };

    let (size, pixels) = capture(&mut f, rule).unwrap();
    assert_eq!(size, Size::from((100, 100)));
    assert_wallpaper(&pixels);

    assert!(f.niri().layout.open_overview());
    f.niri_complete_animations();
    let (overview_size, overview) = capture(&mut f, rule).unwrap();
    assert_eq!(overview_size, size);
    assert_eq!(overview.len(), pixels.len());
    assert_wallpaper(&overview);
    assert!(overview
        .as_chunks::<4>()
        .0
        .iter()
        .zip(pixels.as_chunks::<4>().0)
        .all(|(a, b)| matches(a, *b)));
}
