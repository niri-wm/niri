use std::cell::RefCell;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::str::FromStr;

use knuffel::errors::DecodeError;
use knuffel::DecodeScalar;
use miette::miette;
use smithay::input::keyboard::{keysyms, Keysym, XkbConfig};
use smithay::reexports::input;

use crate::binds::Modifiers;
use crate::utils::{expand_home_path, Flag, MergeWith, Percent};
use crate::{FloatOrInt, Includes};

#[derive(Debug, Default, PartialEq)]
pub struct Input {
    pub keyboard: Keyboard,
    pub touchpad: Touchpad,
    pub mouse: Mouse,
    pub trackpoint: Trackpoint,
    pub trackball: Trackball,
    pub tablet: Tablet,
    pub touch: Touch,
    pub disable_power_key_handling: bool,
    pub warp_mouse_to_focus: Option<WarpMouseToFocus>,
    pub focus_follows_mouse: Option<FocusFollowsMouse>,
    pub workspace_auto_back_and_forth: bool,
    pub mod_key: Option<ModKey>,
    pub mod_key_nested: Option<ModKey>,
}

#[derive(knuffel::Decode, Debug, Default, PartialEq)]
pub struct InputPart {
    #[knuffel(child)]
    pub keyboard: Option<KeyboardPart>,
    #[knuffel(child)]
    pub touchpad: Option<Touchpad>,
    #[knuffel(child)]
    pub mouse: Option<Mouse>,
    #[knuffel(child)]
    pub trackpoint: Option<Trackpoint>,
    #[knuffel(child)]
    pub trackball: Option<Trackball>,
    #[knuffel(child)]
    pub tablet: Option<Tablet>,
    #[knuffel(child)]
    pub touch: Option<Touch>,
    #[knuffel(child)]
    pub disable_power_key_handling: Option<Flag>,
    #[knuffel(child)]
    pub warp_mouse_to_focus: Option<WarpMouseToFocus>,
    #[knuffel(child)]
    pub focus_follows_mouse: Option<FocusFollowsMouse>,
    #[knuffel(child)]
    pub workspace_auto_back_and_forth: Option<Flag>,
    #[knuffel(child, unwrap(argument, str))]
    pub mod_key: Option<ModKey>,
    #[knuffel(child, unwrap(argument, str))]
    pub mod_key_nested: Option<ModKey>,
}

impl MergeWith<InputPart> for Input {
    fn merge_with(&mut self, part: &InputPart) {
        merge!(
            (self, part),
            keyboard,
            disable_power_key_handling,
            workspace_auto_back_and_forth,
        );

        merge_clone!(
            (self, part),
            touchpad,
            mouse,
            trackpoint,
            trackball,
            tablet,
            touch,
        );

        merge_clone_opt!(
            (self, part),
            warp_mouse_to_focus,
            focus_follows_mouse,
            mod_key,
            mod_key_nested,
        );
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Keyboard {
    pub xkb: Xkb,
    pub repeat_delay: u16,
    pub repeat_rate: u8,
    pub track_layout: TrackLayout,
    pub numlock: bool,
}

impl Default for Keyboard {
    fn default() -> Self {
        Self {
            xkb: Default::default(),
            // The defaults were chosen to match wlroots and sway.
            repeat_delay: 600,
            repeat_rate: 25,
            track_layout: Default::default(),
            numlock: Default::default(),
        }
    }
}

#[derive(knuffel::Decode, Debug, PartialEq, Eq)]
pub struct KeyboardPart {
    #[knuffel(child)]
    pub xkb: Option<Xkb>,
    #[knuffel(child, unwrap(argument))]
    pub repeat_delay: Option<u16>,
    #[knuffel(child, unwrap(argument))]
    pub repeat_rate: Option<u8>,
    #[knuffel(child, unwrap(argument))]
    pub track_layout: Option<TrackLayout>,
    #[knuffel(child)]
    pub numlock: Option<Flag>,
}

impl MergeWith<KeyboardPart> for Keyboard {
    fn merge_with(&mut self, part: &KeyboardPart) {
        merge_clone!((self, part), xkb, repeat_delay, repeat_rate, track_layout);
        merge!((self, part), numlock);
    }
}

#[derive(knuffel::Decode, Debug, Default, PartialEq, Eq, Clone)]
pub struct Xkb {
    #[knuffel(child, unwrap(argument), default)]
    pub rules: String,
    #[knuffel(child, unwrap(argument), default)]
    pub model: String,
    #[knuffel(child, unwrap(argument), default)]
    pub layout: String,
    #[knuffel(child, unwrap(argument), default)]
    pub variant: String,
    #[knuffel(child, unwrap(argument))]
    pub options: Option<String>,
    #[knuffel(child, unwrap(argument))]
    pub file: Option<XkbFile>,
}

impl Xkb {
    pub fn to_xkb_config(&self) -> XkbConfig<'_> {
        XkbConfig {
            rules: &self.rules,
            model: &self.model,
            layout: &self.layout,
            variant: &self.variant,
            options: self.options.clone(),
        }
    }
}

#[derive(PartialEq, Eq, Clone, Debug)]
pub struct XkbFile(pub Option<String>);

#[derive(knuffel::DecodeScalar, Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum TrackLayout {
    /// The layout change is global.
    #[default]
    Global,
    /// The layout change is window local.
    Window,
}

