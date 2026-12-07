use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::env;
use std::fs::File;
use std::io::Read;
use std::rc::Rc;
use std::time::Duration;

use anyhow::{anyhow, Context};
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::memory::MemoryRenderBuffer;
use smithay::backend::renderer::gles::{GlesError, GlesRenderer, GlesTexture};
use smithay::backend::renderer::ImportMem;
use smithay::input::pointer::{CursorIcon, CursorImageStatus, CursorImageSurfaceData};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{IsAlive, Logical, Physical, Point, Transform};
use smithay::wayland::compositor::with_states;
use xcursor::parser::{parse_xcursor, Image};
use xcursor::CursorTheme;

/// Some default looking `left_ptr` icon.
static FALLBACK_CURSOR_DATA: &[u8] = include_bytes!("../resources/cursor.rgba");

type XCursorCache = HashMap<(CursorIcon, i32), Option<Rc<XCursor>>>;

/// How far back the trail reaches.
const TRAIL_DURATION: Duration = Duration::from_millis(95);
/// Opacity of the freshest trail copy; fades quadratically to 0 at `TRAIL_DURATION`.
const TRAIL_MAX_ALPHA: f32 = 0.45;
/// Safety cap on history length, in case of a stalled clock or a burst of redraws.
const TRAIL_MAX_SAMPLES: usize = 64;
/// Copies rendered across `TRAIL_DURATION`, independent of the output's redraw rate.
const TRAIL_COPY_COUNT: usize = 20;
/// Elongation factor a trail copy approaches at high cursor speed. 1.0 would mean no stretch.
const TRAIL_MAX_STRETCH: f32 = 2.2;
/// Logical px/s at which the stretch factor reaches halfway to `TRAIL_MAX_STRETCH`.
///
/// Chosen so stretch is already visible for an ordinary flick of the cursor rather than only
/// near `TRAIL_MAX_STRETCH`'s upper range.
const TRAIL_STRETCH_HALF_SPEED: f64 = 1200.0;

/// A single resampled trail afterimage, ready to be laid out behind the live cursor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrailCopy {
    pub alpha: f32,
    pub pos: Point<f64, Logical>,
    /// Direction of motion at this sample, in radians (screen space, x right/y down).
    pub angle: f32,
    /// Elongation along `angle`, 1.0 meaning no stretch.
    pub stretch: f32,
}

pub struct CursorManager {
    theme: CursorTheme,
    size: u8,
    current_cursor: CursorImageStatus,
    named_cursor_cache: RefCell<XCursorCache>,
    trail_enabled: bool,
    /// Recent (timestamp, global position) samples used to draw the trail, newest last.
    trail_history: RefCell<VecDeque<(Duration, Point<f64, Logical>)>>,
}

impl CursorManager {
    pub fn new(theme: &str, size: u8, trail_enabled: bool) -> Self {
        Self::ensure_env(theme, size);

        let theme = CursorTheme::load(theme);

        Self {
            theme,
            size,
            current_cursor: CursorImageStatus::default_named(),
            named_cursor_cache: Default::default(),
            trail_enabled,
            trail_history: Default::default(),
        }
    }

    /// Reload the cursor theme.
    pub fn reload(&mut self, theme: &str, size: u8, trail_enabled: bool) {
        Self::ensure_env(theme, size);
        self.theme = CursorTheme::load(theme);
        self.size = size;
        self.named_cursor_cache.get_mut().clear();

        self.trail_enabled = trail_enabled;
        if !trail_enabled {
            self.trail_history.get_mut().clear();
        }
    }

    pub fn trail_enabled(&self) -> bool {
        self.trail_enabled
    }

