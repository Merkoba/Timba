use eframe::{egui, App, Frame};
use std::cmp::Ordering;
use std::collections::{HashSet, VecDeque};
use std::ffi::{c_char, c_void, CString, OsString};
use std::os::unix::ffi::OsStrExt;
use std::time::SystemTime;
use image::codecs::gif::GifDecoder;
use image::{AnimationDecoder, DynamicImage, ImageDecoder, ImageFormat, ImageReader, RgbaImage};
use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::mpsc;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

mod drag;

const APP_ID: &str = "timba";
const ICON: &[u8] = include_bytes!("../img/icon.png");
// GIFs with 0 delay are usually meant to play at ~10fps (browser behaviour).
const MIN_FRAME_DELAY: Duration = Duration::from_millis(20);
const DEFAULT_FRAME_DELAY: Duration = Duration::from_millis(100);
/// How many viewed images the history file keeps.
const VIEWED_LIMIT: usize = 20_000;
/// Longest side of the thumbnails saved for the history window, in pixels.
const THUMB_SIZE: u32 = 96;
/// Side of the box a thumbnail gets in a row of the history window.
const THUMB_ROW: f32 = 48.0;
/// Shows through the transparent parts of a thumbnail; JPEG has no alpha.
const THUMB_BACKDROP: u8 = 128;
/// How many thumbnails the history window keeps as textures at once.
const THUMBS_LOADED: usize = 256;
/// How much one press of + or - zooms.
const KEY_ZOOM_STEP: f32 = 1.25;
/// The closest zoom, in screen pixels per image pixel.
const MAX_ZOOM: f32 = 32.0;

struct TimbaApp {
    texture: Option<egui::TextureHandle>,
    image_path: Option<PathBuf>,
    error_message: Option<String>,
    original_size: Option<egui::Vec2>,
    gif_frames: Option<Vec<(egui::ColorImage, Duration)>>,
    current_frame: usize,
    last_frame_time: Instant,
    is_maximized: bool,
    is_fullscreen: bool,
    /// How the image is turned and mirrored on screen; the file is untouched.
    view: ViewTransform,
    /// The zoom chosen by hand; without one the image is fitted to the window.
    zoom: Option<Zoom>,
    /// Zoom picked in the context menu, applied on the next frame.
    pending_zoom: Option<ZoomStep>,
    /// How far the image was dragged since the last frame.
    pending_pan: egui::Vec2,
    history: Vec<PathBuf>,
    history_index: usize,
    /// Paths read from stdin when started with --stdin.
    stdin_paths: mpsc::Receiver<PathBuf>,
    /// The history window, while it is open.
    viewed_dialog: Option<ViewedDialog>,
    /// Image picked in the history window, opened on the next frame.
    pending_open: Option<PathBuf>,
    /// Last path written to the history file, so reloads don't repeat it.
    last_recorded: Option<PathBuf>,
    /// When the history window was last closed.
    dialog_closed_at: Option<Instant>,
    /// Size of the open file in bytes, for the title bar.
    file_size: Option<u64>,
    /// The title the window was last given, so it is only set when it changes.
    title: String,
    /// Drags the image out of the window. Only on Wayland.
    drag: Option<drag::DragSource>,
    /// A small copy of the image, to follow the pointer while it is dragged.
    drag_icon: Option<RgbaImage>,
    /// A drag out of the window began, so its button release will never come.
    drag_began: bool,
}

impl App for TimbaApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut Frame) {
        let ctx = ui.ctx().clone();

        if let Some(real_maximized_state) = ui.input(|i| i.viewport().maximized) {
            self.is_maximized = real_maximized_state;
        }

        if let Some(real_fullscreen_state) = ui.input(|i| i.viewport().fullscreen) {
            self.is_fullscreen = real_fullscreen_state;
        }

