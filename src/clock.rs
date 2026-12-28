// SPDX-License-Identifier: MPL-2.0

use cosmic_bg_config::ClockSize;
use cosmic_text::{Attrs, Buffer, Color, Family, FontSystem, Metrics, Shaping, SwashCache};
use icu_datetime::fieldsets;
use icu_datetime::input::{Date, DateTime, Time};
use icu_datetime::options::TimePrecision;
use icu_datetime::{DateTimeFormatter, DateTimeFormatterPreferences};
use icu_locale_core::preferences::extensions::unicode::keywords::HourCycle;
use icu_locale_core::{Locale, locale};
use sctk::reexports::client::protocol::wl_output::WlOutput;
use sctk::reexports::protocols::wp::viewporter::client::wp_viewport;
use sctk::shell::wlr_layer::LayerSurface;
use sctk::shm::slot::SlotPool;
use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const TIME_APPLET: &str = "com.system76.CosmicAppletTime";
pub const TIME_APPLET_VERSION: u64 = 1;
pub const MILITARY_TIME: &str = "military_time";

#[derive(Debug)]
pub struct ClockLayer {
    pub layer: LayerSurface,
    pub viewport: wp_viewport::WpViewport,
    pub wl_output: WlOutput,
    pub pool: Option<SlotPool>,
    pub size: Option<(u32, u32)>,
    pub requested: Option<(u32, u32)>,
    pub fractional_scale: u32,
}

impl Drop for ClockLayer {
    fn drop(&mut self) {
        self.viewport.destroy();
    }
}

pub struct Frame {
    pub size: (u32, u32),
    pub buffer_size: (u32, u32),
    pub pixels: Vec<u8>,
}

pub struct Renderer {
    font_system: FontSystem,
    swash: SwashCache,
    locale: Locale,
}

impl fmt::Debug for Renderer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Renderer")
            .field("locale", &self.locale)
            .finish_non_exhaustive()
    }
}

impl Renderer {
    pub fn new() -> Self {
        Self {
            font_system: FontSystem::new(),
            swash: SwashCache::new(),
            locale: locale(),
        }
    }

    pub fn render(
        &mut self,
        size: ClockSize,
        color: [f32; 3],
        military_time: bool,
        output: (u32, u32),
        fractional_scale: u32,
    ) -> Option<Frame> {
        let factor = match size {
            ClockSize::Small => 0.06,
            ClockSize::Medium => 0.1,
            ClockSize::Large => 0.15,
        };
        let (time, date) = now(&self.locale, military_time)?;
        let scale = to_f32(fractional_scale) / 120.0;
        let time_size = to_f32(output.0.min(output.1)) * factor * scale;
        let date_size = time_size * 0.3;
        let pad = (time_size * 0.1).ceil();

        let mut time = self.line(&time, time_size);
        let mut date = self.line(&date, date_size);
        let (time_width, time_height) = extent(&time);
        let (date_width, date_height) = extent(&date);

        let width = time_width.max(date_width) + 2.0 * pad;
        let height = time_height + date_height + 2.0 * pad;
        let size = (to_u32(width / scale), to_u32(height / scale));
        let buffer_size = (
            to_u32(to_f32(size.0) * scale),
            to_u32(to_f32(size.1) * scale),
        );

        let mut pixels = vec![0; buffer_size.0 as usize * buffer_size.1 as usize * 4];
        let color = Color::rgb(channel(color[0]), channel(color[1]), channel(color[2]));
        let buffer_width = to_f32(buffer_size.0);
        for (buffer, line_width, top) in [
            (&mut time, time_width, pad),
            (&mut date, date_width, pad + time_height),
        ] {
            let left = to_i32((buffer_width - line_width) / 2.0);
            let top = to_i32(top);
            buffer.draw(
                &mut self.font_system,
                &mut self.swash,
                color,
                |x, y, w, h, color| {
                    for dy in 0..h.cast_signed() {
                        for dx in 0..w.cast_signed() {
                            blend(&mut pixels, buffer_size, left + x + dx, top + y + dy, color);
                        }
                    }
                },
            );
        }

        Some(Frame {
            size,
            buffer_size,
            pixels,
        })
    }

