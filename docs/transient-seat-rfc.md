# RFC: ext-transient-seat-v1 support so computer-use agents get a seat of their own

Status: proposal / draft. This document describes the motivation and design;
implementation patches and tests follow after design feedback.

## Summary

Add support for the staging `ext-transient-seat-v1` protocol, so computer-use
agents and remote-desktop clients can create a short-lived second seat, bind
`zwp_virtual_keyboard_v1` / `zwlr_virtual_pointer_v1` to it, and send clicks,
keys and scrolling to a window without touching seat0's pointer or keyboard
focus.

## Why computer use needs this

Computer-use tools work by driving real app windows in the background: taking
a screenshot, locating a control, clicking, typing and checking the result. On
Wayland every input device belongs to a seat, and niri creates one seat
(`Niri::seat` in `src/niri.rs`); its virtual keyboard and pointer managers
deliver to that same seat. As a result every agent action moves the user's
real cursor or steals their keyboard focus, which is the opposite of what
background computer use requires.

Client projects already hit this limit:

- Cua Driver's platform table marks niri as "No background input";
- Freefall's Linux client can only use AT-SPI element actions in Background
  mode on niri, with coordinate input refused;
- other Wayland automation projects run into the same wall: Wayland has no
  standard per-window input injection, and the standard way to get a second
  input target is a second seat.

`ext-transient-seat-v1` is that standard protocol. The virtual keyboard and
pointer managers already accept a `wl_seat`; the missing piece is compositor
support for a transient seat (Sway 1.10+ already implements it). Once niri
exposes it, computer-use clients can use the same mechanism: seat0 stays with
the user, and the agent's virtual devices target only the transient seat.

## Implementation sketch

- `src/niri.rs`: keep the existing seat as seat0 and track transient seats
  (seat id to `Seat<State>` + owning client) so they are removed on destroy or
  client disconnect.
- `src/handlers/transient_seat.rs` (new): implement
  `ext_transient_seat_manager_v1.create` (allocate a `wl_seat` through
  `SeatState::new_wl_seat`, reply
  `ext_transient_seat_v1.ready(global_name)` or `denied`) and `destroy`.
  Register the global and dispatch in `src/niri.rs` / `src/handlers/mod.rs`.
- `src/handlers/virtual_keyboard.rs`, `src/input/mod.rs`: route events by the
  seat a virtual keyboard/pointer was created for instead of hard-coding
  `Niri::seat`; keep keyboard focus and the virtual keyboard keymap per seat.
- `src/handlers/foreign_toplevel.rs` / IPC: when the activating client owns a
  transient seat, apply the focus change to that seat, leaving seat0 focus
  untouched.
- Tests: extend `src/tests/client.rs` and `src/tests/virtual_pointer.rs` with a
  client that creates a transient seat, creates virtual keyboard + pointer on
  the new `wl_seat`, and checks that the target window receives events while
  seat0 focus and pointer position stay unchanged.

## Compatibility

Seat0 creation and routing stay unchanged; no config changes. Creating a
transient seat can be policy-denied, in which case the compositor answers
`denied`.

## Open question

`zwlr_foreign_toplevel_handle_v1::activate` has no seat argument. The patch can
route activation from a client that owns a transient seat to that seat; an
alternative is a seat-specific focus rule or IPC action.

## Client status

Freefall's Linux client (`AgentSeatInput`) already implements the full client
handshake (transient seat, virtual keyboard/pointer bound to it, memfd keymap,
pointer and key events) and switches to it automatically once niri advertises
the global. Cua Driver and other remote-desktop/computer-use clients can use
the same standard protocol.