        let mut load_path = self.pending_open.take();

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
                    // With Ctrl held the wheel zooms instead.
                    egui::Event::MouseWheel { delta, modifiers, .. }
                        if !modifiers.command =>
                    {
                        delta.y
                    }
                    _ => 0.0,
                })
                .sum::<f32>()
        });

        // While the history window is open, the wheel and keys belong to it.
        let dialog_open = self.viewed_dialog.is_some();

        if scroll_y != 0.0 && !self.history.is_empty() && !dialog_open {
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

        if step != 0 && !dialog_open {
            let sibling = self.image_path.as_deref().and_then(|p| sibling_image(p, step));

            if let Some(path) = sibling {
                self.open(path, &ctx);
            }
        }

        if !dialog_open {
            self.handle_view_keys(&ctx);
        }

        let zoom_request = match self.pending_zoom.take() {
            Some(step) => Some((step, None)),
            None if dialog_open => None,
            None => zoom_request(&ctx),
        };

        self.advance_animation(&ctx);

        // The size and zoom the image is drawn at, for the title bar.
        let mut shown_image = None;

        let response = egui::CentralPanel::default()
            .show(ui, |ui| {
                ui.set_min_size(egui::Vec2::ZERO);

                if let Some(error) = &self.error_message {
                    ui.centered_and_justified(|ui| ui.label(format!("Error: {}", error)));
                    return;
                }

                match (&self.texture, self.original_size) {
                    (Some(texture), Some(original_size)) => {
                        let turned_size = if self.view.swaps_axes() {
                            egui::vec2(original_size.y, original_size.x)
                        } else {
                            original_size
                        };

                        let area = ui.available_rect_before_wrap();
                        let fit = (area.width() / turned_size.x)
                            .min(area.height() / turned_size.y);
                        // One image pixel per screen pixel.
                        let actual = 1.0 / ui.pixels_per_point();
                        let pan = std::mem::take(&mut self.pending_pan);

                        let shown = self
                            .zoom
                            .map(|zoom| (zoom.scale, zoom.offset(self.view, turned_size)));

                        let mut placed = shown.map(|(scale, offset)| (scale, offset + pan));

                        if let Some((step, pointer)) = zoom_request {
                            // The wheel zooms around the pointer, keys around the middle.
                            let anchor = pointer
                                .filter(|pos| area.contains(*pos))
                                .map_or(egui::Vec2::ZERO, |pos| pos - area.center());

                            placed = apply_zoom(placed, step, anchor, fit, actual);
                        }

                        // A window that grew past the zoomed image fits it again.
                        let placed = placed.filter(|(scale, _)| *scale >= fit.min(actual));

                        let (scale, offset) = match placed {
                            Some((scale, offset)) => {
                                let offset =
                                    clamp_offset(offset, turned_size * scale, area.size());

                                // Left alone while nothing moves, so rounding can't
                                // make the image creep.
                                if shown != Some((scale, offset)) {
                                    self.zoom =
                                        Some(Zoom::new(scale, offset, self.view, turned_size));
                                }

                                (scale, offset)
                            }
                            None => {
                                self.zoom = None;
                                (fit, egui::Vec2::ZERO)
                            }
                        };

                        let rect = egui::Rect::from_center_size(
                            area.center() + offset,
                            turned_size * scale,
                        );

                        ui.painter().add(self.view.mesh(texture.id(), rect));
                        shown_image = Some((turned_size, scale / actual));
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

        self.update_title(shown_image, &ctx);

        // Single click handler for the whole window (the image does not sense
        // clicks itself, so a double click can't toggle maximize twice).
        let interact_response = response.interact(egui::Sense::click_and_drag());

        // Dragging takes the image out of the window, into other programs.
        // A zoomed image is moved around instead, unless Ctrl is held.
        let ctrl = ui.input(|i| i.modifiers.command);

        if interact_response.drag_started_by(egui::PointerButton::Primary)
            && (self.zoom.is_none() || ctrl)
        {
            self.drag_out(&ctx);
        } else if self.zoom.is_some()
            && !ctrl
            && interact_response.dragged_by(egui::PointerButton::Primary)
        {
            self.pending_pan += interact_response.drag_delta();
            ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
        }

        // Double clicking a row of the history window closes it on the first
        // click; the second one lands here and must not toggle maximize.
        let dialog_just_closed = self
            .dialog_closed_at
            .is_some_and(|closed| closed.elapsed() < Duration::from_millis(500));

        if interact_response.double_clicked() && !dialog_just_closed {
            self.is_maximized = !self.is_maximized;
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(self.is_maximized));
        }

        interact_response.context_menu(|ui| self.context_menu(ui));

        let open_history = ui.input(|i| i.modifiers.is_none() && i.key_pressed(egui::Key::H));

        let copy = ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Copy)));

        if copy && !dialog_open {
            self.copy_image(&ctx);
        }

        if open_history && !dialog_open {
            self.viewed_dialog = Some(ViewedDialog::new());
        }

        self.show_viewed_dialog(&ctx);
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        // The compositor takes the pointer for the length of a drag, and the
        // button is let go somewhere else; egui would think it is still held.
        if std::mem::take(&mut self.drag_began) {
            raw_input.events.push(egui::Event::PointerButton {
                pos: ctx.input(|i| i.pointer.interact_pos()).unwrap_or_default(),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: raw_input.modifiers,
            });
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
            is_fullscreen: false,
            view: ViewTransform::default(),
            zoom: None,
            pending_zoom: None,
            pending_pan: egui::Vec2::ZERO,
            history_index: 0,
            file_size: None,
            title: String::new(),
            stdin_paths,
            viewed_dialog: None,
            pending_open: None,
            last_recorded: None,
            dialog_closed_at: None,
            drag: None,
            drag_icon: None,
            drag_began: false,
        }
    }

    fn context_menu(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let has_image = self.image_path.is_some();

        if ui.add(egui::Button::new("History…").shortcut_text("H")).clicked() {
            self.viewed_dialog = Some(ViewedDialog::new());
        }

        ui.separator();

        let copy_image = egui::Button::new("Copy Image").shortcut_text("Ctrl+C");

        if ui.add_enabled(self.texture.is_some(), copy_image).clicked() {
            self.copy_image(&ctx);
        }

        if ui.add_enabled(has_image, egui::Button::new("Copy Path")).clicked() {
            if let Some(path) = &self.image_path {
                ctx.copy_text(path.to_string_lossy().into_owned());
            }
        }

        if ui.add_enabled(has_image, egui::Button::new("Copy Name")).clicked() {
            if let Some(name) = self.image_path.as_deref().and_then(Path::file_name) {
                ctx.copy_text(name.to_string_lossy().into_owned());
            }
        }

        if ui.add_enabled(has_image, egui::Button::new("Show in Folder")).clicked() {
            if let Some(path) = self.image_path.clone() {
                show_in_folder(path);
            }
        }

        if ui.add_enabled(has_image, egui::Button::new("Reload")).clicked() {
            self.load_image(&ctx);
        }

        ui.separator();

        let has_texture = self.texture.is_some();
        let view_before = self.view;

        let actions: [(&str, &str, fn(&mut ViewTransform)); 4] = [
            ("Rotate Right", "R", |v| v.rotate(1)),
            ("Rotate Left", "Shift+R", |v| v.rotate(-1)),
            ("Flip Horizontal", "M", ViewTransform::flip_horizontal),
            ("Flip Vertical", "V", ViewTransform::flip_vertical),
        ];

        for (label, shortcut, action) in actions {
            let button = egui::Button::new(label).shortcut_text(shortcut);

            if ui.add_enabled(has_texture, button).clicked() {
                action(&mut self.view);
            }
        }

        ui.separator();

        let zooms = [
            ("Zoom In", "+", ZoomStep::By(KEY_ZOOM_STEP)),
            ("Zoom Out", "-", ZoomStep::By(1.0 / KEY_ZOOM_STEP)),
            ("Fit to Window", "0", ZoomStep::Fit),
            ("Actual Size", "1", ZoomStep::Actual),
        ];

        for (label, shortcut, step) in zooms {
            let button = egui::Button::new(label).shortcut_text(shortcut);

            if ui.add_enabled(has_texture, button).clicked() {
                self.pending_zoom = Some(step);
            }
        }

        if self.view != view_before || self.pending_zoom.is_some() {
            ctx.request_repaint();
        }

        ui.separator();

        let fullscreen = if self.is_fullscreen { "Exit Fullscreen" } else { "Fullscreen" };

        if ui.add(egui::Button::new(fullscreen).shortcut_text("F")).clicked() {
            self.set_fullscreen(!self.is_fullscreen, &ctx);
        }

        let maximize = if self.is_maximized { "Restore" } else { "Maximize" };

        if ui.button(maximize).clicked() {
            self.is_maximized = !self.is_maximized;
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(self.is_maximized));
        }

        if ui.button("Quit").clicked() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn set_fullscreen(&mut self, fullscreen: bool, ctx: &egui::Context) {
        self.is_fullscreen = fullscreen;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(fullscreen));
    }

    /// Keys that rotate and flip the image or toggle fullscreen.
    fn handle_view_keys(&mut self, ctx: &egui::Context) {
        use egui::Key;

        let (plain, shift, toggle_fullscreen, escape) = ctx.input(|i| {
            let plain = i.modifiers.is_none();

            (
                plain,
                i.modifiers.shift_only(),
                i.key_pressed(Key::F11) || (plain && i.key_pressed(Key::F)),
                plain && i.key_pressed(Key::Escape),
            )
        });

        if toggle_fullscreen {
            self.set_fullscreen(!self.is_fullscreen, ctx);
        } else if escape && self.is_fullscreen {
            self.set_fullscreen(false, ctx);
        }

        if self.texture.is_none() {
            return;
        }

        let pressed = |key| ctx.input(|i| i.key_pressed(key));

        if pressed(Key::R) && plain {
            self.view.rotate(1);
        } else if pressed(Key::R) && shift {
            self.view.rotate(-1);
        } else if pressed(Key::M) && plain {
            self.view.flip_horizontal();
        } else if pressed(Key::V) && plain {
            self.view.flip_vertical();
        }
    }

    /// Put the image itself (the current frame of a GIF) on the clipboard,
    /// turned the way it is shown.
    fn copy_image(&self, ctx: &egui::Context) {
        if let Some(frames) = &self.gif_frames {
            ctx.copy_image(self.view.apply(&frames[self.current_frame].0));
            return;
        }

        let (Some(path), Some(_)) = (&self.image_path, &self.texture) else {
            return;
        };

        // Decode again instead of keeping a second copy of every image in
        // memory; this also copies it at full size.
        let decoded = ImageReader::open(path)
            .and_then(|r| r.with_guessed_format())
            .map_err(|e| e.to_string())
            .and_then(|r| decode_oriented(r).map_err(|e| e.to_string()));

        match decoded {
            Ok(img) => ctx.copy_image(self.view.apply(&to_clipboard_image(img.to_rgba8()))),
            Err(e) => eprintln!("{}: cannot copy image: {}", path.display(), e),
        }
    }

    /// Start dragging the file of the open image out of the window.
    fn drag_out(&mut self, ctx: &egui::Context) {
        let (Some(drag), Some(path), Some(_)) = (&self.drag, &self.image_path, &self.texture)
        else {
            return;
        };

        let scale = ctx.pixels_per_point().ceil() as i32;

        if drag.start(path, self.drag_icon.as_ref(), scale) {
            self.drag_began = true;
            ctx.request_repaint();
        }
    }

    fn show_viewed_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = &mut self.viewed_dialog else {
            return;
        };

        let mut chosen = None;

        let modal = egui::Modal::new(egui::Id::new("viewed_dialog")).show(ctx, |ui| {
            chosen = dialog.ui(ui);
        });

        if let Some(path) = chosen {
            self.pending_open = Some(path);
            self.viewed_dialog = None;
            self.dialog_closed_at = Some(Instant::now());
            ctx.request_repaint();
        } else if modal.should_close() {
            self.viewed_dialog = None;
            self.dialog_closed_at = Some(Instant::now());
        }
    }

    fn open(&mut self, path: PathBuf, ctx: &egui::Context) {
        // Rotation, flips and zoom belong to the image they were applied to.
        if self.image_path.as_ref() != Some(&path) {
            self.view = ViewTransform::default();
            self.zoom = None;
        }

        self.image_path = Some(path);
        self.load_image(ctx);
    }

    /// Name the window after the image, with its resolution, file size and
    /// zoom once it is on screen. `shown` is the size in image pixels and the
    /// zoom in screen pixels per image pixel.
    fn update_title(&mut self, shown: Option<(egui::Vec2, f32)>, ctx: &egui::Context) {
        let name = self
            .image_path
            .as_ref()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy());

        let title = window_title(name.as_deref(), shown, self.file_size);

        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }
    }

    fn load_image(&mut self, ctx: &egui::Context) {
        // Images are drawn only once both texture and original_size are set.
        self.texture = None;
        self.error_message = None;
        self.original_size = None;
        self.gif_frames = None;
        self.current_frame = 0;
        self.drag_icon = None;

        let Some(path) = self.image_path.clone() else {
            return;
        };

        self.file_size = fs::metadata(&path).ok().map(|meta| meta.len());

        let max_side = ctx.input(|i| i.max_texture_side);

        let result = match ImageReader::open(&path).and_then(|r| r.with_guessed_format()) {
            Ok(reader) if reader.format() == Some(ImageFormat::Gif) => {
                load_gif(&path, max_side).map(|frames| {
                    // GIF pixels are opaque or fully clear, so the
                    // premultiplied bytes are the plain ones too.
                    let [w, h] = frames[0].0.size;
                    let first = || {
                        RgbaImage::from_raw(w as u32, h as u32, frames[0].0.as_raw().to_vec())
                    };
                    self.drag_icon = first().map(|rgba| drag::icon_source(&rgba));
                    save_thumb(&path, first);
                    self.set_frames(frames, ctx);
                })
            }
            Ok(reader) => decode_oriented(reader)
                .map_err(|e| format!("Failed to load image: {}", e))
                .map(|img| self.set_static(img, max_side, &path, ctx)),
            Err(e) => Err(format!("Failed to open file: {}", e)),
        };

        match result {
            Ok(()) => {
                if self.last_recorded.as_ref() != Some(&path) {
                    record_viewed(&path);
                    self.last_recorded = Some(path);
                }
            }
            Err(err) => {
                eprintln!("{}: {}", path.display(), err);
                self.error_message = Some(err);
            }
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

        self.texture = Some(ctx.load_texture(name, to_color_image(&rgba), egui::TextureOptions::LINEAR));
        self.drag_icon = Some(drag::icon_source(&rgba));
        save_thumb(path, move || Some(rgba));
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

struct ViewedEntry {
    path: PathBuf,
    name: String,
    dir: String,
    /// Lowercase full path, matched against the filter.
    haystack: String,
    thumb: Thumb,
}

/// The thumbnail of a history entry; read from disk once its row shows up.
enum Thumb {
    Unloaded,
    /// No thumbnail was saved, or it can't be read.
    Missing,
    Loaded(egui::TextureHandle),
}

/// The history window: every image viewed in the past, newest first, with a
/// filter box to narrow it down.
struct ViewedDialog {
    entries: Vec<ViewedEntry>,
    /// Indexes into `entries` that match the filter.
    matches: Vec<usize>,
    filter: String,
    /// Position in `matches` of the row the keyboard is on.
    selected: usize,
    scroll_offset: f32,
    view_height: f32,
    thumb_dir: Option<PathBuf>,
    /// Entries holding a thumbnail texture, oldest first.
    loaded_thumbs: VecDeque<usize>,
}

impl ViewedDialog {
    fn new() -> Self {
        Self::from_paths(load_viewed(), thumb_dir())
    }

    fn from_paths(paths: Vec<PathBuf>, thumb_dir: Option<PathBuf>) -> Self {
        let entries: Vec<ViewedEntry> = paths
            .into_iter()
            .map(|path| {
                let lossy = |part: Option<&OsStr>| {
                    part.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()
                };

                ViewedEntry {
                    name: lossy(path.file_name()),
                    dir: lossy(path.parent().map(Path::as_os_str)),
                    haystack: path.to_string_lossy().to_lowercase(),
                    path,
                    thumb: Thumb::Unloaded,
                }
            })
            .collect();

        Self {
            matches: (0..entries.len()).collect(),
            entries,
            filter: String::new(),
            selected: 0,
            scroll_offset: 0.0,
            view_height: 0.0,
            thumb_dir,
            loaded_thumbs: VecDeque::new(),
        }
    }

    /// Read the thumbnail of an entry that is about to be drawn.
    fn load_thumb(&mut self, index: usize, ctx: &egui::Context) {
        if !matches!(self.entries[index].thumb, Thumb::Unloaded) {
            return;
        }

        let texture = self.thumb_dir.as_ref().and_then(|dir| {
            let file = dir.join(thumb_name(&self.entries[index].path));
            let image = image::open(file).ok()?.to_rgba8();
            Some(ctx.load_texture("thumb", to_color_image(&image), egui::TextureOptions::LINEAR))
        });

        let Some(texture) = texture else {
            self.entries[index].thumb = Thumb::Missing;
            return;
        };

        self.entries[index].thumb = Thumb::Loaded(texture);
        self.loaded_thumbs.push_back(index);

        // Scrolling through a long history must not pile up textures.
        if self.loaded_thumbs.len() > THUMBS_LOADED {
            if let Some(old) = self.loaded_thumbs.pop_front() {
                self.entries[old].thumb = Thumb::Unloaded;
            }
        }
    }

    /// Every word of the filter has to appear somewhere in the path.
    fn apply_filter(&mut self) {
        let filter = self.filter.to_lowercase();
        let words: Vec<&str> = filter.split_whitespace().collect();

        self.matches = (0..self.entries.len())
            .filter(|&i| words.iter().all(|word| self.entries[i].haystack.contains(word)))
            .collect();
        self.selected = 0;
    }

    /// Draws the window and returns the image the user picked, if any.
    fn ui(&mut self, ui: &mut egui::Ui) -> Option<PathBuf> {
        let screen = ui.ctx().content_rect();
        ui.set_width((screen.width() - 60.0).clamp(200.0, 700.0));
        let list_height = (screen.height() - 140.0).clamp(60.0, 640.0);

        let font = egui::TextStyle::Button.resolve(ui.style());
        let row_height = THUMB_ROW + ui.spacing().button_padding.y * 2.0;
        let row_step = row_height + ui.spacing().item_spacing.y;

        let (step, enter) = ui.input(|i| {
            let page = (self.view_height / row_step).max(1.0) as isize;
            let step = i.key_pressed(egui::Key::ArrowDown) as isize
                - i.key_pressed(egui::Key::ArrowUp) as isize
                + page * i.key_pressed(egui::Key::PageDown) as isize
                - page * i.key_pressed(egui::Key::PageUp) as isize;

            (step, i.key_pressed(egui::Key::Enter))
        });

        let filter_response = ui.add(
            egui::TextEdit::singleline(&mut self.filter)
                .hint_text("Filter history…")
                .desired_width(f32::INFINITY),
        );

        // Typing always goes to the filter, even after using the scroll bar.
        if !filter_response.has_focus() {
            filter_response.request_focus();
        }

        let mut scroll_to_selected = false;

        if filter_response.changed() {
            self.apply_filter();
            scroll_to_selected = true;
        }

        if step != 0 && !self.matches.is_empty() {
            self.selected = self
                .selected
                .saturating_add_signed(step)
                .min(self.matches.len() - 1);
            scroll_to_selected = true;
        }

        ui.weak(format!("{} of {} images", self.matches.len(), self.entries.len()));
        ui.separator();

        let mut scroll_area = egui::ScrollArea::vertical()
            .max_height(list_height)
            .auto_shrink([false, false]);

        if scroll_to_selected {
            // Rows outside the view aren't laid out, so scroll by hand.
            let top = self.selected as f32 * row_step;

            if top < self.scroll_offset {
                scroll_area = scroll_area.vertical_scroll_offset(top);
            } else if top + row_height > self.scroll_offset + self.view_height {
                scroll_area =
                    scroll_area.vertical_scroll_offset(top + row_height - self.view_height);
            }
        }

        let mut chosen = None;

        if enter {
            chosen = self.matches.get(self.selected).copied();
        }

        let name_color = ui.visuals().strong_text_color();
        let dir_color = ui.visuals().weak_text_color();
        let thumb_id = egui::Id::new("viewed_thumb");

        let output = scroll_area.show_rows(ui, row_height, self.matches.len(), |ui, rows| {
            ui.with_layout(egui::Layout::top_down_justified(egui::Align::LEFT), |ui| {
                for row in rows {
                    let index = self.matches[row];
                    self.load_thumb(index, ui.ctx());
                    let entry = &self.entries[index];
                    let format = |color| egui::TextFormat {
                        font_id: font.clone(),
                        color,
                        ..Default::default()
                    };

                    let mut job = egui::text::LayoutJob::default();
                    job.append(&entry.name, 0.0, format(name_color));
                    job.append(&entry.dir, 12.0, format(dir_color));

                    // The thumbnail is painted into a box of its own, so the
                    // names line up whatever shape the images have.
                    let thumb_box = egui::Atom::custom(thumb_id, egui::Vec2::splat(THUMB_ROW));
                    let button = egui::Button::selectable(row == self.selected, (thumb_box, job))
                        .truncate()
                        .min_size(egui::vec2(0.0, row_height));

                    let response = button.atom_ui(ui);

                    if let (Some(rect), Thumb::Loaded(texture)) =
                        (response.rect(thumb_id), &entry.thumb)
                    {
                        let size = texture.size_vec2();
                        let fitted = size * (THUMB_ROW / size.max_elem());
                        egui::Image::new(texture)
                            .paint_at(ui, egui::Rect::from_center_size(rect.center(), fitted));
                    }

                    if response.clicked() {
                        chosen = Some(index);
                    }
                }
            });
        });

        self.scroll_offset = output.state.offset.y;
        self.view_height = output.inner_rect.height();

        chosen.map(|index| self.entries[index].path.clone())
    }
}

fn thumb_dir() -> Option<PathBuf> {
    Some(xdg_dir("XDG_CACHE_HOME", ".cache")?.join("timba/thumbs"))
}

/// File name of an image's thumbnail: a hash (FNV-1a) of the image's path.
fn thumb_name(source: &Path) -> String {
    let hash = source
        .as_os_str()
        .as_bytes()
        .iter()
        .fold(0xcbf29ce484222325_u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
        });

    format!("{hash:016x}.jpg")
}

/// Whether a thumbnail exists and was made from the image as it is now.
/// A thumbnail carries the modification time of the image it was made from,
/// which also catches an image replaced by an older file.
fn thumb_is_fresh(thumb: &Path, source: &Path) -> bool {
    let modified = |path: &Path| unix_seconds(fs::metadata(path).and_then(|m| m.modified()));

    match (modified(thumb), modified(source)) {
        (Some(thumb), Some(source)) => thumb == source,
        _ => false,
    }
}

/// Shrink an image to thumbnail size, over a plain backdrop.
fn make_thumb(rgba: &RgbaImage) -> image::RgbImage {
    let (w, h) = rgba.dimensions();
    let scale = (f64::from(THUMB_SIZE) / f64::from(w.max(h))).min(1.0);
    let side = |side: u32| ((f64::from(side) * scale).round() as u32).max(1);
    let small = image::imageops::thumbnail(rgba, side(w), side(h));

    image::RgbImage::from_fn(small.width(), small.height(), |x, y| {
        let [r, g, b, a] = small.get_pixel(x, y).0.map(u32::from);
        let blend = |c: u32| ((c * a + u32::from(THUMB_BACKDROP) * (255 - a) + 127) / 255) as u8;
        image::Rgb([blend(r), blend(g), blend(b)])
    })
}

/// Write a thumbnail, stamped with the modification time of its image.
fn write_thumb(thumb: &Path, rgba: &RgbaImage, stamp: Option<SystemTime>) -> std::io::Result<()> {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    let mut data = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut data, 80)
        .encode_image(&make_thumb(rgba))
        .map_err(std::io::Error::other)?;

    let dir = thumb.parent().unwrap_or(Path::new("/"));
    fs::create_dir_all(dir)?;

    // Written aside and renamed, so a half-written file is never read.
    let count = COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
    let tmp = dir.join(format!("tmp{}-{}.jpg", std::process::id(), count));

    let write = || {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(&data)?;

        if let Some(stamp) = stamp {
            file.set_modified(stamp)?;
        }

        fs::rename(&tmp, thumb)
    };

    write().inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// Save a thumbnail of an image that was just opened, for the history
/// window, unless an up to date one exists. `pixels` is only called when one
/// is needed; shrinking and writing happen on a thread of their own.
fn save_thumb(source: &Path, pixels: impl FnOnce() -> Option<RgbaImage>) {
    let Some(dir) = thumb_dir() else {
        return;
    };

    let thumb = dir.join(thumb_name(source));

    if thumb_is_fresh(&thumb, source) {
        return;
    }

    let stamp = fs::metadata(source).and_then(|m| m.modified()).ok();

    let Some(rgba) = pixels().filter(|rgba| rgba.width() > 0 && rgba.height() > 0) else {
        return;
    };

    thread::spawn(move || {
        if let Err(e) = write_thumb(&thumb, &rgba, stamp) {
            eprintln!("{}: cannot save thumbnail: {}", thumb.display(), e);
        }
    });
}

/// Delete the thumbnails of images that are no longer in the history.
fn prune_thumbs(dir: &Path, keep: &[PathBuf]) {
    let keep: HashSet<OsString> = keep.iter().map(|path| thumb_name(path).into()).collect();

    let Ok(files) = fs::read_dir(dir) else {
        return;
    };

    for file in files.flatten() {
        let name = file.file_name();

        if name.as_bytes().ends_with(b".jpg") && !keep.contains(&name) {
            let _ = fs::remove_file(file.path());
        }
    }
}

fn viewed_file() -> Option<PathBuf> {
    Some(xdg_dir("XDG_STATE_HOME", ".local/state")?.join("timba/history"))
}

/// Append a path to the history file. Appending keeps this safe with
/// several windows open; duplicates are dropped when the file is read.
fn record_viewed(path: &Path) {
    let bytes = path.as_os_str().as_bytes();

    // The file holds one path per line.
    if bytes.contains(&b'\n') {
        return;
    }

    let Some(file) = viewed_file() else {
        return;
    };

    let result = fs::create_dir_all(file.parent().unwrap_or(Path::new("/")))
        .and_then(|_| fs::OpenOptions::new().create(true).append(true).open(&file))
        .and_then(|mut f| f.write_all(&[bytes, b"\n"].concat()));

    if let Err(e) = result {
        eprintln!("{}: cannot save history: {}", file.display(), e);
    }
}

/// The distinct paths in a history file, newest first, and how many lines
/// the file had.
fn parse_viewed(data: &[u8]) -> (Vec<PathBuf>, usize) {
    let lines: Vec<&[u8]> = data.split(|b| *b == b'\n').filter(|l| !l.is_empty()).collect();
    let mut seen = HashSet::new();

    let paths = lines
        .iter()
        .rev()
        .filter(|line| seen.insert(**line))
        .take(VIEWED_LIMIT)
        .map(|line| PathBuf::from(OsStr::from_bytes(line)))
        .collect();

    (paths, lines.len())
}

/// Viewed images, newest first.
fn load_viewed() -> Vec<PathBuf> {
    let Some(file) = viewed_file() else {
        return Vec::new();
    };

    let (paths, lines) = parse_viewed(&fs::read(&file).unwrap_or_default());

    // Rewrite the file now and then to shed duplicates and the oldest entries.
    if lines > VIEWED_LIMIT * 2 {
        let mut data = Vec::new();

        for path in paths.iter().rev() {
            data.extend_from_slice(path.as_os_str().as_bytes());
            data.push(b'\n');
        }

        let tmp = file.with_extension(format!("tmp{}", std::process::id()));

        if fs::write(&tmp, data).and_then(|_| fs::rename(&tmp, &file)).is_err() {
            let _ = fs::remove_file(&tmp);
        }

        if let Some(dir) = thumb_dir() {
            prune_thumbs(&dir, &paths);
        }
    }

    paths
}

/// Open the file manager on the image's folder, with the image selected
/// when the file manager is Dolphin.
fn show_in_folder(path: PathBuf) {
    // Wait on a thread so the child doesn't linger as a zombie.
    thread::spawn(move || {
        if Command::new("dolphin").arg("--select").arg(&path).status().is_err() {
            if let Some(dir) = path.parent() {
                let _ = Command::new("xdg-open").arg(dir).status();
            }
        }
    });
}

/// The clipboard takes the pixel bytes as they are and expects plain
/// (not premultiplied) alpha, so the usual conversion would darken
/// translucent pixels.
fn to_clipboard_image(rgba: RgbaImage) -> egui::ColorImage {
    let size = [rgba.width() as usize, rgba.height() as usize];
    let pixels = rgba
        .pixels()
        .map(|p| egui::Color32::from_rgba_premultiplied(p[0], p[1], p[2], p[3]))
        .collect();

    egui::ColorImage::new(size, pixels)
}

/// Decode an image and turn it the way its EXIF orientation says, so photos
/// taken with the camera held sideways show upright.
fn decode_oriented(reader: ImageReader<BufReader<fs::File>>) -> image::ImageResult<DynamicImage> {
    let mut decoder = reader.into_decoder()?;
    // What `ImageReader::decode` does: refuse images too big to hold in memory.
    image::Limits::default().reserve(decoder.total_bytes())?;
    // A broken EXIF block is no reason to refuse the image.
    let orientation = decoder.orientation().ok();
    let mut img = DynamicImage::from_decoder(decoder)?;

    if let Some(orientation) = orientation {
        img.apply_orientation(orientation);
    }

    Ok(img)
}

/// How the image is turned on screen: mirrored left to right first, then
/// rotated clockwise by a number of quarter turns.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct ViewTransform {
    turns: u8,
    mirrored: bool,
}

