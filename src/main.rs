use eframe::{egui, App, Frame};
use std::cmp::Ordering;
use std::ffi::{c_char, c_void, CString};
use std::os::unix::ffi::OsStrExt;
use std::time::SystemTime;
use image::codecs::gif::GifDecoder;
use image::{AnimationDecoder, DynamicImage, ImageFormat, ImageReader, RgbaImage};
use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const APP_ID: &str = "timba";
const ICON: &[u8] = include_bytes!("../img/icon.png");
// GIFs with 0 delay are usually meant to play at ~10fps (browser behaviour).
const MIN_FRAME_DELAY: Duration = Duration::from_millis(20);
const DEFAULT_FRAME_DELAY: Duration = Duration::from_millis(100);

struct TimbaApp {
    texture: Option<egui::TextureHandle>,
    image_path: Option<PathBuf>,
    error_message: Option<String>,
    original_size: Option<egui::Vec2>,
    gif_frames: Option<Vec<(egui::ColorImage, Duration)>>,
    current_frame: usize,
    last_frame_time: Instant,
    is_maximized: bool,
    history: Vec<PathBuf>,
    history_index: usize,
    /// Paths read from stdin when started with --stdin.
    stdin_paths: mpsc::Receiver<PathBuf>,
}

impl App for TimbaApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut Frame) {
        let ctx = ui.ctx().clone();

        if let Some(real_maximized_state) = ui.input(|i| i.viewport().maximized) {
            self.is_maximized = real_maximized_state;
        }

        let mut load_path = None;

        while let Ok(path) = self.stdin_paths.try_recv() {
            load_path = Some(path);
        }

        ui.input(|i| {
            if let Some(path) = i.raw.dropped_files.first().and_then(|f| f.path.clone()) {
                load_path = Some(path);
            }
        });

        if let Some(path) = load_path {
            let path = fs::canonicalize(&path).unwrap_or(path);

            self.history_index = match self.history.iter().position(|p| p == &path) {
                Some(index) => index,
                None => {
                    self.history.push(path.clone());
                    self.history.len() - 1
                }
            };

            self.open(path, &ctx);
        } else if self.image_path.is_some()
            && self.texture.is_none()
            && self.error_message.is_none()
        {
            // The image passed on the command line is loaded on the first
            // frame, once the context knows the GPU's max texture size.
            self.load_image(&ctx);
        }

        let scroll_y = ui.input(|i| {
            i.events
                .iter()
                .map(|event| match event {
                    egui::Event::MouseWheel { delta, .. } => delta.y,
                    _ => 0.0,
                })
                .sum::<f32>()
        });

        if scroll_y != 0.0 && !self.history.is_empty() {
            let mut new_index = self.history_index;

            if scroll_y > 0.0 {
                new_index = new_index.saturating_sub(1);
            } else if new_index + 1 < self.history.len() {
                new_index += 1;
            }

            if new_index != self.history_index {
                self.history_index = new_index;
                self.open(self.history[new_index].clone(), &ctx);
            }
        }

        let step = ui.input(|i| {
            i.key_pressed(egui::Key::ArrowRight) as isize
                - i.key_pressed(egui::Key::ArrowLeft) as isize
        });

        if step != 0 {
            let sibling = self.image_path.as_deref().and_then(|p| sibling_image(p, step));

            if let Some(path) = sibling {
                self.open(path, &ctx);
            }
        }

        self.advance_animation(&ctx);

        let response = egui::CentralPanel::default()
            .show(ui, |ui| {
                ui.set_min_size(egui::Vec2::ZERO);

                if let Some(error) = &self.error_message {
                    ui.centered_and_justified(|ui| ui.label(format!("Error: {}", error)));
                    return;
                }

                match (&self.texture, self.original_size) {
                    (Some(texture), Some(original_size)) => {
                        let available_size = ui.available_size();
                        let scale = (available_size.x / original_size.x)
                            .min(available_size.y / original_size.y);
                        let displayed_size = original_size * scale;

                        ui.vertical_centered(|ui| {
                            ui.add_space(((available_size.y - displayed_size.y) / 2.0).max(0.0));
                            ui.add(egui::Image::new(texture).fit_to_exact_size(displayed_size));
                        });
                    }
                    _ => {
                        let text = if self.image_path.is_some() {
                            "Loading image..."
                        } else {
                            "Drop an image here"
                        };
                        ui.centered_and_justified(|ui| ui.label(text));
                    }
                }
            })
            .response;

        // Single click handler for the whole window (the image does not sense
        // clicks itself, so a double click can't toggle maximize twice).
        let interact_response = response.interact(egui::Sense::click());