    /// Records the cursor's global position at `now` and prunes samples older than
    /// [`TRAIL_DURATION`]. Only pushes when the position changed, so a stationary cursor's
    /// forced redraws (see [`Self::has_pending_trail`]) don't keep refreshing its own trail.
    pub fn record_trail_sample(&self, now: Duration, pos: Point<f64, Logical>) {
        if !self.trail_enabled {
            return;
        }

        let mut history = self.trail_history.borrow_mut();

        let moved = match history.back() {
            Some((_, last_pos)) => *last_pos != pos,
            None => true,
        };
        if moved {
            history.push_back((now, pos));
        }

        while history
            .front()
            .is_some_and(|(t, _)| now.saturating_sub(*t) > TRAIL_DURATION)
        {
            history.pop_front();
        }
        while history.len() > TRAIL_MAX_SAMPLES {
            history.pop_front();
        }
    }

    /// Whether any trail samples are still fading, i.e. more than just the live one.
    ///
    /// Keeps the output redrawing with no further input until this goes false, same as niri
    /// already does for window animations and animated cursor icons.
    pub fn has_pending_trail(&self) -> bool {
        self.trail_enabled && self.trail_history.borrow().len() > 1
    }

    /// Trail copies behind the live cursor, newest first.
    ///
    /// Resamples [`TRAIL_COPY_COUNT`] evenly-spaced ages across `TRAIL_DURATION`, interpolating
    /// between the bracketing raw samples, so the copy count doesn't depend on the redraw rate.
    /// Each copy also carries the instantaneous direction and speed at that point in the
    /// gesture, so the caller can stretch it along the motion instead of stamping identical,
    /// merely-repositioned copies (which reads as "stacked stripes" rather than a trail).
    pub fn trail_positions(&self, now: Duration) -> Vec<TrailCopy> {
        if !self.trail_enabled {
            return Vec::new();
        }

        let history = self.trail_history.borrow();
        let Some(&(oldest_t, _)) = history.front() else {
            return Vec::new();
        };

        (1..=TRAIL_COPY_COUNT)
            .filter_map(|i| {
                let t = i as f32 / TRAIL_COPY_COUNT as f32;
                let target_age = TRAIL_DURATION.mul_f32(t);
                let target_time = now.checked_sub(target_age)?;

                // Skip rather than extrapolate before the oldest sample.
                if target_time < oldest_t {
                    return None;
                }

                let (pos, velocity) = Self::interpolate_at(&history, target_time);

                // Quadratic ease-out: most opacity drops early, a faint tail lingers.
                let fade = (1.0 - t).powi(2);
                let speed = velocity.x.hypot(velocity.y);
                Some(TrailCopy {
                    alpha: fade * TRAIL_MAX_ALPHA,
                    pos,
                    angle: velocity.y.atan2(velocity.x) as f32,
                    stretch: Self::stretch_for_speed(speed),
                })
            })
            .collect()
    }

    /// Elongation factor for a trail copy moving at `speed` logical px/s.
    ///
    /// 1.0 at rest, rising smoothly towards [`TRAIL_MAX_STRETCH`] without a hard clamp
    /// discontinuity, so it doesn't pop between frames as speed fluctuates.
    fn stretch_for_speed(speed: f64) -> f32 {
        let t = speed / (speed + TRAIL_STRETCH_HALF_SPEED);
        1.0 + (TRAIL_MAX_STRETCH - 1.0) * t as f32
    }

    /// Interpolates the position and velocity at `target_time` between the two bracketing
    /// samples. Velocity is the bracketing segment's constant slope (position delta / time
    /// delta), in logical px/s.
    ///
    /// `history` must be sorted ascending by timestamp, and `target_time` at or after its first
    /// entry; both are guaranteed by the caller.
    fn interpolate_at(
        history: &VecDeque<(Duration, Point<f64, Logical>)>,
        target_time: Duration,
    ) -> (Point<f64, Logical>, Point<f64, Logical>) {
        let mut before = history[0];
        let mut after = None;
        for &(t, pos) in history.iter() {
            if t <= target_time {
                before = (t, pos);
            } else {
                after = Some((t, pos));
                break;
            }
        }

        let (before_t, before_pos) = before;
        let Some((after_t, after_pos)) = after else {
            // Past the newest sample: nothing to interpolate towards, and no later sample to
            // derive a velocity from either.
            return (before_pos, Point::from((0.0, 0.0)));
        };

        let span = (after_t - before_t).as_secs_f64();
        let frac = if span > 0.0 {
            (target_time - before_t).as_secs_f64() / span
        } else {
            0.0
        };

        let delta = after_pos - before_pos;
        let pos = Point::new(before_pos.x + delta.x * frac, before_pos.y + delta.y * frac);
        let velocity = if span > 0.0 {
            Point::new(delta.x / span, delta.y / span)
        } else {
            Point::from((0.0, 0.0))
        };
        (pos, velocity)
    }

