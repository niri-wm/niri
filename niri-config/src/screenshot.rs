use std::str::FromStr;

use knuffel::errors::DecodeError;

use crate::appearance::{BlurPart, Color};
use crate::misc::ScreenshotPath;
use crate::utils::{FloatOrInt, MergeWith};
use crate::window_rule::WindowScreenshotRule;
use crate::{Config, WindowCapture};

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum ScreenshotBackground {
    #[default]
    Transparent,
    Desktop,
    Color(Color),
}

impl FromStr for ScreenshotBackground {
    type Err = miette::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        match s {
            s if s.eq_ignore_ascii_case("transparent") => Ok(Self::Transparent),
            s if s.eq_ignore_ascii_case("desktop") || s.eq_ignore_ascii_case("wallpaper") => {
                Ok(Self::Desktop)
            }
            s => Ok(Self::Color(Color::from_str(s)?)),
        }
    }
}

impl<S: knuffel::traits::ErrorSpan> knuffel::DecodeScalar<S> for ScreenshotBackground {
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
        val: &knuffel::span::Spanned<knuffel::ast::Literal, S>,
        ctx: &mut knuffel::decode::Context<S>,
    ) -> Result<Self, DecodeError<S>> {
        let s = String::raw_decode(val, ctx)?;
        s.parse::<Self>()
            .map_err(|e| DecodeError::conversion(val, e))
    }
}

/// Padding in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ScreenshotPadding {
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
    pub left: f64,
}

const MAX_PADDING: i32 = 65535;

impl ScreenshotPadding {
    fn uniform(all: f64) -> Self {
        Self::new(all, all, all, all)
    }

    fn symmetric(vertical: f64, horizontal: f64) -> Self {
        Self::new(vertical, horizontal, vertical, horizontal)
    }

    fn new(top: f64, right: f64, bottom: f64, left: f64) -> Self {
        Self {
            top,
            right,
            bottom,
            left,
        }
    }
}

impl FromStr for ScreenshotPadding {
    type Err = miette::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let parse = |s: &str| {
            let value: f64 = s
                .parse()
                .map_err(|e| miette::miette!("invalid padding value '{s}': {e}"))?;
            if !(-f64::from(MAX_PADDING)..=f64::from(MAX_PADDING)).contains(&value) {
                return Err(miette::miette!("padding value '{s}' is out of range"));
            }
            Ok(value.max(0.))
        };

        if s.contains('=') {
            let mut padding = Self::default();
            for token in s.split_whitespace() {
                let Some((k, v)) = token.split_once('=') else {
                    return Err(miette::miette!(
                        "invalid padding token '{token}', expected key=value"
                    ));
                };
                let val = parse(v)?;
                match k {
                    "top" => padding.top = val,
                    "right" => padding.right = val,
                    "bottom" => padding.bottom = val,
                    "left" => padding.left = val,
                    _ => return Err(miette::miette!("unknown padding property '{k}'")),
                }
            }
            return Ok(padding);
        }

        let parts: Vec<&str> = s
            .split(|c: char| c.is_whitespace() || c == ',')
            .filter(|p| !p.is_empty())
            .collect();

        match parts.as_slice() {
            [all] => Ok(Self::uniform(parse(all)?)),
            [v, h] => Ok(Self::symmetric(parse(v)?, parse(h)?)),
            [top, right, bottom, left] => Ok(Self::new(
                parse(top)?,
                parse(right)?,
                parse(bottom)?,
                parse(left)?,
            )),
            _ => Err(miette::miette!(
                "expected 1, 2, or 4 padding values, got {}",
                parts.len()
            )),
        }
    }
}