        if interact_response.double_clicked() {
            self.is_maximized = !self.is_maximized;
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(self.is_maximized));
        }

        if interact_response.secondary_clicked() {
            if let Some(path) = &self.image_path {
                ctx.copy_text(path.to_string_lossy().into_owned());
            }
        }
    }
}

impl TimbaApp {
    fn new(image_path: Option<PathBuf>, stdin_paths: mpsc::Receiver<PathBuf>) -> Self {
        Self {
            texture: None,
            history: image_path.iter().cloned().collect(),
            image_path,
            error_message: None,
            original_size: None,
            gif_frames: None,
            current_frame: 0,
            last_frame_time: Instant::now(),
            is_maximized: false,
            history_index: 0,
            stdin_paths,
        }
    }

    fn open(&mut self, path: PathBuf, ctx: &egui::Context) {
        self.image_path = Some(path);
        self.load_image(ctx);
    }

    fn load_image(&mut self, ctx: &egui::Context) {
        // Images are drawn only once both texture and original_size are set.
        self.texture = None;
        self.error_message = None;
        self.original_size = None;
        self.gif_frames = None;
        self.current_frame = 0;

        let Some(path) = self.image_path.clone() else {
            return;
        };

        let title = path
            .file_name()
            .map(|n| format!("{} - Timba", n.to_string_lossy()))
            .unwrap_or_else(|| "Timba".to_owned());
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));

        let max_side = ctx.input(|i| i.max_texture_side);

        let result = match ImageReader::open(&path).and_then(|r| r.with_guessed_format()) {
            Ok(reader) if reader.format() == Some(ImageFormat::Gif) => {
                load_gif(&path, max_side).map(|frames| self.set_frames(frames, ctx))
            }
            Ok(reader) => reader
                .decode()
                .map_err(|e| format!("Failed to load image: {}", e))
                .map(|img| self.set_static(img, max_side, &path, ctx)),
            Err(e) => Err(format!("Failed to open file: {}", e)),
        };

        if let Err(err) = result {
            eprintln!("{}: {}", path.display(), err);
            self.error_message = Some(err);
        }

        ctx.request_repaint();
    }

    fn set_static(
        &mut self,
        img: DynamicImage,
        max_side: usize,
        path: &Path,
        ctx: &egui::Context,
    ) {
        self.original_size = Some(egui::vec2(img.width() as f32, img.height() as f32));
        let rgba = fit_texture(img.to_rgba8(), max_side);

        let name = path
            .file_name()
            .unwrap_or_else(|| OsStr::new("image"))
            .to_string_lossy();

        self.texture = Some(ctx.load_texture(name, to_color_image(rgba), egui::TextureOptions::LINEAR));
    }

    fn set_frames(&mut self, frames: Vec<(egui::ColorImage, Duration)>, ctx: &egui::Context) {
        self.current_frame = 0;
        self.last_frame_time = Instant::now();

        // Only the aspect ratio matters here: the image is scaled to fit the window.
        let [w, h] = frames[0].0.size;
        self.original_size = Some(egui::vec2(w as f32, h as f32));

        if frames.len() == 1 {
            let (image, _) = frames.into_iter().next().unwrap();
            self.texture = Some(ctx.load_texture("gif", image, egui::TextureOptions::LINEAR));
            return;
        }

        self.texture = Some(ctx.load_texture(
            "gif",
            frames[0].0.clone(),
            egui::TextureOptions::LINEAR,
        ));
        self.gif_frames = Some(frames);
    }

    fn advance_animation(&mut self, ctx: &egui::Context) {
        let Some(frames) = &self.gif_frames else {
            return;
        };

        let now = Instant::now();
        let mut elapsed = now.duration_since(self.last_frame_time);
        let mut changed = false;

        // Skip frames if we fell behind (e.g. window was hidden).
        while elapsed >= frames[self.current_frame].1 {
            elapsed -= frames[self.current_frame].1;
            self.current_frame = (self.current_frame + 1) % frames.len();
            changed = true;
        }

        if changed {
            self.last_frame_time = now - elapsed;

            if let Some(texture) = &mut self.texture {
                texture.set(frames[self.current_frame].0.clone(), egui::TextureOptions::LINEAR);
            }
        }

        ctx.request_repaint_after(frames[self.current_frame].1.saturating_sub(elapsed));
    }
}

fn to_color_image(rgba: RgbaImage) -> egui::ColorImage {
    let size = [rgba.width() as usize, rgba.height() as usize];
    egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw())
}