impl ViewTransform {
    /// Rotate what is on screen by `step` quarter turns clockwise.
    fn rotate(&mut self, step: i8) {
        self.turns = (self.turns as i8 + step).rem_euclid(4) as u8;
    }

    /// Mirror what is on screen left to right.
    fn flip_horizontal(&mut self) {
        // Mirroring after a rotation equals the opposite rotation after mirroring.
        self.turns = (4 - self.turns) % 4;
        self.mirrored = !self.mirrored;
    }

    /// Mirror what is on screen top to bottom.
    fn flip_vertical(&mut self) {
        self.flip_horizontal();
        self.rotate(2);
    }

    fn swaps_axes(self) -> bool {
        self.turns % 2 == 1
    }

    /// The point of the image shown at `(x, y)` of the screen rectangle, both
    /// in 0..=1 with the origin at the top left.
    fn source_point(self, mut x: f64, mut y: f64) -> (f64, f64) {
        for _ in 0..self.turns {
            (x, y) = (y, 1.0 - x);
        }

        if self.mirrored {
            x = 1.0 - x;
        }

        (x, y)
    }

    /// Where the point `(x, y)` of the image lands in the screen rectangle;
    /// the opposite of `source_point`.
    fn screen_point(self, mut x: f64, mut y: f64) -> (f64, f64) {
        if self.mirrored {
            x = 1.0 - x;
        }

        for _ in 0..self.turns {
            (x, y) = (1.0 - y, x);
        }

        (x, y)
    }