    /// Checks if the cursor WlSurface is alive, and if not, cleans it up.
    pub fn check_cursor_image_surface_alive(&mut self) {
        if let CursorImageStatus::Surface(surface) = &self.current_cursor {
            if !surface.alive() {
                self.current_cursor = CursorImageStatus::default_named();
            }
        }
    }

    /// Get the current rendering cursor.
    pub fn get_render_cursor(&self, scale: i32) -> RenderCursor {
        match self.current_cursor.clone() {
            CursorImageStatus::Hidden => RenderCursor::Hidden,
            CursorImageStatus::Surface(surface) => {
                let hotspot = with_states(&surface, |states| {
                    states
                        .data_map
                        .get::<CursorImageSurfaceData>()
                        .unwrap()
                        .lock()
                        .unwrap()
                        .hotspot
                });

                RenderCursor::Surface { hotspot, surface }
            }
            CursorImageStatus::Named(icon) => self.get_render_cursor_named(icon, scale),
        }
    }

    fn get_render_cursor_named(&self, icon: CursorIcon, scale: i32) -> RenderCursor {
        self.get_cursor_with_name(icon, scale)
            .map(|cursor| RenderCursor::Named {
                icon,
                scale,
                cursor,
            })
            .unwrap_or_else(|| RenderCursor::Named {
                icon: Default::default(),
                scale,
                cursor: self.get_default_cursor(scale),
            })
    }

    pub fn is_current_cursor_animated(&self, scale: i32) -> bool {
        match &self.current_cursor {
            CursorImageStatus::Hidden => false,
            CursorImageStatus::Surface(_) => false,
            CursorImageStatus::Named(icon) => self
                .get_cursor_with_name(*icon, scale)
                .unwrap_or_else(|| self.get_default_cursor(scale))
                .is_animated_cursor(),
        }
    }

    /// Get named cursor for the given `icon` and `scale`.
    pub fn get_cursor_with_name(&self, icon: CursorIcon, scale: i32) -> Option<Rc<XCursor>> {
        self.named_cursor_cache
            .borrow_mut()
            .entry((icon, scale))
            .or_insert_with_key(|(icon, scale)| {
                let size = self.size as i32 * scale;
                let mut cursor = Self::load_xcursor(&self.theme, icon.name(), size);

                // Check alternative names to account for non-compliant themes.
                if cursor.is_err() {
                    for name in icon.alt_names() {
                        cursor = Self::load_xcursor(&self.theme, name, size);
                        if cursor.is_ok() {
                            break;
                        }
                    }
                }

                if let Err(err) = &cursor {
                    warn!("error loading xcursor {}@{size}: {err:?}", icon.name());
                }

                // The default cursor must always have a fallback.
                if *icon == CursorIcon::Default && cursor.is_err() {
                    cursor = Ok(Self::fallback_cursor());
                }

                cursor.ok().map(Rc::new)
            })
            .clone()
    }

    /// Get default cursor.
    pub fn get_default_cursor(&self, scale: i32) -> Rc<XCursor> {
        // The default cursor always has a fallback.
        self.get_cursor_with_name(CursorIcon::Default, scale)
            .unwrap()
    }