/// Downscale images that exceed the GPU's maximum texture size; uploading
/// them as-is makes the renderer panic.
fn fit_texture(rgba: RgbaImage, max_side: usize) -> RgbaImage {
    let (w, h) = rgba.dimensions();
    let max_side = max_side as u32;

    if w <= max_side && h <= max_side {
        return rgba;
    }

    let scale = max_side as f64 / w.max(h) as f64;
    let nw = ((w as f64 * scale).round() as u32).clamp(1, max_side);
    let nh = ((h as f64 * scale).round() as u32).clamp(1, max_side);
    image::imageops::resize(&rgba, nw, nh, image::imageops::FilterType::Triangle)
}

fn load_gif(path: &Path, max_side: usize) -> Result<Vec<(egui::ColorImage, Duration)>, String> {
    let file = fs::File::open(path).map_err(|e| format!("Failed to open file: {}", e))?;
    let decoder = GifDecoder::new(BufReader::new(file))
        .map_err(|e| format!("Failed to initialize GIF decoder: {}", e))?;

    let mut gif_frames = Vec::new();

    for frame in decoder.into_frames() {
        let frame = match frame {
            Ok(frame) => frame,
            // Truncated GIFs are common; show whatever decoded fine.
            Err(e) if !gif_frames.is_empty() => {
                eprintln!("{}: stopping at bad frame: {}", path.display(), e);
                break;
            }
            Err(e) => return Err(format!("Failed to decode frame: {}", e)),
        };

        let mut duration: Duration = frame.delay().into();

        if duration < MIN_FRAME_DELAY {
            duration = DEFAULT_FRAME_DELAY;
        }

        let rgba = fit_texture(frame.into_buffer(), max_side);
        gif_frames.push((to_color_image(rgba), duration));
    }

    if gif_frames.is_empty() {
        return Err("GIF contains no frames".to_owned());
    }

    Ok(gif_frames)
}

extern "C" {
    fn getxattr(path: *const c_char, name: *const c_char, value: *mut c_void, size: usize)
        -> isize;
}

fn read_xattr(path: &Path, name: &str) -> Option<String> {
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let name = CString::new(name).ok()?;
    let mut buf = vec![0u8; 4096];

    // SAFETY: both strings are NUL terminated and buf is valid for buf.len() bytes.
    let len = unsafe { getxattr(path.as_ptr(), name.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };

    buf.truncate(usize::try_from(len).ok()?);
    String::from_utf8(buf).ok()
}

/// Value of `key` inside `[group]` of a KConfig (INI style) text.
fn ini_value(text: &str, group: &str, key: &str) -> Option<String> {
    let mut in_group = false;

    for line in text.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            in_group = name == group;
        } else if in_group {
            if let Some((k, v)) = line.split_once('=') {
                if k.trim() == key {
                    return Some(v.trim().to_owned());
                }
            }
        }
    }

    None
}

fn xdg_dir(var: &str, home_fallback: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(home_fallback)))
}

/// KConfig date-time ("2026,4,2,23,49,43.398") as comparable numbers.
fn parse_timestamp(text: &str) -> Option<Vec<f64>> {
    text.split(',').map(|part| part.trim().parse().ok()).collect()
}

fn is_downloads_dir(dir: &Path) -> bool {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return false;
    };

    let configured = xdg_dir("XDG_CONFIG_HOME", ".config")
        .and_then(|d| fs::read_to_string(d.join("user-dirs.dirs")).ok())
        .and_then(|text| {
            let line = text.lines().find_map(|l| l.trim().strip_prefix("XDG_DOWNLOAD_DIR="))?;
            let value = line.trim_matches('"');

            Some(match value.strip_prefix("$HOME") {
                Some(rest) => home.join(rest.trim_start_matches('/')),
                None => PathBuf::from(value),
            })
        });

    let downloads = configured.unwrap_or_else(|| home.join("Downloads"));
    fs::canonicalize(&downloads).unwrap_or(downloads) == dir
}

/// How Dolphin sorts a folder, so the arrow keys walk it in the same order.
struct DolphinSort {
    role: String,
    descending: bool,
    show_hidden: bool,
    /// dolphinrc SortingChoice: NaturalSorting, CaseInsensitiveSorting or CaseSensitiveSorting.
    name_sorting: String,
}