#[derive(knuffel::Decode, Debug, Clone, PartialEq)]
pub struct AccelProfileCurve {
    #[knuffel(child, unwrap(argument))]
    pub step: f64,
    #[knuffel(child, unwrap(arguments))]
    pub points: Vec<f64>,
}

#[derive(knuffel::Decode, Debug, Default, Clone, Copy, PartialEq)]
pub struct ScrollFactor {
    #[knuffel(argument)]
    pub base: Option<FloatOrInt<0, 100>>,
    #[knuffel(property)]
    pub horizontal: Option<FloatOrInt<-100, 100>>,
    #[knuffel(property)]
    pub vertical: Option<FloatOrInt<-100, 100>>,
}

impl ScrollFactor {
    pub fn h_v_factors(&self) -> (f64, f64) {
        let base_value = self.base.map(|f| f.0).unwrap_or(1.0);
        let h = self.horizontal.map(|f| f.0).unwrap_or(base_value);
        let v = self.vertical.map(|f| f.0).unwrap_or(base_value);
        (h, v)
    }
}

#[derive(knuffel::Decode, Debug, Default, Clone, PartialEq)]
pub struct Touchpad {
    #[knuffel(child)]
    pub off: bool,
    #[knuffel(child)]
    pub tap: bool,
    #[knuffel(child)]
    pub dwt: bool,
    #[knuffel(child)]
    pub dwtp: bool,
    #[knuffel(child, unwrap(argument))]
    pub drag: Option<bool>,
    #[knuffel(child)]
    pub drag_lock: bool,
    #[knuffel(child)]
    pub natural_scroll: bool,
    #[knuffel(child, unwrap(argument, str))]
    pub click_method: Option<ClickMethod>,
    #[knuffel(child, unwrap(argument), default)]
    pub accel_speed: FloatOrInt<-1, 1>,
    #[knuffel(child)]
    pub accel_profile: Option<AccelProfile>,
    #[knuffel(child, unwrap(argument, str))]
    pub scroll_method: Option<ScrollMethod>,
    #[knuffel(child, unwrap(argument))]
    pub scroll_button: Option<u32>,
    #[knuffel(child)]
    pub scroll_button_lock: bool,
    #[knuffel(child, unwrap(argument, str))]
    pub tap_button_map: Option<TapButtonMap>,
    #[knuffel(child)]
    pub left_handed: bool,
    #[knuffel(child)]
    pub disabled_on_external_mouse: bool,
    #[knuffel(child)]
    pub middle_emulation: bool,
    #[knuffel(child)]
    pub scroll_factor: Option<ScrollFactor>,
    #[knuffel(child, unwrap(argument))]
    pub pinch_sensitivity: Option<FloatOrInt<0, 100>>,
}