    /// The textured rectangle that draws the image turned this way.
    fn mesh(self, texture: egui::TextureId, rect: egui::Rect) -> egui::Shape {
        let mut mesh = egui::Mesh::with_texture(texture);

        for (x, y) in [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)] {
            let (u, v) = self.source_point(x, y);

            mesh.vertices.push(egui::epaint::Vertex {
                pos: rect.lerp_inside(egui::vec2(x as f32, y as f32)),
                uv: egui::pos2(u as f32, v as f32),
                color: egui::Color32::WHITE,
            });
        }

        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);
        egui::Shape::mesh(mesh)
    }

    /// The pixels of `image` turned this way, for the clipboard.
    fn apply(self, image: &egui::ColorImage) -> egui::ColorImage {
        if self == Self::default() {
            return image.clone();
        }

        let [w, h] = image.size;
        let [out_w, out_h] = if self.swaps_axes() { [h, w] } else { [w, h] };
        let mut pixels = Vec::with_capacity(w * h);

        for y in 0..out_h {
            for x in 0..out_w {
                let (u, v) = self.source_point(
                    (x as f64 + 0.5) / out_w as f64,
                    (y as f64 + 0.5) / out_h as f64,
                );
                let sx = ((u * w as f64) as usize).min(w - 1);
                let sy = ((v * h as f64) as usize).min(h - 1);
                pixels.push(image.pixels[sy * w + sx]);
            }
        }

        egui::ColorImage::new([out_w, out_h], pixels)
    }
}