impl DolphinSort {
    fn for_dir(dir: &Path) -> Self {
        let dolphinrc = xdg_dir("XDG_CONFIG_HOME", ".config")
            .and_then(|d| fs::read_to_string(d.join("dolphinrc")).ok())
            .unwrap_or_default();
        let view_props = xdg_dir("XDG_DATA_HOME", ".local/share")
            .map(|d| d.join("dolphin/view_properties"));
        let global = view_props
            .as_ref()
            .and_then(|d| fs::read_to_string(d.join("global/.directory")).ok());

        // Dolphin keeps per-folder view properties in an extended attribute,
        // or in a .directory file where those are unavailable. The global
        // file provides the defaults.
        let mut sources = Vec::new();

        if ini_value(&dolphinrc, "General", "GlobalViewProps").as_deref() != Some("true") {
            sources.extend(read_xattr(dir, "user.kde.fm.viewproperties#1"));
            sources.extend(fs::read_to_string(dir.join(".directory")).ok());
            sources.extend(view_props.as_ref().and_then(|d| {
                let local = d.join("local").join(dir.strip_prefix("/").ok()?);
                fs::read_to_string(local.join(".directory")).ok()
            }));
            sources.retain(|text| text.lines().any(|l| l.trim() == "[Dolphin]"));
            sources.truncate(1);

            // Dolphin discards folder properties saved before the user last
            // applied view properties to all folders.
            let newest_reset = ini_value(&dolphinrc, "General", "ViewPropsTimestamp")
                .and_then(|t| parse_timestamp(&t));

            if let Some(reset) = newest_reset {
                sources.retain(|text| {
                    ini_value(text, "Dolphin", "Timestamp")
                        .and_then(|t| parse_timestamp(&t))
                        .is_some_and(|saved| saved >= reset)
                });
            }

            // Without saved properties Dolphin shows Downloads newest first.
            if sources.is_empty() && is_downloads_dir(dir) {
                sources.push("[Dolphin]\nSortRole=modificationtime\nSortOrder=1\n".to_owned());
            }
        }

        sources.extend(global);

        let prop = |key| sources.iter().find_map(|text| ini_value(text, "Dolphin", key));

        Self {
            role: prop("SortRole").unwrap_or_else(|| "text".to_owned()),
            descending: prop("SortOrder").as_deref() == Some("1"),
            show_hidden: prop("HiddenFilesShown").as_deref() == Some("true"),
            name_sorting: ini_value(&dolphinrc, "General", "SortingChoice").unwrap_or_default(),
        }
    }

    fn compare(&self, a: &DirImage, b: &DirImage) -> Ordering {
        let by_role = match self.role.as_str() {
            "size" => a.size.cmp(&b.size),
            "modificationtime" => a.modified.cmp(&b.modified),
            "creationtime" => a.created.cmp(&b.created),
            "accesstime" => a.accessed.cmp(&b.accessed),
            "type" => a.kind.cmp(&b.kind),
            _ => Ordering::Equal,
        };

        // Like Dolphin, ties fall back to the name, and descending reverses it all.
        let by_name = || match self.name_sorting.as_str() {
            "CaseSensitiveSorting" => a.name.cmp(&b.name),
            "CaseInsensitiveSorting" => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            _ => natural_cmp(&a.name, &b.name),
        };

        let ordering = by_role.then_with(by_name).then_with(|| a.name.cmp(&b.name));

        if self.descending {
            ordering.reverse()
        } else {
            ordering
        }
    }
}

struct DirImage {
    path: PathBuf,
    name: String,
    /// Stand-in for Dolphin's type column (the MIME type description).
    kind: String,
    size: u64,
    // Whole seconds, like Dolphin: files saved in the same second tie and
    // are then ordered by name.
    modified: Option<u64>,
    created: Option<u64>,
    accessed: Option<u64>,
}

fn unix_seconds(time: std::io::Result<SystemTime>) -> Option<u64> {
    Some(time.ok()?.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs())
}

/// Punctuation sorts before digits, digits before letters, case is ignored.
fn collation_key(c: char) -> (u8, char) {
    let class = if c.is_alphabetic() {
        2
    } else if c.is_numeric() {
        1
    } else {
        0
    };

    (class, c.to_lowercase().next().unwrap_or(c))
}

/// Approximates Dolphin's natural sorting: case insensitive, with runs of
/// digits compared as numbers ("img2" before "img10").
fn natural_cmp(a: &str, b: &str) -> Ordering {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let (mut i, mut j) = (0, 0);

    fn number(s: &[char]) -> (&[char], usize) {
        let len = s.iter().take_while(|c| c.is_ascii_digit()).count();
        let zeros = s[..len].iter().take_while(|c| **c == '0').count();
        (&s[zeros.min(len.saturating_sub(1))..len], len)
    }

    while i < a.len() && j < b.len() {
        let ordering = if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            let (an, a_len) = number(&a[i..]);
            let (bn, b_len) = number(&b[j..]);
            i += a_len;
            j += b_len;
            an.len().cmp(&bn.len()).then_with(|| an.cmp(bn))
        } else {
            i += 1;
            j += 1;
            collation_key(a[i - 1]).cmp(&collation_key(b[j - 1]))
        };

        if ordering != Ordering::Equal {
            return ordering;
        }
    }

    (a.len() - i).cmp(&(b.len() - j))
}