    /// Currently used cursor_image as a cursor provider.
    pub fn cursor_image(&self) -> &CursorImageStatus {
        &self.current_cursor
    }

    /// Set new cursor image provider.
    pub fn set_cursor_image(&mut self, cursor: CursorImageStatus) {
        self.current_cursor = cursor;
    }

    /// Load the cursor with the given `name` from the file system picking the closest
    /// one to the given `size`.
    fn load_xcursor(theme: &CursorTheme, name: &str, size: i32) -> anyhow::Result<XCursor> {
        let _span = tracy_client::span!("load_xcursor");

        let path = theme
            .load_icon(name)
            .ok_or_else(|| anyhow!("no default icon"))?;

        let mut file = File::open(path).context("error opening cursor icon file")?;
        let mut buf = vec![];
        file.read_to_end(&mut buf)
            .context("error reading cursor icon file")?;

        let mut images = parse_xcursor(&buf).context("error parsing cursor icon file")?;

        let (width, height) = images
            .iter()
            .min_by_key(|image| (size - image.size as i32).abs())
            .map(|image| (image.width, image.height))
            .unwrap();

        images.retain(move |image| image.width == width && image.height == height);

        let animation_duration = images.iter().fold(0, |acc, image| acc + image.delay);

        Ok(XCursor {
            images,
            animation_duration,
        })
    }

    /// Set the common XCURSOR env variables.
    fn ensure_env(theme: &str, size: u8) {
        env::set_var("XCURSOR_THEME", theme);
        env::set_var("XCURSOR_SIZE", size.to_string());
    }

    fn fallback_cursor() -> XCursor {
        let images = vec![Image {
            size: 32,
            width: 64,
            height: 64,
            xhot: 1,
            yhot: 1,
            delay: 0,
            pixels_rgba: Vec::from(FALLBACK_CURSOR_DATA),
            pixels_argb: vec![],
        }];

        XCursor {
            images,
            animation_duration: 0,
        }
    }
}

/// The cursor prepared for renderer.
pub enum RenderCursor {
    Hidden,
    Surface {
        hotspot: Point<i32, Logical>,
        surface: WlSurface,
    },
    Named {
        icon: CursorIcon,
        scale: i32,
        cursor: Rc<XCursor>,
    },
}

type TextureCache = HashMap<(CursorIcon, i32), Vec<MemoryRenderBuffer>>;

#[derive(Default)]
pub struct CursorTextureCache {
    cache: RefCell<TextureCache>,
}

impl CursorTextureCache {
    pub fn clear(&mut self) {
        self.cache.get_mut().clear();
    }

    pub fn get(
        &self,
        icon: CursorIcon,
        scale: i32,
        cursor: &XCursor,
        idx: usize,
    ) -> MemoryRenderBuffer {
        self.cache
            .borrow_mut()
            .entry((icon, scale))
            .or_insert_with(|| {
                cursor
                    .frames()
                    .iter()
                    .map(|frame| {
                        MemoryRenderBuffer::from_slice(
                            &frame.pixels_rgba,
                            Fourcc::Argb8888,
                            (frame.width as i32, frame.height as i32),
                            scale,
                            Transform::Normal,
                            None,
                        )
                    })
                    .collect()
            })[idx]
            .clone()
    }
}

type TrailGlesTextureCache = HashMap<(CursorIcon, i32), Vec<GlesTexture>>;

/// Separate from [`CursorTextureCache`] because trail copies are drawn via [`ShaderRenderElement`]
/// (for the per-copy stretch/rotation), which needs a plain [`GlesTexture`] rather than the
/// [`MemoryRenderBuffer`] the live cursor's hardware-plane-eligible path uses. Keeping it apart
/// means the trail is the only thing that pays for this extra import, and a GPU-side import
/// error here can never affect the live cursor.
#[derive(Default)]
pub struct TrailTextureCache {
    cache: RefCell<TrailGlesTextureCache>,
}

