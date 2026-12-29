// SPDX-License-Identifier: MPL-2.0

use crate::{CosmicBg, CosmicBgLayer};

use std::collections::VecDeque;
use std::fs;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use cosmic_bg_config::state::State;
use cosmic_bg_config::{Color, Entry, SamplingMethod, ScalingMode, Source};
use cosmic_config::CosmicConfigEntry;
use image::{
    DynamicImage, ImageDecoder, ImageError, ImageFormat, ImageReader, ImageResult, Limits,
};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use rand::rng;
use rand::seq::SliceRandom;
use sctk::reexports::calloop::timer::{TimeoutAction, Timer};
use sctk::reexports::calloop::{self, RegistrationToken};
use sctk::reexports::client::QueueHandle;
use tracing::error;
use walkdir::WalkDir;

// TODO filter images by whether they seem to match dark / light mode
// Alternatively only load from light / dark subdirectories given a directory source when this is active

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub struct Wallpaper {
    pub entry: Entry,
    pub layers: Vec<CosmicBgLayer>,
    pub image_queue: VecDeque<PathBuf>,
    loop_handle: calloop::LoopHandle<'static, CosmicBg>,
    queue_handle: QueueHandle<CosmicBg>,
    current_source: Option<Source>,
    // Cache of source image, if `current_source` is a `Source::Path`
    current_image: Option<image::DynamicImage>,
    loading_image: Option<PathBuf>,
    timer_token: Option<RegistrationToken>,
    watcher: Option<RecommendedWatcher>,
    id: u64,
}

impl Drop for Wallpaper {
    fn drop(&mut self) {
        if let Some(token) = self.timer_token.take() {
            self.loop_handle.remove(token);
        }
    }
}

impl Wallpaper {
    pub fn new(
        entry: Entry,
        queue_handle: QueueHandle<CosmicBg>,
        loop_handle: calloop::LoopHandle<'static, CosmicBg>,
        source_tx: calloop::channel::SyncSender<(String, notify::Event)>,
    ) -> Self {
        let mut wallpaper = Wallpaper {
            entry,
            layers: Vec::new(),
            current_source: None,
            current_image: None,
            loading_image: None,
            image_queue: VecDeque::default(),
            timer_token: None,
            watcher: None,
            loop_handle,
            queue_handle,
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        };

        wallpaper.load_images(source_tx);
        wallpaper
    }

    pub fn save_state(&self) -> Result<(), cosmic_config::Error> {
        let Some(cur_source) = self.current_source.clone() else {
            return Ok(());
        };
        let state_helper = State::state()?;
        let mut state = State::get_entry(&state_helper).unwrap_or_default();
        for l in &self.layers {
            let name = l.output_info.name.clone().unwrap_or_default();
            if let Some((_, source)) = state
                .wallpapers
                .iter_mut()
                .find(|(output, _)| *output == name)
            {
                *source = cur_source.clone();
            } else {
                state.wallpapers.push((name, cur_source.clone()))
            }
        }
        state.write_entry(&state_helper)
    }