/// The image `step` places after `current` in its folder, in Dolphin's order.
fn sibling_image(current: &Path, step: isize) -> Option<PathBuf> {
    let dir = current.parent()?;
    let sort = DolphinSort::for_dir(dir);

    let mut images: Vec<DirImage> = fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            let name = path.file_name()?.to_string_lossy().into_owned();

            if path != current {
                let readable = ImageFormat::from_path(&path).is_ok_and(|f| f.reading_enabled());

                if !readable || (name.starts_with('.') && !sort.show_hidden) {
                    return None;
                }
            }

            let meta = fs::metadata(&path).ok().filter(|m| m.is_file())?;
            let kind = match ImageFormat::from_path(&path) {
                Ok(format) => format!("{:?}", format).to_lowercase(),
                Err(_) => String::new(),
            };

            Some(DirImage {
                name,
                kind,
                size: meta.len(),
                modified: unix_seconds(meta.modified()),
                created: unix_seconds(meta.created()),
                accessed: unix_seconds(meta.accessed()),
                path,
            })
        })
        .collect();

    images.sort_by(|a, b| sort.compare(a, b));

    let index = match images.iter().position(|image| image.path == current) {
        Some(index) => index.checked_add_signed(step)?,
        None if step > 0 => 0,
        None => images.len().checked_sub(1)?,
    };

    images.into_iter().nth(index).map(|image| image.path)
}

/// Feed the window one image path per line from stdin, so a script can
/// drive it (see timber.py).
fn read_stdin_paths(tx: mpsc::Sender<PathBuf>, ctx: egui::Context) {
    for line in std::io::stdin().lock().split(b'\n').map_while(Result::ok) {
        if line.is_empty() {
            continue;
        }

        if tx.send(PathBuf::from(std::ffi::OsString::from_vec(line))).is_err() {
            break;
        }

        ctx.request_repaint();
    }
}

fn main() -> eframe::Result<()> {
    let mut arg = None;
    let mut use_stdin = false;

    for a in std::env::args_os().skip(1) {
        match a.to_str() {
            Some("-h" | "--help") => {
                println!("Usage: timba [--stdin] [image_path]");
                println!("  --stdin  also open every image path written to stdin, one per line");
                return Ok(());
            }
            Some("--stdin") => use_stdin = true,
            _ if arg.is_none() => arg = Some(a),
            _ => {}
        }
    }

    let image_path = match arg {
        Some(arg) => {
            let path = PathBuf::from(arg);

            match fs::canonicalize(&path) {
                Ok(p) => Some(p),
                Err(e) => {
                    eprintln!("Error: cannot open {}: {}", path.display(), e);
                    std::process::exit(1);
                }
            }
        }
        None => None,
    };

    let (tx, rx) = mpsc::channel();
    let app = TimbaApp::new(image_path, rx);

    let mut viewport = egui::ViewportBuilder::default()
        .with_app_id(APP_ID)
        .with_title("Timba")
        .with_resizable(true)
        .with_drag_and_drop(true)
        .with_inner_size([900.0, 700.0]);

    if let Ok(icon) = eframe::icon_data::from_png_bytes(ICON) {
        viewport = viewport.with_icon(icon);
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "Timba",
        options,
        Box::new(move |cc| {
            if use_stdin {
                let ctx = cc.egui_ctx.clone();
                thread::spawn(move || read_stdin_paths(tx, ctx));
            }

            Ok(Box::new(app))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_order() {
        let mut names = vec!["img10.png", "b.png", "IMG2.png", "img_1.png", "img02.png", "A.png"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, ["A.png", "b.png", "img_1.png", "IMG2.png", "img02.png", "img10.png"]);
    }

    #[test]
    fn reads_view_properties() {
        let text = "[Dolphin]\nSortOrder=1\nSortRole=modificationtime\n\n[Other]\nSortRole=size\n";
        assert_eq!(ini_value(text, "Dolphin", "SortRole").as_deref(), Some("modificationtime"));
        assert_eq!(ini_value(text, "Dolphin", "Missing"), None);
        assert!(parse_timestamp("2026,4,12,18,35,43.564") > parse_timestamp("2026,4,2,23,49,43.398"));
        assert_eq!(parse_timestamp("garbage"), None);
    }
}
