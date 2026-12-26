//! Dragging the open image out of the window, into other programs.
//!
//! winit cannot start a drag, so this talks to the compositor directly: over
//! winit's own connection, but with globals and an event queue of its own,
//! dispatched on a thread. Wayland only.

use image::RgbaImage;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use std::fs;
use std::io::Write;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use wayland_client::backend::{Backend, ObjectId};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_data_device::{self, WlDataDevice};
use wayland_client::protocol::wl_data_device_manager::{DndAction, WlDataDeviceManager};
use wayland_client::protocol::wl_data_offer::WlDataOffer;
use wayland_client::protocol::wl_data_source::{self, WlDataSource};
use wayland_client::protocol::wl_pointer::{self, WlPointer};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::protocol::wl_shm::{self, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{
    delegate_noop, event_created_child, Connection, Dispatch, Proxy, QueueHandle, WEnum,
};

const URI_LIST: &str = "text/uri-list";
/// Longest side of the picture that follows the pointer, in logical pixels.
const ICON_SIZE: u32 = 128;
/// Longest side of the picture kept around to make that icon from.
const ICON_SOURCE_SIZE: u32 = 256;
/// The icon is see-through, so what is under it stays visible. Out of 255.
const ICON_OPACITY: u32 = 200;

/// Shrink an image that was just opened to what the drag icon needs.
pub fn icon_source(rgba: &RgbaImage) -> RgbaImage {
    let (w, h) = fit(rgba.dimensions(), ICON_SOURCE_SIZE);
    image::imageops::thumbnail(rgba, w, h)
}

/// Scale a size down, never up, so its longest side is at most `max`.
fn fit((w, h): (u32, u32), max: u32) -> (u32, u32) {
    let scale = (f64::from(max) / f64::from(w.max(h).max(1))).min(1.0);
    let side = |side: u32| ((f64::from(side) * scale).round() as u32).max(1);
    (side(w), side(h))
}

/// A file as a `file://` URI.
fn file_uri(path: &Path) -> String {
    let mut uri = String::from("file://");

    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) {
            uri.push(byte as char);
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }

    uri
}

/// What a drag offers, and what has to go away once it is over.
struct Payload {
    uri_list: Vec<u8>,
    text: Vec<u8>,
    icon: Option<(WlSurface, WlBuffer)>,
}

struct State {
    /// Serial of the button press the pointer is holding, if any.
    press: Arc<Mutex<Option<u32>>>,
    pointer: Option<WlPointer>,
    /// Offers from other programs. They are never read, only released.
    selection: Option<WlDataOffer>,
    incoming: Option<WlDataOffer>,
}

pub struct DragSource {
    conn: Connection,
    queue: QueueHandle<State>,
    surface: WlSurface,
    manager: WlDataDeviceManager,
    device: WlDataDevice,
    compositor: Option<WlCompositor>,
    shm: Option<WlShm>,
    press: Arc<Mutex<Option<u32>>>,
}

impl DragSource {
    /// Set up dragging for a window. `None` when it is not a Wayland one.
    pub fn new(window: &(impl HasDisplayHandle + HasWindowHandle)) -> Option<Self> {
        let RawDisplayHandle::Wayland(display) = window.display_handle().ok()?.as_raw() else {
            return None;
        };

        let RawWindowHandle::Wayland(window) = window.window_handle().ok()?.as_raw() else {
            return None;
        };

        // Safety: winit keeps the display and the surface of the window alive
        // for as long as the event loop runs, which is as long as the app.
        let conn = Connection::from_backend(unsafe {
            Backend::from_foreign_display(display.display.as_ptr().cast())
        });

        let surface = unsafe {
            ObjectId::from_ptr(WlSurface::interface(), window.surface.as_ptr().cast())
        };

        let surface = WlSurface::from_id(&conn, surface.ok()?).ok()?;

        let (globals, mut events) = registry_queue_init::<State>(&conn).ok()?;
        let queue = events.handle();

        let manager: WlDataDeviceManager = globals.bind(&queue, 1..=3, ()).ok()?;
        let seat: WlSeat = globals.bind(&queue, 1..=5, ()).ok()?;
        let device = manager.get_data_device(&seat, &queue, ());
        // Version 4 at most: later ones no longer take an offset in attach.
        let compositor = globals.bind(&queue, 1..=4, ()).ok();
        let shm = globals.bind(&queue, 1..=1, ()).ok();
        let press = Arc::new(Mutex::new(None));

        let mut state = State {
            press: press.clone(),
            pointer: None,
            selection: None,
            incoming: None,
        };

        thread::spawn(move || while events.blocking_dispatch(&mut state).is_ok() {});

        Some(Self { conn, queue, surface, manager, device, compositor, shm, press })
    }