#[derive(knuffel::Decode, Debug, Default, Clone, PartialEq)]
pub struct Mouse {
    #[knuffel(child)]
    pub off: bool,
    #[knuffel(child)]
    pub natural_scroll: bool,
    #[knuffel(child, unwrap(argument), default)]
    pub accel_speed: FloatOrInt<-1, 1>,
    #[knuffel(child)]
    pub accel_profile: Option<AccelProfile>,
    #[knuffel(child, unwrap(argument, str))]
    pub scroll_method: Option<ScrollMethod>,
    #[knuffel(child, unwrap(argument))]
    pub scroll_button: Option<u32>,
    #[knuffel(child)]
    pub scroll_button_lock: bool,
    #[knuffel(child)]
    pub left_handed: bool,
    #[knuffel(child)]
    pub middle_emulation: bool,
    #[knuffel(child)]
    pub scroll_factor: Option<ScrollFactor>,
}

#[derive(knuffel::Decode, Debug, Default, Clone, PartialEq)]
pub struct Trackpoint {
    #[knuffel(child)]
    pub off: bool,
    #[knuffel(child)]
    pub natural_scroll: bool,
    #[knuffel(child, unwrap(argument), default)]
    pub accel_speed: FloatOrInt<-1, 1>,
    #[knuffel(child)]
    pub accel_profile: Option<AccelProfile>,
    #[knuffel(child, unwrap(argument, str))]
    pub scroll_method: Option<ScrollMethod>,
    #[knuffel(child, unwrap(argument))]
    pub scroll_button: Option<u32>,
    #[knuffel(child)]
    pub scroll_button_lock: bool,
    #[knuffel(child)]
    pub left_handed: bool,
    #[knuffel(child)]
    pub middle_emulation: bool,
}