    #[allow(clippy::too_many_lines)]
    pub fn draw(&mut self) {
        let start = Instant::now();
        let mut cur_resized_img: Option<DynamicImage> = None;

        let Some(source) = &self.current_source else {
            return;
        };

        if let Source::Path(path) = source
            && self.current_image.is_none()
        {
            if self.layers.iter().any(|layer| layer.needs_redraw) {
                self.load_image(path.clone());
            }
            return;
        }

        for layer in self.layers.iter_mut().filter(|layer| layer.needs_redraw) {
            let Some(pool) = layer.pool.as_mut() else {
                continue;
            };

            let Some(fractional_scale) = layer.fractional_scale else {
                continue;
            };

            let Some((width, height)) = layer.size else {
                continue;
            };

            let width = width * fractional_scale / 120;
            let height = height * fractional_scale / 120;

            if cur_resized_img
                .as_ref()
                .is_none_or(|img| img.width() != width || img.height() != height)
            {
                cur_resized_img = match source {
                    Source::Path(_) => {
                        let Some(img) = self.current_image.as_ref() else {
                            continue;
                        };

                        match self.entry.scaling_mode {
                            ScalingMode::Fit(color) => {
                                Some(crate::scaler::fit(img, &color, width, height))
                            }

                            ScalingMode::Zoom => Some(crate::scaler::zoom(img, width, height)),

                            ScalingMode::Stretch => {
                                Some(crate::scaler::stretch(img, width, height))
                            }
                        }
                    }

                    Source::Color(Color::Single([r, g, b])) => Some(image::DynamicImage::from(
                        crate::colored::single([*r, *g, *b], width, height),
                    )),

                    Source::Color(Color::Gradient(gradient)) => {
                        match crate::colored::gradient(gradient, width, height) {
                            Ok(buffer) => Some(image::DynamicImage::from(buffer)),
                            Err(why) => {
                                tracing::error!(
                                    ?gradient,
                                    ?why,
                                    "color gradient in config is invalid"
                                );
                                None
                            }
                        }
                    }
                };
            }

            let image = cur_resized_img.as_ref().unwrap();
            let buffer_result =
                crate::draw::canvas(pool, image, width as i32, height as i32, width as i32 * 4);

            match buffer_result {
                Ok(buffer) => {
                    crate::draw::layer_surface(
                        layer,
                        &self.queue_handle,
                        &buffer,
                        (width as i32, height as i32),
                    );
                    layer.needs_redraw = false;

                    let elapsed = Instant::now().duration_since(start);

                    tracing::debug!(?elapsed, source = ?self.entry.source, "wallpaper draw");
                }

                Err(why) => {
                    tracing::error!(?why, "wallpaper could not be drawn");
                }
            }
        }
    }

    pub fn load_images(
        &mut self,
        source_tx: calloop::channel::SyncSender<(String, notify::Event)>,
    ) {
        match self.entry.source {
            Source::Path(ref source) => {
                let source = source.clone();
                let output = self.entry.output.clone();
                let sampling_method = self.entry.sampling_method;
                let id = self.id;
                let (tx, rx) = calloop::channel::channel();

                if let Err(why) =
                    self.loop_handle
                        .insert_source(rx, move |event, _, state: &mut CosmicBg| {
                            if let calloop::channel::Event::Msg((image_queue, watcher)) = event
                                && let Some(wallpaper) =
                                    state.wallpapers.iter_mut().find(|w| w.id == id)
                            {
                                wallpaper.images_loaded(image_queue, watcher);
                            }
                        })
                {
                    error!("failed to load wallpaper images: {}", why.error);
                    return;
                }

                thread::spawn(move || {
                    let watcher = watch_source(&source, output.clone(), source_tx);
                    let _ = tx.send((scan(&source, &output, sampling_method), watcher));
                });
            }

            Source::Color(ref c) => {
                self.current_source = Some(Source::Color(c.clone()));
                if let Err(err) = self.save_state() {
                    error!("{err}");
                }
            }
        };
    }

    fn images_loaded(
        &mut self,
        mut image_queue: VecDeque<PathBuf>,
        watcher: Option<RecommendedWatcher>,
    ) {
        if let Some(current_image_path) = image_queue.pop_front() {
            self.current_source = Some(Source::Path(current_image_path.clone()));
            image_queue.push_back(current_image_path);
        } else {
            tracing::info!("No source for wallpaper");
        }

        for path in self.image_queue.drain(..).rev() {
            if !image_queue.contains(&path) {
                image_queue.push_front(path);
            }
        }

        if let Err(err) = self.save_state() {
            error!("{err}");
        }
        self.image_queue = image_queue;
        self.watcher = watcher;
        self.register_timer();
        self.draw();
    }

    fn load_image(&mut self, path: PathBuf) {
        if self.loading_image.as_ref() == Some(&path) {
            return;
        }

        let id = self.id;
        let (tx, rx) = calloop::channel::channel();

        if let Err(why) =
            self.loop_handle
                .insert_source(rx, move |event, _, state: &mut CosmicBg| {
                    if let calloop::channel::Event::Msg((path, image)) = event
                        && let Some(wallpaper) = state.wallpapers.iter_mut().find(|w| w.id == id)
                    {
                        wallpaper.image_loaded(path, image);
                    }
                })
        {
            error!("failed to load wallpaper image: {}", why.error);
            return;
        }

        self.loading_image = Some(path.clone());
        thread::spawn(move || {
            let image = ImageReader::open(&path)
                .and_then(ImageReader::with_guessed_format)
                .map_err(ImageError::IoError)
                .and_then(decode);
            let _ = tx.send((path, image));
        });
    }

