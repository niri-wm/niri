use std::sync::{Arc, Mutex};

use niri_config::{Action, Bind, BoundAction, Key, Modifiers, Trigger};
use smithay::input::keyboard::{keysyms, Keysym};
use smithay::reexports::wayland_server::backend::ClientId;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};
use smithay::utils::Serial;
use smithay::wayland::{Dispatch2, GlobalDispatch2};
use xx_hotkey_manager_v1::XxHotkeyManagerV1;
use xx_hotkey_v1::XxHotkeyV1;

use super::raw::xx_hotkey::v1::server::{xx_hotkey_manager_v1, xx_hotkey_v1};
use crate::niri::ClientState;

const VERSION: u32 = 1;

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const BTN_SIDE: u32 = 0x113;
const BTN_EXTRA: u32 = 0x114;
const BTN_FORWARD: u32 = 0x115;
const BTN_BACK: u32 = 0x116;

const ALREADY_BOUND_MESSAGE: &str = "This shortcut is already bound by niri";
const REVOKED_MESSAGE: &str = "This shortcut is now bound by niri";

pub struct XxHotkeyManagerState {
    hotkeys: Vec<Hotkey>,
    next_id: u32,
}

pub struct XxHotkeyManagerGlobalData {
    filter: Box<dyn for<'c> Fn(&'c Client) -> bool + Send + Sync>,
}

pub trait XxHotkeyHandler {
    fn xx_hotkey_manager_state(&mut self) -> &mut XxHotkeyManagerState;

    /// Returns whether the compositor itself binds this key, which shadows a hotkey on it.
    fn is_bound_by_compositor(&self, key: Key) -> bool;
}

struct Hotkey {
    resource: XxHotkeyV1,
    /// Identifies this hotkey in the actions of its bind.
    ///
    /// Changes on every commit, so that a release recorded for the previous trigger can't act on
    /// the new one.
    id: u32,
    bind: Bind,
    /// Id of the press that triggered this hotkey, until the matching release.
    triggered_by: Option<u32>,
}

#[derive(Default)]
struct ManagerInfo {
    has_app_id: bool,
    committed: bool,
}

pub struct XxHotkeyManagerData {
    info: Arc<Mutex<ManagerInfo>>,
}

pub struct XxHotkeyData {
    info: Arc<Mutex<ManagerInfo>>,
    /// The described trigger, or why we can't bind it.
    pending: Mutex<Option<Result<Key, &'static str>>>,
}

impl XxHotkeyManagerState {
    pub fn new<D, F>(display: &DisplayHandle, filter: F) -> Self
    where
        D: GlobalDispatch<XxHotkeyManagerV1, XxHotkeyManagerGlobalData>,
        D: XxHotkeyHandler,
        D: 'static,
        F: for<'c> Fn(&'c Client) -> bool + Send + Sync + 'static,
    {
        let global_data = XxHotkeyManagerGlobalData {
            filter: Box::new(filter),
        };
        display.create_global::<D, XxHotkeyManagerV1, _>(VERSION, global_data);

        Self {
            hotkeys: Vec::new(),
            next_id: 0,
        }
    }

    /// Returns the binds of all bound hotkeys.
    pub fn binds(&self) -> impl Iterator<Item = &Bind> + Clone {
        self.hotkeys.iter().map(|hotkey| &hotkey.bind)
    }

    /// Returns whether any hotkey is bound to a mouse button with exactly these modifiers.
    pub fn has_mouse_bind(&self, modifiers: Modifiers) -> bool {
        self.binds()
            .any(|bind| !bind.key.trigger.is_keyboard() && bind.key.modifiers == modifiers)
    }

    /// Handles the press action of the bind with this id.
    pub fn press(&mut self, id: u32, serial: Serial, time: u32) {
        let Some(key) = self.key(id) else {
            return;
        };

        // Triggers aren't exclusive: every hotkey bound to this one fires.
        for hotkey in self.hotkeys.iter_mut().filter(|h| h.bind.key == key) {
            // A hotkey can already be held in these cases:
            // - two physical keys can trigger the same hotkey (e.g. BTN_BACK and BTN_SIDE)
            // - a client changes the hotkey while it's held, and the user presses the new one
            // In this case, don't send a second press.
            if hotkey.triggered_by.is_some() {
                continue;
            }

            hotkey.triggered_by = Some(id);
            hotkey.resource.triggered(serial.into(), time);
            hotkey.store_serial(serial);
        }
    }

    /// Handles the release action of the bind with this id.
    pub fn release(&mut self, id: u32, serial: Serial, time: u32) {
        let mut released = false;
        for hotkey in &mut self.hotkeys {
            if hotkey.triggered_by == Some(id) {
                hotkey.triggered_by = None;
                hotkey.resource.released(serial.into(), time);
                hotkey.store_serial(serial);
                released = true;
            }
        }
        if released {
            return;
        }

        // Nothing was triggered by a press, so this is a tap, which fires on release.
        let Some(key) = self.key(id).filter(|key| is_tap(*key)) else {
            return;
        };

        for hotkey in self.hotkeys.iter().filter(|h| h.bind.key == key) {
            // Don't send a tap if the hotkey is still pressed, which can happen when the hotkey
            // changes (see comment in press()).
            if hotkey.triggered_by.is_some() {
                continue;
            }

            hotkey.resource.triggered(serial.into(), time);
            hotkey.resource.released(serial.into(), time);
            hotkey.store_serial(serial);
        }
    }

    /// Revokes the hotkeys whose key the compositor now binds itself.
    pub fn revoke_bound_by_compositor(&mut self, is_bound: impl Fn(Key) -> bool) {
        self.hotkeys.retain(|hotkey| {
            if !is_bound(hotkey.bind.key) {
                return true;
            }

            hotkey.resource.revoked(REVOKED_MESSAGE.to_owned());
            false
        });
    }

    fn key(&self, id: u32) -> Option<Key> {
        let hotkey = self.hotkeys.iter().find(|hotkey| hotkey.id == id)?;
        Some(hotkey.bind.key)
    }
}

