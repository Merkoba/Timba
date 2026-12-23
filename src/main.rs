use eframe::{egui, App, Frame};
use image::codecs::gif::GifDecoder;
use image::{AnimationDecoder, DynamicImage, ImageFormat, ImageReader, RgbaImage};
use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const APP_ID: &str = "timba";
const ICON: &[u8] = include_bytes!("../img/icon.png");
const SOCKET_TIMEOUT: Duration = Duration::from_secs(2);
// GIFs with 0 delay are usually meant to play at ~10fps (browser behaviour).
const MIN_FRAME_DELAY: Duration = Duration::from_millis(20);
const DEFAULT_FRAME_DELAY: Duration = Duration::from_millis(100);

/// Per-user socket path. Prefers $XDG_RUNTIME_DIR (always set on NixOS/KDE),
/// falls back to a uid-suffixed file in /tmp so users don't collide.
fn socket_path() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) if !dir.is_empty() => Path::new(&dir).join("timba.sock"),
        _ => {
            let uid = fs::metadata("/proc/self").map(|m| {
                use std::os::unix::fs::MetadataExt;
                m.uid()
            });
            PathBuf::from(format!("/tmp/timba-{}.sock", uid.unwrap_or(0)))
        }
    }
}

struct TimbaApp {
    texture: Option<egui::TextureHandle>,
    image_path: Option<PathBuf>,
    error_message: Option<String>,
    original_size: Option<egui::Vec2>,
    image_receiver: mpsc::Receiver<PathBuf>,
    gif_frames: Option<Vec<(egui::ColorImage, Duration)>>,
    current_frame: usize,
    last_frame_time: Instant,
    is_maximized: bool,
    history: Vec<PathBuf>,
    history_index: usize,
}

impl App for TimbaApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut Frame) {
        let ctx = ui.ctx().clone();

        if let Some(real_maximized_state) = ui.input(|i| i.viewport().maximized) {
            self.is_maximized = real_maximized_state;
        }

        let mut load_path = None;

        while let Ok(new_path) = self.image_receiver.try_recv() {
            load_path = Some(new_path);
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
    fn new(image_path: Option<PathBuf>, image_receiver: mpsc::Receiver<PathBuf>) -> Self {
        Self {
            texture: None,
            history: image_path.iter().cloned().collect(),
            image_path,
            error_message: None,
            original_size: None,
            image_receiver,
            gif_frames: None,
            current_frame: 0,
            last_frame_time: Instant::now(),
            is_maximized: false,
            history_index: 0,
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

/// Try to hand the path to an already running instance.
/// Returns true if an instance accepted it.
fn send_to_running_instance(socket: &Path, image_path: Option<&Path>) -> bool {
    let Ok(mut stream) = UnixStream::connect(socket) else {
        return false;
    };

    let Some(image_path) = image_path else {
        // An instance is already running and there is nothing to show.
        return true;
    };

    let _ = stream.set_read_timeout(Some(SOCKET_TIMEOUT));
    let _ = stream.set_write_timeout(Some(SOCKET_TIMEOUT));

    if let Err(e) = stream
        .write_all(image_path.as_os_str().as_bytes())
        .and_then(|_| stream.write_all(b"\n"))
        .and_then(|_| stream.shutdown(Shutdown::Write))
    {
        eprintln!("Failed to send path to existing instance: {}", e);
        return false;
    }

    let mut response = Vec::new();
    let _ = stream.take(16).read_to_end(&mut response);

    if response.starts_with(b"OK") {
        true
    } else {
        eprintln!(
            "Existing instance rejected the image: {}",
            String::from_utf8_lossy(&response)
        );
        // It is running and answered; don't start a second window.
        true
    }
}

fn handle_client(stream: UnixStream, tx: &mpsc::Sender<PathBuf>, ctx: &egui::Context) {
    let _ = stream.set_read_timeout(Some(SOCKET_TIMEOUT));
    let _ = stream.set_write_timeout(Some(SOCKET_TIMEOUT));

    let mut buffer = Vec::new();
    let mut reader = BufReader::new(&stream).take(64 * 1024);
    let read = reader.read_until(b'\n', &mut buffer);

    // A client that didn't send a newline/EOF before the timeout still gets
    // whatever it sent.
    if buffer.last() == Some(&b'\n') {
        buffer.pop();
    }

    let reply: &[u8] = if buffer.is_empty() {
        if let Err(e) = read {
            eprintln!("Error reading from socket: {}", e);
        }
        b"ERR"
    } else {
        let path = PathBuf::from(OsStr::from_bytes(&buffer));

        if path.exists() && tx.send(path.clone()).is_ok() {
            ctx.request_repaint();
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            b"OK"
        } else {
            eprintln!("Received path does not exist: {}", path.display());
            b"ERR"
        }
    };

    let _ = (&stream).write_all(reply);
}

fn main() -> eframe::Result<()> {
    let arg = std::env::args_os().nth(1);

    if matches!(arg.as_deref().and_then(OsStr::to_str), Some("-h" | "--help")) {
        println!("Usage: timba [image_path]");
        return Ok(());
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

    let socket = socket_path();

    if send_to_running_instance(&socket, image_path.as_deref()) {
        return Ok(());
    }

    // Nobody is listening: whatever is at the socket path is stale.
    let _ = fs::remove_file(&socket);

    let listener = match UnixListener::bind(&socket) {
        Ok(l) => Some(l),
        Err(e) => {
            eprintln!("Failed to bind socket {}: {}", socket.display(), e);
            None
        }
    };
    let owns_socket = listener.is_some();

    if owns_socket {
        let socket = socket.clone();
        ctrlc::set_handler(move || {
            let _ = fs::remove_file(&socket);
            std::process::exit(0);
        })
        .expect("Error setting signal handler");
    }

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

    let result = eframe::run_native(
        "Timba",
        options,
        Box::new(move |cc| {
            if let Some(listener) = listener {
                let ctx = cc.egui_ctx.clone();
                thread::spawn(move || {
                    for stream in listener.incoming().flatten() {
                        handle_client(stream, &tx, &ctx);
                    }
                });
            }
            Ok(Box::new(app))
        }),
    );

    if owns_socket {
        let _ = fs::remove_file(&socket);
    }

    result
}