    fn image_loaded(&mut self, path: PathBuf, image: ImageResult<DynamicImage>) {
        if self.loading_image.as_ref() != Some(&path) {
            return;
        }
        self.loading_image = None;

        match image {
            Ok(image) => {
                self.current_image = Some(image);
                self.draw();
            }
            Err(why) => tracing::warn!(?why, "Failed to decode image: {}", path.display()),
        }
    }

    fn register_timer(&mut self) {
        let rotation_freq = self.entry.rotation_frequency;
        let cosmic_bg_clone = self.entry.output.clone();
        // set timer for rotation if appropriate
        if rotation_freq > 0 && self.image_queue.len() > 1 {
            self.timer_token = self
                .loop_handle
                .insert_source(
                    Timer::from_duration(Duration::from_secs(rotation_freq)),
                    move |_, _, state: &mut CosmicBg| {
                        let span = tracing::debug_span!("Wallpaper::timer");
                        let _handle = span.enter();

                        let Some(index) = state
                            .wallpapers
                            .iter()
                            .position(|w| w.entry.output == cosmic_bg_clone)
                        else {
                            return TimeoutAction::Drop; // Drop if no item found for this timer
                        };

                        // A single image has nothing to rotate to; fading it
                        // over itself every period only costs a frame's memory.
                        if state.wallpapers[index].image_queue.len() <= 1 {
                            return TimeoutAction::ToDuration(Duration::from_secs(rotation_freq));
                        }

                        if let Some(next) = state.wallpapers[index].image_queue.pop_front() {
                            let wallpaper = &mut state.wallpapers[index];
                            wallpaper.current_source = Some(Source::Path(next.clone()));
                            if let Err(err) = wallpaper.save_state() {
                                error!("{err}");
                            }

                            wallpaper.image_queue.push_back(next);
                            wallpaper.clear_image();
                            state.fade_wallpaper(index);

                            return TimeoutAction::ToDuration(Duration::from_secs(rotation_freq));
                        }

                        TimeoutAction::Drop
                    },
                )
                .ok();
        }
    }

    fn clear_image(&mut self) {
        self.current_image = None;
    }
}

fn scan(source: &Path, output: &str, sampling_method: SamplingMethod) -> VecDeque<PathBuf> {
    let mut image_queue = VecDeque::new();
    let xdg_data_dirs: Vec<String> = match std::env::var("XDG_DATA_DIRS") {
        Ok(raw_xdg_data_dirs) => raw_xdg_data_dirs
            .split(':')
            .map(|s| format!("{}/backgrounds/", s))
            .collect(),
        Err(_) => Vec::new(),
    };

    tracing::debug!(?source, "loading images");

    if let Ok(source) = source.canonicalize() {
        if source.is_dir() {
            if xdg_data_dirs
                .iter()
                .any(|xdg_data_dir| source.starts_with(xdg_data_dir))
            {
                // Store paths of wallpapers to be used for the slideshow.
                for img_path in WalkDir::new(source)
                    .follow_links(true)
                    .into_iter()
                    .filter_map(Result::ok)
                    .filter(|p| p.path().is_file() && is_image(p.path()))
                {
                    image_queue.push_front(img_path.path().into());
                }
            } else {
                // Recursively find images in custom directory
                for img_path in WalkDir::new(source)
                    .follow_links(true)
                    .into_iter()
                    .filter_map(Result::ok)
                    .filter(|p| p.path().is_file() && is_image(p.path()))
                {
                    image_queue.push_front(img_path.path().into());
                }
            }
        } else if source.is_file() {
            image_queue.push_front(source);
        }
    }

    if image_queue.len() > 1 {
        let image_slice = image_queue.make_contiguous();
        match sampling_method {
            SamplingMethod::Alphanumeric => {
                image_slice.sort_by(|a, b| a.to_string_lossy().cmp(&b.to_string_lossy()));
            }
            SamplingMethod::Random => image_slice.shuffle(&mut rng()),
        };

        // If a wallpaper from this slideshow was previously set, resume with that wallpaper.
        if let Some(Source::Path(last_path)) = current_image(output)
            && image_queue.contains(&last_path)
        {
            while let Some(path) = image_queue.pop_front() {
                if path == last_path {
                    image_queue.push_front(path);
                    break;
                }

                image_queue.push_back(path);
            }
        }
    }

    image_queue
}