impl TrailTextureCache {
    pub fn clear(&mut self) {
        self.cache.get_mut().clear();
    }

    pub fn get(
        &self,
        renderer: &mut GlesRenderer,
        icon: CursorIcon,
        scale: i32,
        cursor: &XCursor,
        idx: usize,
    ) -> Result<GlesTexture, GlesError> {
        if let Some(textures) = self.cache.borrow().get(&(icon, scale)) {
            if let Some(texture) = textures.get(idx) {
                return Ok(texture.clone());
            }
        }

        let textures = cursor
            .frames()
            .iter()
            .map(|frame| {
                renderer.import_memory(
                    &frame.pixels_rgba,
                    Fourcc::Argb8888,
                    (frame.width as i32, frame.height as i32).into(),
                    false,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;

        let texture = textures[idx].clone();
        self.cache.borrow_mut().insert((icon, scale), textures);
        Ok(texture)
    }
}

// The XCursorBuffer implementation is inspired by `wayland-rs`, thus provided under MIT license.

/// The state of the `NamedCursor`.
pub struct XCursor {
    /// The image for the underlying named cursor.
    images: Vec<Image>,
    /// The total duration of the animation.
    animation_duration: u32,
}

impl XCursor {
    /// Given a time, calculate which frame to show, and how much time remains until the next frame.
    ///
    /// Time will wrap, so if for instance the cursor has an animation lasting 100ms,
    /// then calling this function with 5ms and 105ms as input gives the same output.
    pub fn frame(&self, mut millis: u32) -> (usize, &Image) {
        if self.animation_duration == 0 {
            return (0, &self.images[0]);
        }

        millis %= self.animation_duration;

        let mut res = 0;
        for (i, img) in self.images.iter().enumerate() {
            if millis < img.delay {
                res = i;
                break;
            }
            millis -= img.delay;
        }

        (res, &self.images[res])
    }

    /// Get the frames for the given `XCursor`.
    pub fn frames(&self) -> &[Image] {
        &self.images
    }

    /// Check whether the cursor is animated.
    pub fn is_animated_cursor(&self) -> bool {
        self.images.len() > 1
    }

    /// Get hotspot for the given `image`.
    pub fn hotspot(image: &Image) -> Point<i32, Physical> {
        (image.xhot as i32, image.yhot as i32).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pos(x: f64, y: f64) -> Point<f64, Logical> {
        (x, y).into()
    }

    fn manager_with_trail() -> CursorManager {
        let mut manager = CursorManager::new("default", 24, false);
        manager.reload("default", 24, true);
        manager
    }

    // A stationary cursor's forced redraws must not keep refreshing its own trail forever.
    #[test]
    fn stationary_cursor_trail_fades_out_on_its_own() {
        let manager = manager_with_trail();

        for i in 0..5u64 {
            manager.record_trail_sample(Duration::from_millis(i * 10), pos(i as f64 * 20.0, 0.0));
        }
        assert!(manager.has_pending_trail());

        // Stops at t=40ms; keep "redrawing" at the same position, like render_pointer would.
        let stop_pos = pos(80.0, 0.0);
        for extra in 1..=40u64 {
            manager.record_trail_sample(Duration::from_millis(40 + extra * 5), stop_pos);
        }

        assert!(!manager.has_pending_trail());
    }

    #[test]
    fn disabled_trail_never_accumulates_history() {
        let manager = CursorManager::new("default", 24, false);

        for i in 0..10u64 {
            manager.record_trail_sample(Duration::from_millis(i * 5), pos(i as f64, 0.0));
        }

        assert!(!manager.has_pending_trail());
        assert!(manager
            .trail_positions(Duration::from_millis(50))
            .is_empty());
    }

    #[test]
    fn interpolate_at_works() {
        let mut history = VecDeque::new();
        history.push_back((Duration::from_millis(0), pos(0.0, 0.0)));
        history.push_back((Duration::from_millis(100), pos(100.0, 200.0)));

        // Mid-span blend, and the segment's constant velocity: 100px/200px over 100ms.
        let (p, v) = CursorManager::interpolate_at(&history, Duration::from_millis(25));
        assert_eq!(p, pos(25.0, 50.0));
        assert_eq!(v, pos(1000.0, 2000.0));

        // At or past the newest sample: clamp position to it, don't extrapolate.
        let (p, _) = CursorManager::interpolate_at(&history, Duration::from_millis(100));
        assert_eq!(p, pos(100.0, 200.0));
        let (p, v) = CursorManager::interpolate_at(&history, Duration::from_millis(999));
        assert_eq!(p, pos(100.0, 200.0));
        assert_eq!(v, pos(0.0, 0.0));
    }

    #[test]
    fn stretch_for_speed_is_identity_at_rest_and_saturates_monotonically() {
        assert_eq!(CursorManager::stretch_for_speed(0.0), 1.0);

        let slow = CursorManager::stretch_for_speed(100.0);
        let half = CursorManager::stretch_for_speed(TRAIL_STRETCH_HALF_SPEED);
        let fast = CursorManager::stretch_for_speed(1_000_000.0);

        assert!(1.0 < slow && slow < half);
        assert!((half - (1.0 + (TRAIL_MAX_STRETCH - 1.0) / 2.0)).abs() < 1e-5);
        assert!(half < fast);
        assert!(fast < TRAIL_MAX_STRETCH);
    }

    // A faster gesture should produce more elongated trail copies, not just repositioned ones.
    #[test]
    fn trail_positions_stretch_more_for_faster_movement() {
        let slow = manager_with_trail();
        for i in 0..10u64 {
            slow.record_trail_sample(Duration::from_millis(i * 5), pos(i as f64, 0.0));
        }

        let fast = manager_with_trail();
        for i in 0..10u64 {
            fast.record_trail_sample(Duration::from_millis(i * 5), pos(i as f64 * 50.0, 0.0));
        }

        let now = Duration::from_millis(45);
        let slow_stretch = slow.trail_positions(now)[0].stretch;
        let fast_stretch = fast.trail_positions(now)[0].stretch;

        assert!(slow_stretch < fast_stretch);
    }

    /// Populates `history` directly (bypassing `record_trail_sample`'s pruning) with samples
    /// every `step_ms`, spanning more than `TRAIL_DURATION` before `now_ms`.
    fn inject_history(manager: &CursorManager, now_ms: u64, step_ms: u64) {
        let mut history = manager.trail_history.borrow_mut();
        history.clear();

        let span_ms = TRAIL_DURATION.as_millis() as u64 + 20;
        let mut t_ms = now_ms.saturating_sub(span_ms);
        while t_ms <= now_ms {
            history.push_back((Duration::from_millis(t_ms), pos(t_ms as f64, 0.0)));
            t_ms += step_ms;
        }
    }

    // The copy count must not depend on how densely samples were recorded.
    #[test]
    fn trail_positions_resamples_at_a_fixed_count_regardless_of_raw_sample_density() {
        let now = Duration::from_millis(1_000);

        let coarse = manager_with_trail();
        inject_history(&coarse, 1_000, 40);
        assert_eq!(coarse.trail_positions(now).len(), TRAIL_COPY_COUNT);

        let fine = manager_with_trail();
        inject_history(&fine, 1_000, 2);
        assert_eq!(fine.trail_positions(now).len(), TRAIL_COPY_COUNT);
    }

    #[test]
    fn trail_positions_skips_copies_older_than_the_oldest_sample() {
        let manager = manager_with_trail();

        // Trail just started: not enough history yet to cover the full window.
        manager.record_trail_sample(Duration::from_millis(100), pos(0.0, 0.0));
        manager.record_trail_sample(Duration::from_millis(110), pos(5.0, 0.0));

        assert!(manager.trail_positions(Duration::from_millis(110)).len() < TRAIL_COPY_COUNT);
    }
}