/// A change of zoom asked for with the wheel, a key or the context menu.
#[derive(Clone, Copy, Debug, PartialEq)]
enum ZoomStep {
    /// Multiply the current zoom.
    By(f32),
    /// Back to fitting the window.
    Fit,
    /// One image pixel per screen pixel.
    Actual,
}

/// A zoom chosen by hand.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Zoom {
    /// Points on screen per image pixel.
    scale: f32,
    /// The point of the image at the middle of the window, in 0..=1 of the
    /// image as stored, so it stays put when the image is rotated or flipped.
    center: (f64, f64),
}

impl Zoom {
    /// `offset` is how far the image's middle sits from the window's;
    /// `turned_size` is the image size as shown.
    fn new(scale: f32, offset: egui::Vec2, view: ViewTransform, turned_size: egui::Vec2) -> Self {
        let size = turned_size * scale;

        let center = view.source_point(
            0.5 - (offset.x / size.x) as f64,
            0.5 - (offset.y / size.y) as f64,
        );

        Self { scale, center }
    }

    /// How far the image's middle sits from the window's.
    fn offset(self, view: ViewTransform, turned_size: egui::Vec2) -> egui::Vec2 {
        let (x, y) = view.screen_point(self.center.0, self.center.1);
        egui::vec2(0.5 - x as f32, 0.5 - y as f32) * turned_size * self.scale
    }
}