impl Hotkey {
    fn store_serial(&self, serial: Serial) {
        if let Some(client) = self.resource.client() {
            let data = client.get_data::<ClientState>().unwrap();
            data.store_xx_hotkey_serial(serial);
        }
    }
}

impl<D> GlobalDispatch2<XxHotkeyManagerV1, D> for XxHotkeyManagerGlobalData
where
    D: Dispatch<XxHotkeyManagerV1, XxHotkeyManagerData>,
    D: XxHotkeyHandler,
    D: 'static,
{
    fn bind(
        &self,
        _state: &mut D,
        _handle: &DisplayHandle,
        _client: &Client,
        manager: New<XxHotkeyManagerV1>,
        data_init: &mut DataInit<'_, D>,
    ) {
        let data = XxHotkeyManagerData {
            info: Arc::new(Mutex::new(ManagerInfo::default())),
        };
        data_init.init(manager, data);
    }

    fn can_view(&self, client: &Client) -> bool {
        (self.filter)(client)
    }
}

impl<D> Dispatch2<XxHotkeyManagerV1, D> for XxHotkeyManagerData
where
    D: Dispatch<XxHotkeyV1, XxHotkeyData>,
    D: XxHotkeyHandler,
    D: 'static,
{
    fn request(
        &self,
        _state: &mut D,
        _client: &Client,
        resource: &XxHotkeyManagerV1,
        request: <XxHotkeyManagerV1 as Resource>::Request,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            xx_hotkey_manager_v1::Request::SetAppId { app_id } => {
                let mut info = self.info.lock().unwrap();
                if app_id.is_empty() || info.has_app_id || info.committed {
                    resource.post_error(
                        xx_hotkey_manager_v1::Error::InvalidAppId,
                        "app_id must be non-empty and set once before the first commit",
                    );
                    return;
                }
                info.has_app_id = true;
            }
            xx_hotkey_manager_v1::Request::CreateHotkey { id } => {
                let data = XxHotkeyData {
                    info: self.info.clone(),
                    pending: Mutex::new(None),
                };
                data_init.init(id, data);
            }
            xx_hotkey_manager_v1::Request::Destroy => (),
        }
    }
}

