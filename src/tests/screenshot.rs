use super::*;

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