#[derive(knuffel::Decode, Debug, Default, Clone, PartialEq)]
pub struct Trackball {
    #[knuffel(child)]
    pub off: bool,
    #[knuffel(child)]
    pub natural_scroll: bool,
    #[knuffel(child, unwrap(argument), default)]
    pub accel_speed: FloatOrInt<-1, 1>,
    #[knuffel(child)]
    pub accel_profile: Option<AccelProfile>,
    #[knuffel(child, unwrap(argument, str))]
    pub scroll_method: Option<ScrollMethod>,
    #[knuffel(child, unwrap(argument))]
    pub scroll_button: Option<u32>,
    #[knuffel(child)]
    pub scroll_button_lock: bool,
    #[knuffel(child)]
    pub left_handed: bool,
    #[knuffel(child)]
    pub middle_emulation: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClickMethod {
    Clickfinger,
    ButtonAreas,
}

impl From<ClickMethod> for input::ClickMethod {
    fn from(value: ClickMethod) -> Self {
        match value {
            ClickMethod::Clickfinger => Self::Clickfinger,
            ClickMethod::ButtonAreas => Self::ButtonAreas,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum AccelProfile {
    Adaptive,
    Flat,
    Custom(AccelProfileCurve),
}

impl<S: knuffel::traits::ErrorSpan> knuffel::Decode<S> for AccelProfile {
    fn decode_node(
        node: &knuffel::ast::SpannedNode<S>,
        ctx: &mut knuffel::decode::Context<S>,
    ) -> Result<Self, DecodeError<S>> {
        if let Some(type_name) = &node.type_name {
            ctx.emit_error(DecodeError::unexpected(
                type_name,
                "type name",
                "no type name expected for this node",
            ));
        }

        for name in node.properties.keys() {
            ctx.emit_error(DecodeError::unexpected(
                name,
                "property",
                format!("unexpected property `{}`", name.escape_default()),
            ));
        }

        let mut arguments = node.arguments.iter();
        let Some(argument) = arguments.next() else {
            return Err(DecodeError::missing(
                node,
                "argument `accel profile` is required",
            ));
        };
        let profile: String = knuffel::traits::DecodeScalar::decode(argument, ctx)?;

        if let Some(surplus) = arguments.next() {
            ctx.emit_error(DecodeError::unexpected(
                &surplus.literal,
                "argument",
                "unexpected argument",
            ));
        }

        match profile.as_str() {
            "adaptive" | "flat" => {
                for child in node.children() {
                    ctx.emit_error(DecodeError::unexpected(
                        child,
                        "node",
                        format!(
                            "node `{}` is not allowed inside `accel-profile \"{profile}\"`",
                            child.node_name.escape_default()
                        ),
                    ));
                }
                if profile == "adaptive" {
                    Ok(Self::Adaptive)
                } else {
                    Ok(Self::Flat)
                }
            }
            "custom" => {
                let children: &[knuffel::ast::SpannedNode<S>] =
                    node.children.as_ref().map(|c| &c[..]).unwrap_or(&[]);
                let curve =
                    <AccelProfileCurve as knuffel::traits::DecodeChildren<S>>::decode_children(
                        children,
                        ctx,
                    )?;

                if !(curve.step.is_finite() && curve.step > 0.) {
                    ctx.emit_error(DecodeError::conversion(
                        node,
                        "`step` must be greater than zero",
                    ));
                }
                if curve.points.is_empty() {
                    ctx.emit_error(DecodeError::conversion(
                        node,
                        "`points` must contain at least one value",
                    ));
                } else if curve.points.iter().any(|point| !point.is_finite()) {
                    ctx.emit_error(DecodeError::conversion(
                        node,
                        "`points` must contain only finite values",
                    ));
                }

                Ok(Self::Custom(curve))
            }
            _ => Err(DecodeError::conversion(
                &argument.literal,
                format!(
                    "invalid accel profile `{profile}`, can be \"adaptive\", \"flat\", or \"custom\""
                ),
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollMethod {
    NoScroll,
    TwoFinger,
    Edge,
    OnButtonDown,
}

impl From<ScrollMethod> for input::ScrollMethod {
    fn from(value: ScrollMethod) -> Self {
        match value {
            ScrollMethod::NoScroll => Self::NoScroll,
            ScrollMethod::TwoFinger => Self::TwoFinger,
            ScrollMethod::Edge => Self::Edge,
            ScrollMethod::OnButtonDown => Self::OnButtonDown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TapButtonMap {
    LeftRightMiddle,
    LeftMiddleRight,
}

impl From<TapButtonMap> for input::TapButtonMap {
    fn from(value: TapButtonMap) -> Self {
        match value {
            TapButtonMap::LeftRightMiddle => Self::LeftRightMiddle,
            TapButtonMap::LeftMiddleRight => Self::LeftMiddleRight,
        }
    }
}

#[derive(knuffel::Decode, Debug, Default, Clone, PartialEq)]
pub struct Tablet {
    #[knuffel(child)]
    pub off: bool,
    #[knuffel(child, unwrap(arguments))]
    pub calibration_matrix: Option<Vec<f32>>,
    #[knuffel(child, unwrap(argument))]
    pub map_to_output: Option<String>,
    #[knuffel(child)]
    pub map_to_focused_output: bool,
    #[knuffel(child)]
    pub map_to_focused_window: bool,
    #[knuffel(child)]
    pub left_handed: bool,
}

#[derive(knuffel::Decode, Debug, Default, Clone, PartialEq)]
pub struct Touch {
    #[knuffel(child)]
    pub off: bool,
    #[knuffel(child, unwrap(arguments))]
    pub calibration_matrix: Option<Vec<f32>>,
    #[knuffel(child, unwrap(argument))]
    pub map_to_output: Option<String>,
}

#[derive(knuffel::Decode, Debug, Clone, Copy, PartialEq)]
pub struct FocusFollowsMouse {
    #[knuffel(property)]
    pub outputs_only: Option<bool>,
    #[knuffel(property, str)]
    pub max_scroll_amount: Option<Percent>,
}

#[derive(knuffel::Decode, Debug, PartialEq, Eq, Clone, Copy)]
pub struct WarpMouseToFocus {
    #[knuffel(property, str)]
    pub mode: Option<WarpMouseToFocusMode>,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum WarpMouseToFocusMode {
    CenterXy,
    CenterXyAlways,
}

impl FromStr for WarpMouseToFocusMode {
    type Err = miette::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "center-xy" => Ok(Self::CenterXy),
            "center-xy-always" => Ok(Self::CenterXyAlways),
            _ => Err(miette!(
                r#"invalid mode for warp-mouse-to-focus, can be "center-xy" or "center-xy-always" (or leave unset for separate centering)"#
            )),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy, Hash)]
pub enum ModKey {
    Ctrl,
    Shift,
    Alt,
    Super,
    IsoLevel3Shift,
    IsoLevel5Shift,
}

impl ModKey {
    pub fn to_modifiers(&self) -> Modifiers {
        match self {
            ModKey::Ctrl => Modifiers::CTRL,
            ModKey::Shift => Modifiers::SHIFT,
            ModKey::Alt => Modifiers::ALT,
            ModKey::Super => Modifiers::SUPER,
            ModKey::IsoLevel3Shift => Modifiers::ISO_LEVEL3_SHIFT,
            ModKey::IsoLevel5Shift => Modifiers::ISO_LEVEL5_SHIFT,
        }
    }

    /// Returns the modifier key for a keysym, if the keysym is a modifier key.
    pub fn from_keysym(keysym: Keysym) -> Option<Self> {
        match keysym.raw() {
            keysyms::KEY_Control_L | keysyms::KEY_Control_R => Some(Self::Ctrl),
            keysyms::KEY_Shift_L | keysyms::KEY_Shift_R => Some(Self::Shift),
            keysyms::KEY_Alt_L | keysyms::KEY_Alt_R => Some(Self::Alt),
            keysyms::KEY_Super_L | keysyms::KEY_Super_R => Some(Self::Super),
            keysyms::KEY_ISO_Level3_Shift => Some(Self::IsoLevel3Shift),
            keysyms::KEY_ISO_Level5_Shift => Some(Self::IsoLevel5Shift),
            _ => None,
        }
    }

    pub fn matches_keysym(self, keysym: Keysym) -> bool {
        Self::from_keysym(keysym) == Some(self)
    }
}

impl FromStr for ModKey {
    type Err = miette::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match &*s.to_ascii_lowercase() {
            "ctrl" | "control" => Ok(Self::Ctrl),
            "shift" => Ok(Self::Shift),
            "alt" => Ok(Self::Alt),
            "super" | "win" => Ok(Self::Super),
            "iso_level3_shift" | "mod5" => Ok(Self::IsoLevel3Shift),
            "iso_level5_shift" | "mod3" => Ok(Self::IsoLevel5Shift),
            _ => Err(miette!("invalid Mod key: {s}")),
        }
    }
}

impl FromStr for ClickMethod {
    type Err = miette::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "clickfinger" => Ok(Self::Clickfinger),
            "button-areas" => Ok(Self::ButtonAreas),
            _ => Err(miette!(
                r#"invalid click method, can be "button-areas" or "clickfinger""#
            )),
        }
    }
}

impl FromStr for ScrollMethod {
    type Err = miette::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "no-scroll" => Ok(Self::NoScroll),
            "two-finger" => Ok(Self::TwoFinger),
            "edge" => Ok(Self::Edge),
            "on-button-down" => Ok(Self::OnButtonDown),
            _ => Err(miette!(
                r#"invalid scroll method, can be "no-scroll", "two-finger", "edge", or "on-button-down""#
            )),
        }
    }
}

impl FromStr for TapButtonMap {
    type Err = miette::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "left-right-middle" => Ok(Self::LeftRightMiddle),
            "left-middle-right" => Ok(Self::LeftMiddleRight),
            _ => Err(miette!(
                r#"invalid tap button map, can be "left-right-middle" or "left-middle-right""#
            )),
        }
    }
}

impl<S> DecodeScalar<S> for XkbFile
where
    S: knuffel::traits::ErrorSpan,
{
    fn type_check(
        type_name: &Option<knuffel::span::Spanned<knuffel::ast::TypeName, S>>,
        ctx: &mut knuffel::decode::Context<S>,
    ) {
        if let Some(type_name) = &type_name {
            ctx.emit_error(DecodeError::unexpected(
                type_name,
                "type name",
                "no type name expected for this node",
            ));
        }
    }

    fn raw_decode(
        value: &knuffel::span::Spanned<knuffel::ast::Literal, S>,
        ctx: &mut knuffel::decode::Context<S>,
    ) -> Result<Self, DecodeError<S>> {
        let path = PathBuf::raw_decode(value, ctx)?;
        match expand_home_path(path, value, ctx) {
            Ok(p) => {
                let includes = ctx.get::<Rc<RefCell<Includes>>>().unwrap();
                includes.borrow_mut().0.push(p.to_path_buf());

                match fs::read_to_string(&p) {
                    Ok(c) => Ok(Self(Some(c))),
                    Err(e) => {
                        warn!("failed to read xkb file from {p:?}: {e}");
                        Ok(Self(None))
                    }
                }
            }
            Err(e) => {
                warn!("failed to expand xkb file path: {:?}", e);
                Ok(Self(None))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use insta::assert_debug_snapshot;

    use super::*;

    #[track_caller]
    fn do_parse(text: &str) -> Input {
        let part = knuffel::parse("test.kdl", text)
            .map_err(miette::Report::new)
            .unwrap();
        Input::from_part(&part)
    }

    #[track_caller]
    fn do_parse_error(text: &str, message: &str) {
        let err = knuffel::parse::<InputPart>("test.kdl", text).unwrap_err();
        let err = format!("{err:?}");
        assert!(
            err.contains(message),
            "expected {message:?} in parse error:\n{err}"
        );
    }

    #[test]
    fn mod_key_names_are_consistent() {
        // The X11 `ModN` modifier indices are a separate numbering from the ISO level numbers,
        // and the two happen to be crossed over: ISO Level 3 Shift is Mod5, and ISO Level 5 Shift
        // is Mod3. This test guards against "fixing" this apparent mismatch.
        for (name, modifier, keysym, modifiers) in [
            (
                "Mod5",
                ModKey::IsoLevel3Shift,
                keysyms::KEY_ISO_Level3_Shift,
                Modifiers::ISO_LEVEL3_SHIFT,
            ),
            (
                "Mod3",
                ModKey::IsoLevel5Shift,
                keysyms::KEY_ISO_Level5_Shift,
                Modifiers::ISO_LEVEL5_SHIFT,
            ),
        ] {
            // Name -> variant.
            assert_eq!(
                name.parse::<ModKey>().unwrap(),
                modifier,
                "parsing `{name}`"
            );

            // Keysym -> variant.
            assert_eq!(
                ModKey::from_keysym(Keysym::from(keysym)),
                Some(modifier),
                "keysym for `{name}`",
            );
            assert!(modifier.matches_keysym(Keysym::from(keysym)));

            // Variant -> held modifiers.
            assert_eq!(modifier.to_modifiers(), modifiers, "modifiers for `{name}`");
        }

        // ISO_Level3_Shift and Mod5 are the same modifier, and so are ISO_Level5_Shift and Mod3.
        assert_eq!(
            "ISO_Level3_Shift".parse::<ModKey>().unwrap(),
            "Mod5".parse::<ModKey>().unwrap()
        );
        assert_eq!(
            "ISO_Level5_Shift".parse::<ModKey>().unwrap(),
            "Mod3".parse::<ModKey>().unwrap()
        );
    }

    #[test]
    fn parse_scroll_factor_combined() {
        // Test combined scroll-factor syntax
        let parsed = do_parse(
            r#"
            mouse {
                scroll-factor 2.0
            }
            touchpad {
                scroll-factor 1.5
            }
            "#,
        );

        assert_debug_snapshot!(parsed.mouse.scroll_factor, @r#"
        Some(
            ScrollFactor {
                base: Some(
                    FloatOrInt(
                        2.0,
                    ),
                ),
                horizontal: None,
                vertical: None,
            },
        )
        "#);
        assert_debug_snapshot!(parsed.touchpad.scroll_factor, @r#"
        Some(
            ScrollFactor {
                base: Some(
                    FloatOrInt(
                        1.5,
                    ),
                ),
                horizontal: None,
                vertical: None,
            },
        )
        "#);
    }

    #[test]
    fn parse_scroll_factor_split() {
        // Test split horizontal/vertical syntax
        let parsed = do_parse(
            r#"
            mouse {
                scroll-factor horizontal=2.0 vertical=-1.0
            }
            touchpad {
                scroll-factor horizontal=-1.5 vertical=0.5
            }
            "#,
        );

        assert_debug_snapshot!(parsed.mouse.scroll_factor, @r#"
        Some(
            ScrollFactor {
                base: None,
                horizontal: Some(
                    FloatOrInt(
                        2.0,
                    ),
                ),
                vertical: Some(
                    FloatOrInt(
                        -1.0,
                    ),
                ),
            },
        )
        "#);
        assert_debug_snapshot!(parsed.touchpad.scroll_factor, @r#"
        Some(
            ScrollFactor {
                base: None,
                horizontal: Some(
                    FloatOrInt(
                        -1.5,
                    ),
                ),
                vertical: Some(
                    FloatOrInt(
                        0.5,
                    ),
                ),
            },
        )
        "#);
    }

    #[test]
    fn parse_scroll_factor_partial() {
        // Test partial specification (only one axis)
        let parsed = do_parse(
            r#"
            mouse {
                scroll-factor horizontal=2.0
            }
            touchpad {
                scroll-factor vertical=-1.5
            }
            "#,
        );

        assert_debug_snapshot!(parsed.mouse.scroll_factor, @r#"
        Some(
            ScrollFactor {
                base: None,
                horizontal: Some(
                    FloatOrInt(
                        2.0,
                    ),
                ),
                vertical: None,
            },
        )
        "#);
        assert_debug_snapshot!(parsed.touchpad.scroll_factor, @r#"
        Some(
            ScrollFactor {
                base: None,
                horizontal: None,
                vertical: Some(
                    FloatOrInt(
                        -1.5,
                    ),
                ),
            },
        )
        "#);
    }

    #[test]
    fn parse_scroll_factor_mixed() {
        // Test mixed base + override syntax
        let parsed = do_parse(
            r#"
            mouse {
                scroll-factor 2 vertical=-1
            }
            touchpad {
                scroll-factor 1.5 horizontal=3
            }
            "#,
        );

        assert_debug_snapshot!(parsed.mouse.scroll_factor, @r#"
        Some(
            ScrollFactor {
                base: Some(
                    FloatOrInt(
                        2.0,
                    ),
                ),
                horizontal: None,
                vertical: Some(
                    FloatOrInt(
                        -1.0,
                    ),
                ),
            },
        )
        "#);
        assert_debug_snapshot!(parsed.touchpad.scroll_factor, @r#"
        Some(
            ScrollFactor {
                base: Some(
                    FloatOrInt(
                        1.5,
                    ),
                ),
                horizontal: Some(
                    FloatOrInt(
                        3.0,
                    ),
                ),
                vertical: None,
            },
        )
        "#);
    }

    #[test]
    fn scroll_factor_h_v_factors() {
        let sf = ScrollFactor {
            base: Some(FloatOrInt(2.0)),
            horizontal: None,
            vertical: None,
        };
        assert_debug_snapshot!(sf.h_v_factors(), @r#"
        (
            2.0,
            2.0,
        )
        "#);

        let sf = ScrollFactor {
            base: None,
            horizontal: Some(FloatOrInt(3.0)),
            vertical: Some(FloatOrInt(-1.0)),
        };
        assert_debug_snapshot!(sf.h_v_factors(), @r#"
        (
            3.0,
            -1.0,
        )
        "#);

        let sf = ScrollFactor {
            base: Some(FloatOrInt(2.0)),
            horizontal: Some(FloatOrInt(1.0)),
            vertical: None,
        };
        assert_debug_snapshot!(sf.h_v_factors(), @r"
        (
            1.0,
            2.0,
        )
        ");
    }

    #[test]
    fn parse_custom_accel_profile() {
        let parsed = do_parse(
            r#"
            trackpoint {
                accel-profile "custom" {
                    step 0.5
                    points 0.0 0.1 0.5 1.0
                }
            }
            "#,
        );

        assert_debug_snapshot!(parsed.trackpoint.accel_profile, @r#"
        Some(
            Custom(
                AccelProfileCurve {
                    step: 0.5,
                    points: [
                        0.0,
                        0.1,
                        0.5,
                        1.0,
                    ],
                },
            ),
        )
        "#);
    }

    #[test]
    fn parse_accel_profile_variants() {
        let parsed = do_parse(
            r#"
            mouse {
                accel-profile "adaptive"
            }
            trackpoint {
                accel-profile "flat"
            }
            "#,
        );

        assert_debug_snapshot!(parsed.mouse.accel_profile, @r#"
        Some(
            Adaptive,
        )
        "#);
        assert_debug_snapshot!(parsed.trackpoint.accel_profile, @r#"
        Some(
            Flat,
        )
        "#);
    }

    #[test]
    fn parse_custom_accel_profile_requires_curve() {
        do_parse_error(
            r#"
            touchpad {
                accel-profile "custom"
            }
            "#,
            "step",
        );

        do_parse_error(
            r#"
            touchpad {
                accel-profile "custom" {
                    points 0.0 1.0
                }
            }
            "#,
            "step",
        );

        do_parse_error(
            r#"
            touchpad {
                accel-profile "custom" {
                    step 0.5
                }
            }
            "#,
            "points",
        );

        do_parse_error(
            r#"
            touchpad {
                accel-profile "custom" {
                    step 0.5
                    points
                }
            }
            "#,
            "`points` must contain at least one value",
        );

        do_parse_error(
            r#"
            touchpad {
                accel-profile "custom" {
                    step 0.0
                    points 0.0 1.0
                }
            }
            "#,
            "`step` must be greater than zero",
        );

        do_parse_error(
            r#"
            touchpad {
                accel-profile {
                    step 0.5
                }
            }
            "#,
            "argument `accel profile` is required",
        );

        do_parse_error(
            r#"
            touchpad {
                accel-profile "custom" {
                    step 0.5
                    step 0.5
                    points 0.0 1.0
                }
            }
            "#,
            "duplicate node `step`",
        );
    }

    #[test]
    fn parse_accel_profile_rejects_children_for_builtin_profiles() {
        do_parse_error(
            r#"
            mouse {
                accel-profile "adaptive" {
                    step 0.5
                }
            }
            "#,
            "is not allowed inside `accel-profile \"adaptive\"`",
        );

        do_parse_error(
            r#"
            mouse {
                accel-profile "flat" {
                    points 0.0 1.0
                }
            }
            "#,
            "is not allowed inside `accel-profile \"flat\"`",
        );
    }

    #[test]
    fn parse_accel_profile_rejects_unknown_nodes() {
        do_parse_error(
            r#"
            mouse {
                accel-profile "custom" {
                    step 0.5
                    points 0.0 1.0
                    curve 1.0
                }
            }
            "#,
            "curve",
        );

        do_parse_error(
            r#"
            mouse {
                accel-profile "flat"
                accel-custom-curve {
                    step 0.5
                    points 0.0 1.0
                }
            }
            "#,
            "accel-custom-curve",
        );

        do_parse_error(
            r#"
            mouse {
                accel-profile "bogus"
            }
            "#,
            "invalid accel profile `bogus`",
        );
    }
}