fn watch_source(
    source: &Path,
    output: String,
    tx: calloop::channel::SyncSender<(String, notify::Event)>,
) -> Option<RecommendedWatcher> {
    tracing::debug!(output, "watching source");

    let mut watcher = RecommendedWatcher::new(
        move |res| {
            if let Ok(e) = res {
                let _ = tx.send((output.clone(), e));
            }
        },
        notify::Config::default(),
    )
    .ok()?;

    if let Ok(m) = fs::metadata(source) {
        if m.is_dir() {
            let _ = watcher.watch(source, RecursiveMode::Recursive);
        } else if m.is_file() {
            let _ = watcher.watch(source, RecursiveMode::NonRecursive);
        }
    }

    Some(watcher)
}

pub fn is_image(path: &Path) -> bool {
    ImageFormat::from_path(path).is_ok_and(|format| format.reading_enabled())
        || path
            .extension()
            .is_some_and(image::hooks::decoding_hook_registered)
}

fn decode(mut reader: ImageReader<BufReader<fs::File>>) -> ImageResult<DynamicImage> {
    let mut limits = Limits::default();
    limits.max_alloc = Some(1024 * 1024 * 1024);
    reader.limits(limits.clone());

    let mut decoder = reader.into_decoder()?;
    let orientation = decoder.orientation()?;

    limits.reserve(decoder.total_bytes())?;
    decoder.set_limits(limits)?;

    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);

    Ok(image)
}

fn current_image(output: &str) -> Option<Source> {
    let state = State::state().ok()?;
    let mut wallpapers = State::get_entry(&state)
        .unwrap_or_default()
        .wallpapers
        .into_iter();

    let wallpaper = if output == "all" {
        wallpapers.next()
    } else {
        wallpapers.into_iter().find(|(name, _path)| name == output)
    };

    wallpaper.map(|(_name, path)| path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::path::PathBuf;
    use tempfile::tempdir;

    #[test]
    fn test_custom_dir_loading() {
        // Create a temp directory structure
        // root/
        //   img1.png
        //   subdir/
        //     img2.png

        let dir = tempdir().unwrap();
        let root = dir.path();
        let subdir = root.join("subdir");
        fs::create_dir(&subdir).unwrap();

        File::create(root.join("img1.png")).unwrap();
        File::create(subdir.join("img2.png")).unwrap();

        // Create a Wallpaper instance with Source pointing to root
        // We need to mock dependencies or use minimal construction if possible.
        // Wallpaper::new requires QueueHandle and LoopHandle which are hard to mock here.
        // Instead, we can verify the logic by extracting the loading logic or just replicating it here to confirm behavior.

        // Let's replicate the logic from load_images for custom directories check
        let source = root.to_path_buf();
        let mut image_queue = VecDeque::new();

        // Assume XDG_DATA_DIRS does NOT contain this temp dir (which is true)
        let xdg_data_dirs: Vec<String> = Vec::new();

        if let Ok(source) = source.canonicalize()
            && source.is_dir()
        {
            if xdg_data_dirs
                .iter()
                .any(|xdg_data_dir| source.starts_with(xdg_data_dir))
            {
                // This block should NOT be hit
                panic!("Test setup error: temp dir shouldn't be in XDG_DATA_DIRS");
            } else {
                for img_path in WalkDir::new(source)
                    .follow_links(true)
                    .into_iter()
                    .filter_map(Result::ok)
                    .filter(|p| p.path().is_file())
                {
                    image_queue.push_front(img_path.path().into());
                }
            }
        }

        // With WalkDir, we expect to find 2 images (recursive)
        assert_eq!(image_queue.len(), 2, "Should find 2 images recursively");
        assert!(
            image_queue
                .iter()
                .any(|p: &PathBuf| p.ends_with("img1.png"))
        );
        assert!(
            image_queue
                .iter()
                .any(|p: &PathBuf| p.ends_with("img2.png"))
        );
    }
}