    fn line(&mut self, text: &str, size: f32) -> Buffer {
        let mut buffer = Buffer::new(&mut self.font_system, Metrics::new(size, size * 1.2));
        buffer.set_text(
            text,
            &Attrs::new().family(Family::SansSerif),
            Shaping::Advanced,
            None,
        );
        buffer.shape_until_scroll(&mut self.font_system, false);
        buffer
    }
}

pub fn until_next_minute() -> Duration {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() % 60_000);
    Duration::from_millis(60_020 - u64::try_from(elapsed).unwrap_or(0))
}

fn now(locale: &Locale, military_time: bool) -> Option<(String, String)> {
    let now = jiff::ZonedDateTime::now();
    let datetime = DateTime {
        date: Date::try_new_iso(
            i32::from(now.year()),
            u8::try_from(now.month()).ok()?,
            u8::try_from(now.day()).ok()?,
        )
        .ok()?,
        time: Time::try_new(
            u8::try_from(now.hour()).ok()?,
            u8::try_from(now.minute()).ok()?,
            0,
            0,
        )
        .ok()?,
    };

    let mut prefs = DateTimeFormatterPreferences::from(locale);
    prefs.hour_cycle = Some(if military_time {
        HourCycle::H23
    } else {
        HourCycle::H12
    });
    let time = DateTimeFormatter::try_new(
        prefs,
        fieldsets::T::medium().with_time_precision(TimePrecision::Minute),
    )
    .ok()?
    .format(&datetime)
    .to_string();
    let date = DateTimeFormatter::try_new(
        DateTimeFormatterPreferences::from(locale),
        fieldsets::MDE::long(),
    )
    .ok()?
    .format(&datetime)
    .to_string();

    Some((time, date))
}

fn locale() -> Locale {
    ["LC_ALL", "LC_TIME", "LANG"]
        .into_iter()
        .filter_map(|var| std::env::var(var).ok())
        .find(|value| !value.is_empty())
        .and_then(|value| {
            let tag = value
                .split(['.', '@'])
                .next()
                .unwrap_or_default()
                .replace('_', "-");
            Locale::try_from_str(&tag).ok()
        })
        .unwrap_or(locale!("en-US"))
}

fn extent(buffer: &Buffer) -> (f32, f32) {
    buffer
        .layout_runs()
        .fold((0.0, 0.0), |(width, height), run| {
            (width.max(run.line_w), height + run.line_height)
        })
}

fn blend(pixels: &mut [u8], (width, height): (u32, u32), x: i32, y: i32, color: Color) {
    let (Ok(x), Ok(y)) = (u32::try_from(x), u32::try_from(y)) else {
        return;
    };
    let alpha = u32::from(color.a());
    if x >= width || y >= height || alpha == 0 {
        return;
    }

    let index = (y as usize * width as usize + x as usize) * 4;
    let keep = 255 - alpha;
    for (offset, value) in [color.b(), color.g(), color.r(), 0xFF]
        .into_iter()
        .enumerate()
    {
        let channel = &mut pixels[index + offset];
        let mixed = (u32::from(value) * alpha + u32::from(*channel) * keep) / 255;
        *channel = u8::try_from(mixed).unwrap_or(u8::MAX);
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn channel(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0).round() as u8
}

#[allow(clippy::cast_precision_loss)]
const fn to_f32(value: u32) -> f32 {
    value as f32
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn to_u32(value: f32) -> u32 {
    value.ceil().max(1.0) as u32
}

#[allow(clippy::cast_possible_truncation)]
fn to_i32(value: f32) -> i32 {
    value.round() as i32
}