impl<D> Dispatch2<XxHotkeyV1, D> for XxHotkeyData
where
    D: XxHotkeyHandler,
    D: 'static,
{
    fn request(
        &self,
        state: &mut D,
        _client: &Client,
        resource: &XxHotkeyV1,
        request: <XxHotkeyV1 as Resource>::Request,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        let mut pending = self.pending.lock().unwrap();

        match request {
            // We don't show the description anywhere.
            xx_hotkey_v1::Request::SetDescription { .. } => (),
            // We only have one seat.
            xx_hotkey_v1::Request::SetSeat { .. } => (),
            xx_hotkey_v1::Request::SetKeyTrigger { keysym, modifiers } => {
                if keysym == keysyms::KEY_NoSymbol {
                    resource.post_error(xx_hotkey_v1::Error::InvalidTrigger, "invalid trigger");
                    return;
                }

                let Some(modifiers) = parse_modifiers(modifiers.into()) else {
                    resource.post_error(
                        xx_hotkey_v1::Error::InvalidTrigger,
                        "invalid trigger modifiers",
                    );
                    return;
                };

                // The protocol evaluates modifiers before the press, binds match them after it.
                let trigger = Trigger::Keysym(fold_keypad(Keysym::new(keysym)));
                let modifiers = modifiers | trigger.implied_modifier();
                *pending = Some(Ok(Key { trigger, modifiers }));
            }
            xx_hotkey_v1::Request::SetButtonTrigger { button, modifiers } => {
                let Some(modifiers) = parse_modifiers(modifiers.into()) else {
                    resource.post_error(
                        xx_hotkey_v1::Error::InvalidTrigger,
                        "invalid trigger modifiers",
                    );
                    return;
                };

                let trigger = match button {
                    BTN_LEFT => Ok(Trigger::MouseLeft),
                    BTN_RIGHT => Ok(Trigger::MouseRight),
                    BTN_MIDDLE => Ok(Trigger::MouseMiddle),
                    // Treat these pairs as equal as they depend on the mouse.
                    // This behavior matches Smithay, winit, Chromium.
                    BTN_BACK | BTN_SIDE => Ok(Trigger::MouseBack),
                    BTN_FORWARD | BTN_EXTRA => Ok(Trigger::MouseForward),
                    _ => Err("This mouse button is not supported"),
                };
                *pending = Some(trigger.map(|trigger| Key { trigger, modifiers }));
            }
            xx_hotkey_v1::Request::Commit => {
                let Some(key) = *pending else {
                    resource.post_error(xx_hotkey_v1::Error::NoTrigger, "no trigger was set");
                    return;
                };

                self.info.lock().unwrap().committed = true;

                let key = match key.and_then(check_key) {
                    Ok(key) => key,
                    Err(message) => {
                        let reason = xx_hotkey_v1::DenyReason::NotPermitted;
                        resource.denied(reason, message.to_owned());
                        return;
                    }
                };

                if state.is_bound_by_compositor(key) {
                    let reason = xx_hotkey_v1::DenyReason::AlreadyBound;
                    resource.denied(reason, ALREADY_BOUND_MESSAGE.to_owned());
                    return;
                }

                let state = state.xx_hotkey_manager_state();

                // If this ever wraps around and shadows an existing hotkey, it won't really break
                // anything, this new hotkey just won't be able to trigger.
                let id = state.next_id;
                state.next_id = state.next_id.wrapping_add(1);

                let bind = make_bind(key, id);
                let hotkeys = &mut state.hotkeys;
                if let Some(hotkey) = hotkeys.iter_mut().find(|h| h.resource == *resource) {
                    // Replacing the ID here is fine even for a held bind:
                    // the release will be delivered because the old ID is stored in triggered_by.
                    hotkey.id = id;
                    hotkey.bind = bind;
                } else {
                    hotkeys.push(Hotkey {
                        resource: resource.clone(),
                        id,
                        bind,
                        triggered_by: None,
                    });
                }

                resource.bound();
            }
            xx_hotkey_v1::Request::Destroy => (),
        }
    }

    fn destroyed(&self, state: &mut D, _client: ClientId, resource: &XxHotkeyV1) {
        let hotkeys = &mut state.xx_hotkey_manager_state().hotkeys;
        hotkeys.retain(|hotkey| hotkey.resource != *resource);
    }
}

fn make_bind(key: Key, id: u32) -> Bind {
    let action = if is_tap(key) {
        // A release bind is what a tap is: it passes the key through, and other presses cancel it.
        BoundAction::Release(Action::XxHotkeyRelease(id))
    } else {
        BoundAction::Both {
            press: Action::XxHotkeyPress(id),
            release: Action::XxHotkeyRelease(id),
        }
    };

    Bind {
        key,
        action,
        repeat: false,
        pass_through: None,
        cooldown: None,
        allow_when_locked: false,
        allow_inhibiting: true,
        hotkey_overlay_title: None,
        sensitivity: None,
        natural_scroll: false,
    }
}

fn is_tap(key: Key) -> bool {
    key.trigger.is_modifier()
}

// The policy suggested by the protocol, except that every mouse button needs a modifier.
fn check_key(key: Key) -> Result<Key, &'static str> {
    if is_tap(key) {
        return Ok(key);
    }

    if let Trigger::Keysym(keysym) = key.trigger {
        if keysym.is_modifier_key() {
            return Err("Only Shift, Ctrl, Alt, Super and ISO level shift keys can be tapped");
        }
    }

    if key
        .modifiers
        .intersects(Modifiers::CTRL | Modifiers::ALT | Modifiers::SUPER)
    {
        return Ok(key);
    }

    match key.trigger {
        Trigger::Keysym(keysym)
            if (keysyms::KEY_KP_Space..=keysyms::KEY_KP_Equal).contains(&keysym.raw()) =>
        {
            Ok(key)
        }
        Trigger::Keysym(keysym)
            if (keysyms::KEY_dead_grave..=keysyms::KEY_dead_longsolidusoverlay)
                .contains(&keysym.raw())
                || keysym == Keysym::Multi_key
                || keysym.key_char().is_some() =>
        {
            Err("Ctrl, Alt or Super is required for keys that produce text")
        }
        Trigger::Keysym(_) => Ok(key),
        _ => Err("Ctrl, Alt or Super is required for mouse buttons"),
    }
}