impl<S> knuffel::Decode<S> for ScreenshotPadding
where
    S: knuffel::traits::ErrorSpan,
{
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

        for child in node.children.as_ref().map(|lst| &lst[..]).unwrap_or(&[]) {
            ctx.emit_error(DecodeError::unexpected(
                child,
                "node",
                format!("unexpected node `{}`", child.node_name.escape_default()),
            ));
        }

        let mut decode = |value| {
            use knuffel::traits::DecodeScalar;
            FloatOrInt::<{ -MAX_PADDING }, MAX_PADDING>::decode(value, ctx).map(|v| v.0.max(0.))
        };
        let mut padding = match node.arguments.as_slice() {
            [] if !node.properties.is_empty() => Self::default(),
            [all] => Self::uniform(decode(all)?),
            [v, h] => Self::symmetric(decode(v)?, decode(h)?),
            [top, right, bottom, left] => {
                Self::new(decode(top)?, decode(right)?, decode(bottom)?, decode(left)?)
            }
            _ => {
                return Err(DecodeError::missing(
                    node,
                    "padding requires either 1, 2, or 4 arguments, or properties",
                ))
            }
        };

        for (name, val) in &node.properties {
            match &***name {
                "top" => padding.top = decode(val)?,
                "right" => padding.right = decode(val)?,
                "bottom" => padding.bottom = decode(val)?,
                "left" => padding.left = decode(val)?,
                name_str => {
                    return Err(DecodeError::unexpected(
                        name,
                        "property",
                        format!("unexpected property `{}`", name_str.escape_default()),
                    ))
                }
            }
        }

        Ok(padding)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Screenshot {
    pub window_background: ScreenshotBackground,
    pub include_shadows: bool,
    pub clip_to_geometry: bool,
    pub padding: ScreenshotPadding,
    pub padding_background: ScreenshotBackground,
    pub blur: BlurPart,
}

#[derive(knuffel::Decode)]
pub(super) struct ScreenshotPart {
    #[knuffel(child)]
    pub(super) path: Option<ScreenshotPath>,
    #[knuffel(flatten(child))]
    pub(super) style: WindowScreenshotRule,
}

#[derive(knuffel::Decode)]
pub(super) struct ScreenshotStyle {
    #[knuffel(argument)]
    pub(super) name: String,
    #[knuffel(flatten(child))]
    pub(super) options: WindowScreenshotRule,
}

impl WindowCapture {
    pub fn resolve_style(&self, config: &Config) -> Result<WindowScreenshotRule, String> {
        let Some(name) = &self.style else {
            return Ok(self.overrides);
        };
        let style = config
            .screenshot_styles
            .get(name)
            .ok_or_else(|| format!("unknown screenshot style {name:?}"))?;
        Ok(style.merged_with(&self.overrides))
    }
}

impl MergeWith<WindowScreenshotRule> for Screenshot {
    fn merge_with(&mut self, rule: &WindowScreenshotRule) {
        merge_clone!(
            (self, rule),
            window_background,
            include_shadows,
            clip_to_geometry,
            padding,
            padding_background,
        );
        if let Some(blur) = &rule.blur {
            self.blur.merge_with(blur);
        }
    }
}

impl TryFrom<niri_ipc::ScreenshotBlur> for BlurPart {
    type Error = miette::Error;

    fn try_from(blur: niri_ipc::ScreenshotBlur) -> Result<Self, Self::Error> {
        fn checked<const MAX: i32>(
            name: &str,
            value: Option<f64>,
        ) -> Result<Option<FloatOrInt<0, MAX>>, miette::Error> {
            if value.is_some_and(|v| !(0.0..=f64::from(MAX)).contains(&v)) {
                return Err(miette::miette!("{name} must be between 0 and {MAX}"));
            }
            Ok(value.map(FloatOrInt))
        }

        Ok(Self {
            on: blur.enabled == Some(true),
            off: blur.enabled == Some(false),
            passes: blur.passes,
            offset: checked("blur-offset", blur.offset)?,
            noise: checked("blur-noise", blur.noise)?,
            saturation: checked("blur-saturation", blur.saturation)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_capture_binds_keep_separate_styles() {
        let config = Config::parse_mem(
            r#"
            binds {
                Alt+Print { screenshot-window; }
                Mod+Print {
                    screenshot-window write-to-disk=false {
                        clip-to-geometry true
                        include-shadows true
                        window-background "desktop"
                    }
                }
            }
        "#,
        )
        .unwrap();
        let capture = |index: usize| {
            let Some(crate::Action::ScreenshotWindow(capture)) =
                config.binds.0[index].press_action()
            else {
                panic!("expected screenshot-window")
            };
            capture
        };
        let plain = capture(0);
        assert!(plain.write_to_disk && !plain.show_pointer);
        assert_eq!(plain.overrides, WindowScreenshotRule::default());
        let styled = capture(1);
        assert!(!styled.write_to_disk && !styled.show_pointer);
        let style = styled.overrides;
        assert_eq!(style.clip_to_geometry, Some(true));
        assert_eq!(style.include_shadows, Some(true));
        assert_eq!(style.window_background, Some(ScreenshotBackground::Desktop));
    }

    #[test]
    fn named_styles_are_shared_without_leaking_bind_overrides() {
        let config = Config::parse_mem(
            r#"
            binds {
                Alt+Print {
                    screenshot-window style="pretty" {
                        padding 12
                        blur { noise 0; }
                    }
                }
                Mod+Print { screenshot-window style="pretty"; }
                Shift+Print { screenshot-window style="Pretty"; }
                Ctrl+Print { screenshot-window; }
            }
            screenshot-style "pretty" {
                padding 24
                blur { on; passes 4; noise 0.1; }
            }
            screenshot-style "Pretty" { padding 8; }
            "#,
        )
        .unwrap();
        let style = |index: usize| {
            let Some(crate::Action::ScreenshotWindow(capture)) =
                config.binds.0[index].press_action()
            else {
                panic!("expected screenshot-window")
            };
            capture.resolve_style(&config).unwrap()
        };
        let custom = style(0);
        assert_eq!(edges(custom.padding.unwrap()), [12.; 4]);
        let blur = custom.blur.unwrap();
        assert!(blur.on);
        assert_eq!(blur.passes, Some(4));
        assert_eq!(blur.noise, Some(FloatOrInt(0.)));
        let original = style(1);
        assert_eq!(edges(original.padding.unwrap()), [24.; 4]);
        assert_eq!(original.blur.unwrap().noise, Some(FloatOrInt(0.1)));
        assert_eq!(edges(style(2).padding.unwrap()), [8.; 4]);
        assert_eq!(style(3), WindowScreenshotRule::default());
    }

    #[test]
    fn screenshot_background_parses_named_and_hex_values() {
        assert_eq!(
            "transparent".parse::<ScreenshotBackground>().unwrap(),
            ScreenshotBackground::Transparent
        );
        assert_eq!(
            "desktop".parse::<ScreenshotBackground>().unwrap(),
            ScreenshotBackground::Desktop
        );
        assert_eq!(
            "wallpaper".parse::<ScreenshotBackground>().unwrap(),
            ScreenshotBackground::Desktop
        );
        assert_eq!(
            "#123456".parse::<ScreenshotBackground>().unwrap(),
            ScreenshotBackground::Color(Color::from_rgba8_unpremul(0x12, 0x34, 0x56, 0xff))
        );
        assert!("invalid_color_xyz".parse::<ScreenshotBackground>().is_err());
    }

    #[test]
    fn screenshot_background_special_values_are_configured_as_desktop() {
        for value in ["desktop", "wallpaper", "DESKTOP", "WALLPAPER"] {
            let config =
                Config::parse_mem(&format!("screenshot {{ window-background \"{value}\"; }}"))
                    .unwrap();
            assert_eq!(
                config.screenshot.window_background,
                ScreenshotBackground::Desktop
            );
        }
    }

    #[test]
    fn screenshot_background_rejects_a_kdl_type_name() {
        assert!(Config::parse_mem(r#"screenshot { window-background (color)"desktop" }"#).is_err());
    }

    #[test]
    fn ipc_blur_options_convert_to_all_parts() {
        let blur = BlurPart::try_from(niri_ipc::ScreenshotBlur {
            enabled: Some(true),
            passes: Some(4),
            offset: Some(1.5),
            noise: Some(2.5),
            saturation: Some(3.5),
        })
        .unwrap();
        assert!(blur.on);
        assert!(!blur.off);
        assert_eq!(blur.passes, Some(4));
        assert_eq!(blur.offset, Some(FloatOrInt(1.5)));
        assert_eq!(blur.noise, Some(FloatOrInt(2.5)));
        assert_eq!(blur.saturation, Some(FloatOrInt(3.5)));

        let disabled = BlurPart::try_from(niri_ipc::ScreenshotBlur {
            enabled: Some(false),
            ..Default::default()
        })
        .unwrap();
        assert!(!disabled.on);
        assert!(disabled.off);
    }

    #[test]
    fn ipc_blur_options_reject_out_of_range_values() {
        for blur in [
            niri_ipc::ScreenshotBlur {
                offset: Some(-1.),
                ..Default::default()
            },
            niri_ipc::ScreenshotBlur {
                offset: Some(101.),
                ..Default::default()
            },
            niri_ipc::ScreenshotBlur {
                noise: Some(1001.),
                ..Default::default()
            },
            niri_ipc::ScreenshotBlur {
                saturation: Some(-1.),
                ..Default::default()
            },
        ] {
            assert!(BlurPart::try_from(blur).is_err());
        }
    }

    fn edges(padding: ScreenshotPadding) -> [f64; 4] {
        [padding.top, padding.right, padding.bottom, padding.left]
    }

    #[test]
    fn ipc_padding_accepts_edge_lists_and_properties() {
        for (input, expected) in [
            ("32", [32.; 4]),
            ("24 32", [24., 32., 24., 32.]),
            ("10 20 30 40", [10., 20., 30., 40.]),
            ("-1,2.5,-3,4", [0., 2.5, 0., 4.]),
            ("top=16 right=32 bottom=24 left=32", [16., 32., 24., 32.]),
            ("top=-10 left=-5 right=20 bottom=0", [0., 20., 0., 0.]),
        ] {
            let padding = input.parse::<ScreenshotPadding>().unwrap();
            assert_eq!(edges(padding), expected, "{input}");
        }
        assert!("top=10 invalid_param".parse::<ScreenshotPadding>().is_err());
        assert!("10 20 30".parse::<ScreenshotPadding>().is_err());
    }

    #[test]
    fn padding_requires_arguments_or_properties() {
        assert!(Config::parse_mem("screenshot { padding; }").is_err());
    }

    #[test]
    fn reject_invalid_screenshot_options() {
        for id in [None, Some(42)] {
            for (background, padding, outside, message) in [
                ("invalid", "1", "transparent", "invalid"),
                ("desktop", "1 2 3", "transparent", "expected 1, 2, or 4"),
                ("desktop", "left=NaN", "transparent", "out of range"),
                ("desktop", "inf", "transparent", "out of range"),
                ("desktop", "2147483647", "transparent", "out of range"),
                ("desktop", "1", "invalid", "invalid"),
            ] {
                let action = niri_ipc::Action::ScreenshotWindow {
                    id,
                    write_to_disk: false,
                    show_pointer: false,
                    send_notification: true,
                    path: None,
                    style: None,
                    include_shadows: None,
                    clip_to_geometry: None,
                    window_background: Some(background.into()),
                    padding: Some(padding.into()),
                    padding_background: Some(outside.into()),
                    blur: None,
                };
                let error = crate::Action::try_from(action).unwrap_err();
                assert!(error.to_string().contains(message), "{error}");
            }
        }

        assert!(Config::parse_mem("screenshot { padding 2147483647; }").is_err());
        assert!(Config::parse_mem("screenshot { padding left=2147483647; }").is_err());
    }

    #[test]
    fn screenshot_defaults_from_config() {
        let config = Config::parse_mem(
            r##"
            screenshot {
                path "~/Pictures/Custom/shot.png"
                window-background "desktop"
                include-shadows true
                clip-to-geometry true
                padding 32
                padding-background "#123456"
            }
            "##,
        )
        .unwrap();

        assert_eq!(
            config.screenshot_path.0.as_deref(),
            Some("~/Pictures/Custom/shot.png")
        );
        assert_eq!(
            config.screenshot.window_background,
            ScreenshotBackground::Desktop
        );
        assert!(config.screenshot.include_shadows);
        assert!(config.screenshot.clip_to_geometry);
        assert_eq!(edges(config.screenshot.padding), [32.; 4]);
        assert_eq!(
            config.screenshot.padding_background,
            ScreenshotBackground::Color(Color::from_rgba8_unpremul(0x12, 0x34, 0x56, 0xff))
        );
    }

    #[test]
    fn padding_accepts_positional_and_named_edges() {
        for (input, expected) in [
            ("40", [40.; 4]),
            ("20 30", [20., 30., 20., 30.]),
            ("10 20 30 40", [10., 20., 30., 40.]),
            ("top=15 right=25 bottom=35 left=45", [15., 25., 35., 45.]),
            ("50 top=12 left=14", [12., 50., 50., 14.]),
            ("-2 3 -4 5", [0., 3., 0., 5.]),
        ] {
            let config = Config::parse_mem(&format!("screenshot {{ padding {input}; }}")).unwrap();
            assert_eq!(edges(config.screenshot.padding), expected, "{input}");
        }
    }

    #[test]
    fn screenshot_paths_follow_config_order() {
        for (input, expected) in [
            (r#"screenshot-path "old.png""#, Some("old.png")),
            ("screenshot-path null", None),
            (
                r#"screenshot-path "old.png"; screenshot { path "new.png"; }"#,
                Some("new.png"),
            ),
            (
                r#"screenshot { path "new.png"; }; screenshot-path null"#,
                None,
            ),
            (
                r#"screenshot-path "old.png"; screenshot { padding 10; }"#,
                Some("old.png"),
            ),
        ] {
            let config = Config::parse_mem(input).unwrap();
            assert_eq!(config.screenshot_path.0.as_deref(), expected, "{input}");
        }
    }

    #[test]
    fn window_rule_parses_screenshot_overrides() {
        let config = Config::parse_mem(
            r##"
            window-rule {
                match app-id="test-app"
                screenshot {
                    window-background "wallpaper"
                    include-shadows false
                    clip-to-geometry false
                    padding 16 24
                    padding-background "transparent"
                }
            }
            "##,
        )
        .unwrap();

        let rule = &config.window_rules[0];
        assert_eq!(
            rule.screenshot.window_background,
            Some(ScreenshotBackground::Desktop)
        );
        assert_eq!(rule.screenshot.include_shadows, Some(false));
        assert_eq!(rule.screenshot.clip_to_geometry, Some(false));
        assert_eq!(
            rule.screenshot.padding.map(edges),
            Some([16., 24., 16., 24.])
        );
        assert_eq!(
            rule.screenshot.padding_background,
            Some(ScreenshotBackground::Transparent)
        );
    }

    #[test]
    fn window_rules_override_screenshot_defaults() {
        let config = Config::parse_mem(
            r##"
            screenshot { window-background "#ffffff"; padding 8; padding-background "#ff0000"; }
            window-rule { screenshot { window-background "desktop"; padding 24; }; }
            window-rule { screenshot { include-shadows true; clip-to-geometry true; padding-background "#010203"; }; }
            "##,
        ).unwrap();
        let mut screenshot = config.screenshot;
        screenshot.merge_with(&config.window_rules[0].screenshot);
        assert_eq!(screenshot.window_background, ScreenshotBackground::Desktop);
        assert_eq!(edges(screenshot.padding), [24.; 4]);
        assert_eq!(
            screenshot.padding_background,
            ScreenshotBackground::Color(Color::from_rgba8_unpremul(255, 0, 0, 255))
        );

        screenshot.merge_with(&config.window_rules[1].screenshot);

        assert_eq!(screenshot.window_background, ScreenshotBackground::Desktop);
        assert!(screenshot.include_shadows);
        assert!(screenshot.clip_to_geometry);
        assert_eq!(edges(screenshot.padding), [24.; 4]);
        assert_eq!(
            screenshot.padding_background,
            ScreenshotBackground::Color(Color::from_rgba8_unpremul(1, 2, 3, 255))
        );
    }
}