/// The zoom keys and Ctrl+wheel (or a pinch), with the pointer position for
/// the ones that zoom around it.
fn zoom_request(ctx: &egui::Context) -> Option<(ZoomStep, Option<egui::Pos2>)> {
    use egui::Key;

    ctx.input(|i| {
        let wheel = i.zoom_delta();

        if wheel != 1.0 {
            return Some((ZoomStep::By(wheel), i.pointer.hover_pos()));
        }

        // Ctrl with these keys scales the whole interface instead.
        if i.modifiers.command || i.modifiers.alt {
            return None;
        }

        let step = if i.key_pressed(Key::Plus) || i.key_pressed(Key::Equals) {
            ZoomStep::By(KEY_ZOOM_STEP)
        } else if i.key_pressed(Key::Minus) {
            ZoomStep::By(1.0 / KEY_ZOOM_STEP)
        } else if i.key_pressed(Key::Num0) {
            ZoomStep::Fit
        } else if i.key_pressed(Key::Num1) {
            ZoomStep::Actual
        } else {
            return None;
        };

        Some((step, None))
    })
}

/// Apply `step` to a zoom given as (scale, offset from the window's middle),
/// keeping the image point under `anchor` (also relative to the middle) still.
/// `fit` and `actual` are the scales that fit the window and show the image
/// pixel for pixel. `None` is the fitted image.
fn apply_zoom(
    placed: Option<(f32, egui::Vec2)>,
    step: ZoomStep,
    anchor: egui::Vec2,
    fit: f32,
    actual: f32,
) -> Option<(f32, egui::Vec2)> {
    let (old_scale, old_offset) = placed.unwrap_or((fit, egui::Vec2::ZERO));

    let target = match step {
        ZoomStep::Fit => return None,
        ZoomStep::Actual => actual,
        ZoomStep::By(factor) => {
            let target = old_scale * factor;

            // Zooming out stops at the fitted image.
            if old_scale > fit && target <= fit {
                return None;
            }

            target
        }
    };

    // Small images can shrink from fitted down to their actual size.
    let scale = target.clamp(fit.min(actual), fit.max(actual * MAX_ZOOM));

    if scale == old_scale {
        return placed;
    }

    Some((scale, anchor + (old_offset - anchor) * (scale / old_scale)))
}