// Num Lock must not affect matching, but it selects one of two keysyms per numeric keypad key.
// Binds match the first level keysym regardless of Num Lock, so bind that one.
fn fold_keypad(keysym: Keysym) -> Keysym {
    let raw = match keysym.raw() {
        keysyms::KEY_KP_0 => keysyms::KEY_KP_Insert,
        keysyms::KEY_KP_1 => keysyms::KEY_KP_End,
        keysyms::KEY_KP_2 => keysyms::KEY_KP_Down,
        keysyms::KEY_KP_3 => keysyms::KEY_KP_Next,
        keysyms::KEY_KP_4 => keysyms::KEY_KP_Left,
        keysyms::KEY_KP_5 => keysyms::KEY_KP_Begin,
        keysyms::KEY_KP_6 => keysyms::KEY_KP_Right,
        keysyms::KEY_KP_7 => keysyms::KEY_KP_Home,
        keysyms::KEY_KP_8 => keysyms::KEY_KP_Up,
        keysyms::KEY_KP_9 => keysyms::KEY_KP_Prior,
        keysyms::KEY_KP_Decimal => keysyms::KEY_KP_Delete,
        raw => raw,
    };
    Keysym::new(raw)
}

fn parse_modifiers(bits: u32) -> Option<Modifiers> {
    use xx_hotkey_manager_v1::Modifiers as M;

    let mods = M::from_bits(bits)?;
    let mut out = Modifiers::empty();
    if mods.contains(M::Shift) {
        out |= Modifiers::SHIFT;
    }
    if mods.contains(M::Ctrl) {
        out |= Modifiers::CTRL;
    }
    if mods.contains(M::Alt) {
        out |= Modifiers::ALT;
    }
    if mods.contains(M::Super) {
        out |= Modifiers::SUPER;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(raw: u32, modifiers: Modifiers) -> Key {
        let trigger = Trigger::Keysym(Keysym::new(raw));
        Key {
            trigger,
            modifiers: modifiers | trigger.implied_modifier(),
        }
    }

    fn button(trigger: Trigger, modifiers: Modifiers) -> Key {
        Key { trigger, modifiers }
    }

    #[test]
    fn trigger_policy() {
        assert!(check_key(key(keysyms::KEY_k, Modifiers::SUPER)).is_ok());
        assert!(check_key(key(keysyms::KEY_space, Modifiers::CTRL)).is_ok());
        assert!(check_key(key(keysyms::KEY_F5, Modifiers::empty())).is_ok());
        assert!(check_key(key(keysyms::KEY_XF86AudioPlay, Modifiers::empty())).is_ok());
        assert!(check_key(key(keysyms::KEY_KP_1, Modifiers::empty())).is_ok());
        assert!(check_key(key(keysyms::KEY_KP_End, Modifiers::empty())).is_ok());

        assert!(check_key(key(keysyms::KEY_k, Modifiers::empty())).is_err());
        assert!(check_key(key(keysyms::KEY_k, Modifiers::SHIFT)).is_err());
        assert!(check_key(key(keysyms::KEY_Return, Modifiers::empty())).is_err());
        assert!(check_key(key(keysyms::KEY_dead_grave, Modifiers::empty())).is_err());
        assert!(check_key(key(keysyms::KEY_Multi_key, Modifiers::empty())).is_err());
        assert!(check_key(key(keysyms::KEY_Super_L, Modifiers::empty())).is_ok());
        assert!(check_key(key(keysyms::KEY_Shift_L, Modifiers::CTRL)).is_ok());
        assert!(check_key(key(keysyms::KEY_ISO_Level3_Shift, Modifiers::empty())).is_ok());
        assert!(check_key(key(keysyms::KEY_Caps_Lock, Modifiers::empty())).is_err());
        assert!(check_key(key(keysyms::KEY_ISO_Next_Group, Modifiers::SHIFT)).is_err());

        assert!(check_key(button(Trigger::MouseLeft, Modifiers::SUPER)).is_ok());
        assert!(check_key(button(Trigger::MouseBack, Modifiers::ALT)).is_ok());
        assert!(check_key(button(Trigger::MouseBack, Modifiers::empty())).is_err());
        assert!(check_key(button(Trigger::MouseLeft, Modifiers::empty())).is_err());
        assert!(check_key(button(Trigger::MouseRight, Modifiers::SHIFT)).is_err());
    }
}