    /// Start dragging a file, from the button press the pointer is holding.
    /// `icon` follows the pointer, on a screen of the given scale. Returns
    /// whether a drag was asked for; the compositor takes the pointer then.
    pub fn start(&self, path: &Path, icon: Option<&RgbaImage>, scale: i32) -> bool {
        let Some(serial) = self.press.lock().unwrap().take() else {
            return false;
        };

        let icon = icon.and_then(|image| self.icon(image, scale));
        let mut uri_list = file_uri(path).into_bytes();
        uri_list.extend_from_slice(b"\r\n");

        let payload = Payload {
            uri_list,
            text: path.as_os_str().as_bytes().to_vec(),
            icon: icon.as_ref().map(|icon| (icon.surface.clone(), icon.buffer.clone())),
        };

        let source = self.manager.create_data_source(&self.queue, payload);
        source.offer(URI_LIST.into());
        source.offer("text/plain;charset=utf-8".into());
        source.offer("text/plain".into());

        if source.version() >= 3 {
            source.set_actions(DndAction::Copy);
        }

        let icon_surface = icon.as_ref().map(|icon| &icon.surface);
        self.device.start_drag(Some(&source), &self.surface, icon_surface, serial);

        // The surface only becomes an icon in start_drag, so it is filled now.
        if let Some(icon) = &icon {
            if icon.surface.version() >= 3 {
                icon.surface.set_buffer_scale(icon.scale);
            }

            // Centered on the pointer.
            icon.surface.attach(Some(&icon.buffer), -icon.width / 2, -icon.height / 2);
            icon.surface.damage(0, 0, i32::MAX, i32::MAX);
            icon.surface.commit();
        }

        let _ = self.conn.flush();
        true
    }

    fn icon(&self, image: &RgbaImage, scale: i32) -> Option<Icon> {
        let (compositor, shm) = (self.compositor.as_ref()?, self.shm.as_ref()?);
        let scale = if compositor.version() >= 3 { scale.clamp(1, 4) } else { 1 };

        // The buffer has to be a whole number of logical pixels.
        let (width, height) = fit(image.dimensions(), ICON_SIZE);
        let (w, h) = (width * scale as u32, height * scale as u32);
        let image = image::imageops::resize(image, w, h, image::imageops::FilterType::Triangle);

        // ARGB8888: premultiplied, and blue first in memory.
        let mut bytes = Vec::with_capacity((w * h * 4) as usize);

        for pixel in image.pixels() {
            let [r, g, b, a] = pixel.0.map(u32::from);
            let a = a * ICON_OPACITY / 255;
            bytes.extend([b * a / 255, g * a / 255, r * a / 255, a].map(|c| c as u8));
        }

        let file = shm_file(&bytes).ok()?;
        let pool = shm.create_pool(file.as_fd(), bytes.len() as i32, &self.queue, ());
        let (w, h) = (w as i32, h as i32);
        let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, &self.queue, ());
        pool.destroy();

        Some(Icon {
            surface: compositor.create_surface(&self.queue, ()),
            buffer,
            scale,
            width: width as i32,
            height: height as i32,
        })
    }
}

struct Icon {
    surface: WlSurface,
    buffer: WlBuffer,
    scale: i32,
    /// Size in logical pixels.
    width: i32,
    height: i32,
}

/// A file with no name holding `bytes`, to share memory with the compositor.
fn shm_file(bytes: &[u8]) -> std::io::Result<fs::File> {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    let dir = std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!("timba-drag-{}-{}", std::process::id(), count));

    let mut file = fs::OpenOptions::new().read(true).write(true).create_new(true).open(&path)?;
    fs::remove_file(&path)?;
    file.write_all(bytes)?;
    Ok(file)
}

impl Dispatch<WlDataSource, Payload> for State {
    fn event(
        _: &mut Self,
        source: &WlDataSource,
        event: wl_data_source::Event,
        payload: &Payload,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { mime_type, fd } => {
                let data = if mime_type == URI_LIST { &payload.uri_list } else { &payload.text };
                // The other side may hang up early; nothing to do about it.
                let _ = fs::File::from(fd).write_all(data);
            }
            wl_data_source::Event::Cancelled | wl_data_source::Event::DndFinished => {
                if let Some((surface, buffer)) = &payload.icon {
                    surface.destroy();
                    buffer.destroy();
                }

                source.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        // Asking for the pointer of a seat that has none is a protocol error.
        if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(capabilities) } = event {
            if capabilities.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(queue, ()));
            }
        }
    }
}

impl Dispatch<WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Button { serial, state: WEnum::Value(button), .. } => {
                let pressed = button == wl_pointer::ButtonState::Pressed;
                *state.press.lock().unwrap() = pressed.then_some(serial);
            }
            wl_pointer::Event::Leave { .. } => *state.press.lock().unwrap() = None,
            _ => {}
        }
    }
}

impl Dispatch<WlDataDevice, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let release = |offer: Option<WlDataOffer>| {
            if let Some(offer) = offer {
                offer.destroy();
            }
        };

        match event {
            wl_data_device::Event::Selection { id } => {
                release(std::mem::replace(&mut state.selection, id));
            }
            wl_data_device::Event::Enter { id, .. } => {
                release(std::mem::replace(&mut state.incoming, id));
            }
            wl_data_device::Event::Leave | wl_data_device::Event::Drop => {
                release(state.incoming.take());
            }
            _ => {}
        }
    }

    event_created_child!(State, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ()),
    ]);
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(State: WlDataDeviceManager);
delegate_noop!(State: WlCompositor);
delegate_noop!(State: WlShmPool);
delegate_noop!(State: ignore WlDataOffer);
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore WlBuffer);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uris_escape_what_they_must() {
        assert_eq!(file_uri(Path::new("/a/b-c_d.png")), "file:///a/b-c_d.png");
        assert_eq!(file_uri(Path::new("/my pics/ñ#1.png")), "file:///my%20pics/%C3%B1%231.png");
    }

    #[test]
    fn icons_shrink_but_never_grow() {
        assert_eq!(fit((1000, 500), 128), (128, 64));
        assert_eq!(fit((40, 20), 128), (40, 20));
        assert_eq!(fit((4000, 1), 128), (128, 1));
    }
}