/// Keep a zoomed image covering the window: no gap on a side it overflows,
/// and centred along a side it doesn't fill.
fn clamp_offset(offset: egui::Vec2, image: egui::Vec2, window: egui::Vec2) -> egui::Vec2 {
    let slack = ((image - window) / 2.0).max(egui::Vec2::ZERO);
    offset.clamp(-slack, slack)
}

/// The window title: "cat.png - 1920×1080 - 2.4 MB - 50% - Timba", with only
/// the parts that are known.
fn window_title(name: Option<&str>, shown: Option<(egui::Vec2, f32)>, bytes: Option<u64>) -> String {
    let Some(name) = name else {
        return "Timba".to_owned();
    };

    let mut parts = vec![name.to_owned()];

    if let Some((size, zoom)) = shown {
        parts.push(format!("{}×{}", size.x, size.y));
        parts.extend(bytes.map(format_size));
        parts.push(format!("{}%", (zoom * 100.0).round()));
    }

    parts.push("Timba".to_owned());
    parts.join(" - ")
}

/// A file size the way file managers show it: "512 B", "2.4 MB".
fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];

    let mut value = bytes as f64;
    let mut unit = 0;

    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }

    if unit == 0 {
        format!("{} B", bytes)
    } else {
        format!("{:.1} {}", value, UNITS[unit])
    }
}

fn to_color_image(rgba: &RgbaImage) -> egui::ColorImage {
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
        gif_frames.push((to_color_image(&rgba), duration));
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
    let mut app = TimbaApp::new(image_path, rx);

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

            app.drag = drag::DragSource::new(cc);
            Ok(Box::new(app))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 3x2 image whose pixels are numbered row by row:
    /// 0 1 2
    /// 3 4 5
    fn numbered() -> egui::ColorImage {
        let pixels = (0..6).map(egui::Color32::from_gray).collect();
        egui::ColorImage::new([3, 2], pixels)
    }

    fn numbers(image: &egui::ColorImage) -> Vec<u8> {
        image.pixels.iter().map(|p| p.r()).collect()
    }

    #[test]
    fn view_transform_turns_pixels() {
        let mut view = ViewTransform::default();
        assert_eq!(numbers(&view.apply(&numbered())), [0, 1, 2, 3, 4, 5]);

        view.rotate(1);
        let turned = view.apply(&numbered());
        assert_eq!(turned.size, [2, 3]);
        assert_eq!(numbers(&turned), [3, 0, 4, 1, 5, 2]);

        // Flips act on what is on screen, not on the original image.
        view.flip_horizontal();
        assert_eq!(numbers(&view.apply(&numbered())), [0, 3, 1, 4, 2, 5]);

        view.flip_vertical();
        assert_eq!(numbers(&view.apply(&numbered())), [2, 5, 1, 4, 0, 3]);

        view.rotate(-1);
        assert_eq!(numbers(&view.apply(&numbered())), [5, 4, 3, 2, 1, 0]);

        view.rotate(2);
        assert_eq!(view, ViewTransform::default());

        view.flip_vertical();
        assert_eq!(numbers(&view.apply(&numbered())), [3, 4, 5, 0, 1, 2]);
    }

    #[test]
    fn zoom_keeps_the_anchor_and_stops_at_fit() {
        let (fit, actual) = (0.5, 1.0);
        let anchor = egui::vec2(100.0, -40.0);

        // The image point under the anchor: (anchor - offset) / scale.
        let (scale, offset) = apply_zoom(None, ZoomStep::By(2.0), anchor, fit, actual).unwrap();
        assert_eq!(scale, 1.0);
        assert_eq!((anchor - offset) / scale, anchor / fit);

        let out = |placed| apply_zoom(placed, ZoomStep::By(0.4), anchor, fit, actual);
        assert_eq!(out(Some((scale, offset))), None);
        // A big image never gets smaller than the window.
        assert_eq!(out(None), None);

        assert_eq!(apply_zoom(None, ZoomStep::By(1e9), anchor, fit, actual).unwrap().0, MAX_ZOOM);
        assert_eq!(apply_zoom(Some((3.0, anchor)), ZoomStep::Fit, anchor, fit, actual), None);

        // A small image is fitted larger than life and can go down to actual size.
        let small = |placed, step| apply_zoom(placed, step, egui::Vec2::ZERO, 4.0, actual);
        assert_eq!(small(None, ZoomStep::By(0.1)).unwrap().0, 1.0);
        assert_eq!(small(Some((8.0, anchor)), ZoomStep::Actual).unwrap().0, 1.0);
    }

    #[test]
    fn zoomed_image_covers_the_window() {
        let window = egui::vec2(100.0, 100.0);
        let offset = clamp_offset(egui::vec2(500.0, -500.0), egui::vec2(300.0, 50.0), window);
        // Wider than the window: its left edge stops at the window's. Shorter: centred.
        assert_eq!(offset, egui::vec2(100.0, 0.0));
    }

    #[test]
    fn zoom_follows_the_image_when_turned() {
        for mirrored in [false, true] {
            for turns in 0..4 {
                let view = ViewTransform { turns, mirrored };
                let (x, y) = view.source_point(0.2, 0.7);
                let (bx, by) = view.screen_point(x, y);
                assert!((bx - 0.2).abs() < 1e-9 && (by - 0.7).abs() < 1e-9);
            }
        }

        let size = egui::vec2(400.0, 200.0);
        let offset = egui::vec2(120.0, -30.0);
        let zoom = Zoom::new(2.0, offset, ViewTransform::default(), size);
        let back = zoom.offset(ViewTransform::default(), size);
        assert!((back - offset).length() < 1e-3);

        // A quarter turn clockwise carries the offset round with the image.
        let mut turned = ViewTransform::default();
        turned.rotate(1);
        let after = zoom.offset(turned, egui::vec2(size.y, size.x));
        assert!((after - egui::vec2(30.0, 120.0)).length() < 1e-3);
    }

    #[test]
    fn title_shows_what_is_known() {
        let shown = Some((egui::vec2(1920.0, 1080.0), 0.5));

        assert_eq!(window_title(None, None, None), "Timba");
        assert_eq!(window_title(Some("cat.png"), None, Some(10)), "cat.png - Timba");
        assert_eq!(
            window_title(Some("cat.png"), shown, Some(2_500_000)),
            "cat.png - 1920×1080 - 2.4 MB - 50% - Timba"
        );
        assert_eq!(window_title(Some("cat.png"), shown, None), "cat.png - 1920×1080 - 50% - Timba");
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1536), "1.5 KB");
    }

    #[test]
    fn natural_order() {
        let mut names = vec!["img10.png", "b.png", "IMG2.png", "img_1.png", "img02.png", "A.png"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, ["A.png", "b.png", "img_1.png", "IMG2.png", "img02.png", "img10.png"]);
    }

    #[test]
    fn viewed_history_is_newest_first_without_duplicates() {
        let (paths, lines) = parse_viewed(b"/a.png\n/b.png\n\n/a.png\n/c.png\n");
        let expected: Vec<PathBuf> = ["/c.png", "/a.png", "/b.png"].iter().map(PathBuf::from).collect();
        assert_eq!(paths, expected);
        assert_eq!(lines, 4);
    }

    fn dialog_frame(
        ctx: &egui::Context,
        dialog: &mut ViewedDialog,
        events: Vec<egui::Event>,
    ) -> Option<PathBuf> {
        let mut chosen = None;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
            events,
            ..Default::default()
        };

        let _ = ctx.run_ui(input, |ui| {
            egui::Modal::new(egui::Id::new("test")).show(ui.ctx(), |ui| {
                chosen = chosen.take().or(dialog.ui(ui));
            });
        });

        chosen
    }

    fn key(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn history_window_filters_and_picks() {
        let mut paths: Vec<PathBuf> = (0..500).map(|i| PathBuf::from(format!("/pics/{i}.png"))).collect();
        paths.insert(1, PathBuf::from("/pics/2024/Cat.png"));
        paths.insert(300, PathBuf::from("/other/cat-2024.jpg"));

        let ctx = egui::Context::default();
        let mut dialog = ViewedDialog::from_paths(paths, None);

        assert_eq!(dialog_frame(&ctx, &mut dialog, vec![]), None);
        assert_eq!(dialog.matches.len(), 502);

        // Keyboard walks the whole list, scrolling rows into view.
        for _ in 0..3 {
            dialog_frame(&ctx, &mut dialog, vec![key(egui::Key::PageDown)]);
        }
        dialog_frame(&ctx, &mut dialog, vec![]);
        assert!(dialog.selected > 3);
        let top = dialog.selected as f32 * 48.0;
        assert!(dialog.scroll_offset > 0.0 && dialog.scroll_offset <= top + 60.0);

        dialog_frame(&ctx, &mut dialog, vec![egui::Event::Text("CAT 2024".to_owned())]);
        assert_eq!(dialog.filter, "CAT 2024");
        assert_eq!(dialog.matches.len(), 2);
        assert_eq!(dialog.selected, 0);

        dialog_frame(&ctx, &mut dialog, vec![key(egui::Key::ArrowDown)]);
        dialog_frame(&ctx, &mut dialog, vec![key(egui::Key::ArrowDown)]);
        assert_eq!(dialog.selected, 1);

        let chosen = dialog_frame(&ctx, &mut dialog, vec![key(egui::Key::Enter)]);
        assert_eq!(chosen, Some(PathBuf::from("/other/cat-2024.jpg")));

        // Clicking a row picks it.
        dialog_frame(&ctx, &mut dialog, vec![key(egui::Key::ArrowUp)]);
        let click = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };

        // The rows sit somewhere below the filter box; probe downwards.
        let clicked = (100..300).step_by(6).find_map(|y| {
            let pos = egui::pos2(400.0, y as f32);
            dialog_frame(&ctx, &mut dialog, vec![egui::Event::PointerMoved(pos)]);
            dialog_frame(&ctx, &mut dialog, vec![click(pos, true)]);
            dialog_frame(&ctx, &mut dialog, vec![click(pos, false)])
        });
        assert_eq!(clicked, Some(PathBuf::from("/pics/2024/Cat.png")));
    }

    #[test]
    fn thumbnails_are_saved_shown_and_pruned() {
        let dir = std::env::temp_dir().join(format!("timba-test-thumbs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let wide = PathBuf::from("/pics/wide.png");
        let gone = PathBuf::from("/pics/gone.png");
        let never = PathBuf::from("/pics/never.png");

        // Half red, half clear: the clear half takes the backdrop.
        let rgba = RgbaImage::from_fn(400, 100, |x, _| {
            image::Rgba(if x < 200 { [255, 0, 0, 255] } else { [0, 0, 0, 0] })
        });
        let small = make_thumb(&rgba);
        assert_eq!(small.dimensions(), (THUMB_SIZE, THUMB_SIZE / 4));
        assert_eq!(small.get_pixel(2, 2).0, [255, 0, 0]);
        assert_eq!(small.get_pixel(THUMB_SIZE - 3, 2).0, [THUMB_BACKDROP; 3]);

        // Small images are not blown up.
        assert_eq!(make_thumb(&RgbaImage::new(10, 4)).dimensions(), (10, 4));

        write_thumb(&dir.join(thumb_name(&wide)), &rgba, None).unwrap();
        write_thumb(&dir.join(thumb_name(&gone)), &rgba, None).unwrap();
        assert_ne!(thumb_name(&wide), thumb_name(&gone));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);

        let ctx = egui::Context::default();
        let paths = vec![wide.clone(), never.clone()];
        let mut dialog = ViewedDialog::from_paths(paths.clone(), Some(dir.clone()));
        dialog_frame(&ctx, &mut dialog, vec![]);
        dialog_frame(&ctx, &mut dialog, vec![]);

        match &dialog.entries[0].thumb {
            Thumb::Loaded(texture) => assert_eq!(texture.size(), [96, 24]),
            _ => panic!("thumbnail not loaded"),
        }
        assert!(matches!(dialog.entries[1].thumb, Thumb::Missing));
        assert_eq!(dialog.loaded_thumbs, [0]);

        // A thumbnail is fresh while its image keeps the time it was made at.
        let thumb = dir.join(thumb_name(&wide));
        let source = dir.join("source.png");
        assert!(!thumb_is_fresh(&thumb, &source));
        fs::write(&source, b"x").unwrap();
        let made = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let touch = |time| fs::File::options().write(true).open(&source).unwrap().set_modified(time).unwrap();
        touch(made);
        assert!(!thumb_is_fresh(&thumb, &source));
        write_thumb(&thumb, &rgba, Some(made)).unwrap();
        assert!(thumb_is_fresh(&thumb, &source));
        touch(made + Duration::from_secs(60));
        assert!(!thumb_is_fresh(&thumb, &source));
        touch(made - Duration::from_secs(60));
        assert!(!thumb_is_fresh(&thumb, &source));

        prune_thumbs(&dir, &paths);
        assert!(thumb.exists());
        assert!(!dir.join(thumb_name(&gone)).exists());
        assert!(source.exists());

        fs::remove_dir_all(&dir).unwrap();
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
