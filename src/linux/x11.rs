//! The screens and windows of an X11 desktop, read directly where no ScreenCast portal is available
//! (Cinnamon, MATE and Xfce, as on Linux Mint). Each monitor is listed with RandR and copied
//! through shared memory (MIT-SHM), with the pointer drawn in from XFixes. A window's picture comes
//! from Composite, which keeps it whole whatever is in front of the window.

use x11rb::connection::Connection;
use x11rb::errors::ReplyError;
use x11rb::protocol::ErrorKind;
use x11rb::protocol::composite::{ConnectionExt as _, Redirect};
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shm::ConnectionExt as _;
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask, GetPropertyReply, ImageFormat, ImageOrder, Setup, Window};
use x11rb::rust_connection::RustConnection;

use crate::i18n::tr;

/// A monitor: where it is on the X screen, its size in pixels and its output's name ("eDP-1").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Monitor {
    /// The atom of its name, which stays while the X server runs, whatever the others do.
    pub id: u32,
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
    pub name: String,
}

/// Whether this is an X11 session. Under Wayland an X11 app sees only other X11 apps, so the
/// screen cannot be read there.
pub fn session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("DISPLAY").is_some_and(|d| !d.is_empty())
}

/// The monitors, the primary one first; none outside an X11 session or if it cannot be reached.
pub fn monitors() -> Vec<Monitor> {
    if !session() {
        return Vec::new();
    }
    x11rb::connect(None).ok().map(|(conn, screen)| list(&conn, conn.setup().roots[screen].root)).unwrap_or_default()
}

/// The windows the window manager lists, but for its panels and desktop and Tinycorder's own: each
/// with its name, "title — application".
pub fn windows() -> Vec<(Window, String)> {
    if !session() {
        return Vec::new();
    }
    x11rb::connect(None).ok().and_then(|(conn, screen)| list_windows(&conn, conn.setup().roots[screen].root)).unwrap_or_default()
}

fn list_windows(conn: &RustConnection, root: Window) -> Option<Vec<(Window, String)>> {
    let [listed, kind, dock, desktop, pid] =
        ["_NET_CLIENT_LIST", "_NET_WM_WINDOW_TYPE", "_NET_WM_WINDOW_TYPE_DOCK", "_NET_WM_WINDOW_TYPE_DESKTOP", "_NET_WM_PID"].map(|name| atom(conn, name));
    let windows: Vec<Window> = property(conn, root, listed?)?.value32()?.collect();
    let shown = |&window: &Window| {
        let kinds: Vec<u32> = property(conn, window, kind?).and_then(|r| Some(r.value32()?.collect())).unwrap_or_default();
        if kinds.iter().any(|&k| Some(k) == dock || Some(k) == desktop) {
            return None;
        }
        let name = name(conn, window)?;
        // The class too: each Flatpak counts its processes on its own, so others have this number.
        let own = name.ends_with(super::APP_ID) && pid.and_then(|pid| number(conn, window, pid)) == Some(std::process::id());
        (!own).then_some((window, name))
    };
    Some(windows.iter().filter_map(shown).collect())
}

/// A window's name, "title — application"; None without a title.
pub fn window_name(window: Window) -> Option<String> {
    let (conn, _) = x11rb::connect(None).ok().filter(|_| session())?;
    name(&conn, window)
}

fn name(conn: &RustConnection, window: Window) -> Option<String> {
    let utf8 = atom(conn, "UTF8_STRING");
    let text = |name| {
        let reply = property(conn, window, name)?;
        // The old names are Latin-1.
        let text = if Some(reply.type_) == utf8 { String::from_utf8_lossy(&reply.value).into_owned() } else { reply.value.iter().map(|&b| char::from(b)).collect() };
        Some(text).filter(|text: &String| !text.trim().is_empty())
    };
    let title = atom(conn, "_NET_WM_NAME").and_then(text).or_else(|| text(AtomEnum::WM_NAME.into()))?;
    // The instance and the class: "Navigator\0firefox\0".
    let class = text(AtomEnum::WM_CLASS.into()).unwrap_or_default();
    // app.rs finds a saved window again by the application after the last " — ".
    Some(format!("{title} — {}", class.split('\0').nth(1).unwrap_or_default()))
}

fn atom(conn: &RustConnection, name: &str) -> Option<u32> {
    conn.intern_atom(false, name.as_bytes()).ok()?.reply().ok().map(|r| r.atom)
}

fn property(conn: &RustConnection, window: Window, name: u32) -> Option<GetPropertyReply> {
    conn.get_property(false, window, name, AtomEnum::ANY, 0, 1 << 16).ok()?.reply().ok().filter(|r| r.type_ != 0)
}

fn number(conn: &RustConnection, window: Window, name: u32) -> Option<u32> {
    property(conn, window, name)?.value32()?.next()
}

/// Whether the window is still open, maybe minimized.
pub fn window_open(window: Window) -> bool {
    session() && x11rb::connect(None).is_ok_and(|(conn, _)| is_open(&conn, window))
}

fn is_open(conn: &RustConnection, window: Window) -> bool {
    conn.get_window_attributes(window).is_ok_and(|c| c.reply().is_ok())
}

/// The process a window says it belongs to.
pub fn window_owner(window: Window) -> Option<u32> {
    let (conn, _) = x11rb::connect(None).ok().filter(|_| session())?;
    number(&conn, window, atom(&conn, "_NET_WM_PID")?)
}

fn unavailable() -> String {
    tr!("esta fuente no está disponible", "this source is not available").to_owned()
}

fn list(conn: &RustConnection, root: Window) -> Vec<Monitor> {
    let screen = conn.setup().roots.iter().find(|s| s.root == root);
    // Without RandR (an old or minimal X server) the whole screen is one monitor.
    let whole = || screen.map(|s| Monitor { id: 0, x: 0, y: 0, width: s.width_in_pixels, height: s.height_in_pixels, name: String::new() });
    let Some(reply) = conn.randr_get_monitors(root, true).ok().and_then(|c| c.reply().ok()) else {
        return whole().into_iter().collect();
    };
    let mut monitors: Vec<(bool, Monitor)> = reply
        .monitors
        .iter()
        .filter(|m| m.width > 0 && m.height > 0)
        .map(|m| {
            let name = conn.get_atom_name(m.name).ok().and_then(|c| c.reply().ok()).map(|r| String::from_utf8_lossy(&r.name).into_owned());
            (m.primary, Monitor { id: m.name, x: m.x, y: m.y, width: m.width, height: m.height, name: name.unwrap_or_default() })
        })
        .collect();
    if monitors.is_empty() {
        return whole().into_iter().collect();
    }
    // Stable: the others keep the server's order.
    monitors.sort_by_key(|(primary, _)| !primary);
    monitors.into_iter().map(|(_, m)| m).collect()
}

/// What a `Grabber` copies: a monitor or a window, by its id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Monitor(u32),
    Window(Window),
}

/// Where the picture is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Place {
    /// What it is read from: the root window, or the picture Composite keeps of a window.
    drawable: u32,
    /// Its top left corner there.
    x: i16,
    y: i16,
    /// The same corner on the X screen, where the pointer is.
    screen: (i32, i32),
    width: u16,
    height: u16,
}

/// Copies the pictures of one monitor or window.
pub struct Grabber {
    conn: RustConnection,
    root: Window,
    target: Target,
    place: Place,
    /// Red in the low byte of each pixel (RGBx) rather than blue (BGRx).
    red_first: bool,
    /// Where the server puts the pictures; without it (a remote X server) they come over the
    /// connection, which is slower.
    shm: Option<Shm>,
    cursor: bool,
    /// The window was closed. Asking for it is not enough: another may have its id already.
    closed: bool,
    /// The property where a window says how wide the shadow is that it draws around itself.
    shadow: u32,
}

/// A shared memory segment attached to the X server.
struct Shm {
    seg: u32,
    addr: *mut u8,
    size: usize,
}

impl Grabber {
    /// With the pointer drawn in or not.
    pub fn new(target: Target, cursor: bool) -> Result<Self, String> {
        let (conn, screen) = x11rb::connect(None).map_err(|e| e.to_string())?;
        let root = &conn.setup().roots[screen];
        let (depth, visual, root) = (root.root_depth, root.root_visual, root.root);
        let mut place = Place::default();
        let (depth, visual) = match target {
            Target::Monitor(_) => (depth, visual),
            Target::Window(window) => {
                // Tells when it is closed.
                let events = ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY);
                conn.change_window_attributes(window, &events).ok().and_then(|c| c.check().ok()).ok_or_else(unavailable)?;
                // Its picture is kept apart from the screen's while this connection lasts.
                conn.composite_query_version(0, 4).ok().and_then(|c| c.reply().ok()).ok_or_else(unavailable)?;
                conn.composite_redirect_window(window, Redirect::AUTOMATIC).ok().and_then(|c| c.check().ok()).ok_or_else(unavailable)?;
                place.drawable = conn.generate_id().map_err(|e| e.to_string())?;
                let geometry = conn.get_geometry(window).ok().and_then(|c| c.reply().ok()).ok_or_else(unavailable)?;
                let attributes = conn.get_window_attributes(window).ok().and_then(|c| c.reply().ok()).ok_or_else(unavailable)?;
                (geometry.depth, attributes.visual)
            }
        };
        let red_first = red_first(conn.setup(), depth, visual)
            .ok_or_else(|| tr!("los colores de esta pantalla no son compatibles", "this screen's colours are not supported").to_owned())?;
        let shadow = atom(&conn, "_GTK_FRAME_EXTENTS").unwrap_or_default();
        let mut grabber = Self { conn, root, target, place, red_first, shm: None, cursor: false, closed: false, shadow };
        if matches!(target, Target::Monitor(_)) {
            grabber.follow()?;
        }
        grabber.cursor = cursor && grabber.conn.xfixes_query_version(4, 0).ok().and_then(|c| c.reply().ok()).is_some();
        Ok(grabber)
    }

    /// Reads the monitor from where it is now: its resolution, or the place of the monitors, may
    /// have changed. An error if it is not there. A window is followed at each picture.
    pub fn follow(&mut self) -> Result<(), String> {
        let Target::Monitor(id) = self.target else { return Ok(()) };
        let m = list(&self.conn, self.root).into_iter().find(|m| m.id == id).ok_or_else(unavailable)?;
        self.read_from(Place { drawable: self.root, x: m.x, y: m.y, screen: (m.x.into(), m.y.into()), width: m.width, height: m.height });
        Ok(())
    }

    fn read_from(&mut self, place: Place) {
        let resized = (place.width, place.height) != (self.place.width, self.place.height);
        self.place = place;
        if resized {
            self.detach_shm();
            self.shm = self.attach_shm();
        }
    }

    /// Asks Composite for the window's picture as it is now, to be freed once read. False while it
    /// has none: minimized, or on another workspace.
    fn take_window(&mut self, window: Window) -> Result<bool, String> {
        let picture = self.place.drawable;
        // All asked at once, for one answer to wait for. A resized window has another picture.
        let named = self.conn.composite_name_window_pixmap(window, picture).map_err(could_not_read)?;
        let geometry = self.conn.get_geometry(window).map_err(could_not_read)?;
        let size = self.conn.get_geometry(picture).map_err(could_not_read)?;
        let corner = self.conn.translate_coordinates(window, self.root, 0, 0).map_err(could_not_read)?;
        let shadow = self.conn.get_property(false, window, self.shadow, AtomEnum::CARDINAL, 0, 4).map_err(could_not_read)?;
        let (geometry, size, corner, shadow) = (geometry.reply(), size.reply(), corner.reply(), shadow.reply());
        // Told before the answers if it was closed before it was asked for: the picture is then of
        // another window with its id.
        while let Some(event) = self.conn.poll_for_event().map_err(could_not_read)? {
            self.closed |= matches!(event, Event::DestroyNotify(e) if e.window == window);
        }
        let named = named.check();
        if self.closed {
            if named.is_ok() {
                let _ = self.conn.free_pixmap(picture);
            }
            return Err(unavailable());
        }
        match named {
            Err(ReplyError::X11Error(e)) if e.error_kind == ErrorKind::Match && geometry.is_ok() => return Ok(false),
            named => named.map_err(could_not_read)?,
        }
        let place = geometry.map_err(could_not_read).and_then(|window| {
            let (size, corner) = (size.map_err(could_not_read)?, corner.map_err(could_not_read)?);
            // The picture has the window's border around it, and inside it the shadow of one that
            // draws its own title bar (GTK), which would be black.
            let border = window.border_width;
            let (width, height) = (size.width.saturating_sub(2 * border).max(1), size.height.saturating_sub(2 * border).max(1));
            let [left, right, top, bottom] = shadow.ok().and_then(|r| shadow_inside(&r.value32()?.collect::<Vec<_>>(), width, height)).unwrap_or_default();
            Ok(Place {
                drawable: picture,
                x: (border + left) as i16,
                y: (border + top) as i16,
                screen: (i32::from(corner.dst_x) + i32::from(left), i32::from(corner.dst_y) + i32::from(top)),
                width: width - left - right,
                height: height - top - bottom,
            })
        });
        match place {
            Ok(place) => self.read_from(place),
            Err(e) => {
                let _ = self.conn.free_pixmap(picture);
                return Err(e);
            }
        }
        Ok(true)
    }

    /// The window was closed: nothing more comes of it.
    pub fn closed(&self) -> bool {
        self.closed || matches!(self.target, Target::Window(window) if !is_open(&self.conn, window))
    }

    pub fn size(&self) -> (u32, u32) {
        (self.place.width.into(), self.place.height.into())
    }

    pub fn red_first(&self) -> bool {
        self.red_first
    }

    /// A shared memory segment for one picture, attached to the server; None where it cannot
    /// be (a remote server, or no MIT-SHM).
    fn attach_shm(&self) -> Option<Shm> {
        self.conn.shm_query_version().ok()?.reply().ok()?;
        let size = self.place.width as usize * self.place.height as usize * 4;
        let id = unsafe { libc::shmget(libc::IPC_PRIVATE, size, libc::IPC_CREAT | 0o600) };
        if id < 0 {
            return None;
        }
        let addr = unsafe { libc::shmat(id, std::ptr::null(), 0) };
        let attached = (addr as isize != -1).then(|| -> Option<u32> {
            let seg = self.conn.generate_id().ok()?;
            self.conn.shm_attach(seg, id as u32, false).ok()?.check().ok()?;
            Some(seg)
        });
        // Freed once both sides let go of it, also if Tinycorder ends without detaching.
        unsafe { libc::shmctl(id, libc::IPC_RMID, std::ptr::null_mut()) };
        match attached {
            Some(Some(seg)) => Some(Shm { seg, addr: addr.cast(), size }),
            Some(None) => {
                unsafe { libc::shmdt(addr) };
                None
            }
            None => None,
        }
    }

    /// The picture now: rows of `width * 4` bytes, BGRx or RGBx (`red_first`). None while a window
    /// has none (see `take_window`).
    pub fn grab(&mut self) -> Result<Option<Vec<u8>>, String> {
        let mut pixels = match self.target {
            Target::Monitor(_) => self.read()?,
            Target::Window(window) => {
                if !self.take_window(window)? {
                    return Ok(None);
                }
                let pixels = self.read();
                let _ = self.conn.free_pixmap(self.place.drawable);
                pixels?
            }
        };
        if self.cursor
            && let Ok(Ok(cursor)) = self.conn.xfixes_get_cursor_image().map(|c| c.reply())
        {
            let (x, y) = self.place.screen;
            let at = (i32::from(cursor.x) - i32::from(cursor.xhot) - x, i32::from(cursor.y) - i32::from(cursor.yhot) - y);
            draw_cursor(&mut pixels, self.size(), &cursor.cursor_image, (cursor.width.into(), cursor.height.into()), at, self.red_first);
        }
        Ok(Some(pixels))
    }

    fn read(&self) -> Result<Vec<u8>, String> {
        let Place { drawable, x, y, width, height, .. } = self.place;
        let Some(shm) = &self.shm else {
            let reply = self.conn.get_image(ImageFormat::Z_PIXMAP, drawable, x, y, width, height, !0).map_err(could_not_read)?.reply();
            return Ok(reply.map_err(could_not_read)?.data);
        };
        let reply = self.conn.shm_get_image(drawable, x, y, width, height, !0, ImageFormat::Z_PIXMAP.into(), shm.seg, 0).map_err(could_not_read)?.reply();
        reply.map_err(could_not_read)?;
        // The server has written the picture by the time it replies.
        Ok(unsafe { std::slice::from_raw_parts(shm.addr, shm.size) }.to_vec())
    }
}

/// A window's shadow (left, right, top, bottom), if it leaves something of its picture.
fn shadow_inside(sides: &[u32], width: u16, height: u16) -> Option<[u16; 4]> {
    let &[left, right, top, bottom] = sides else { return None };
    let fits = |a: u32, b: u32, size: u16| a.checked_add(b).is_some_and(|sum| sum < u32::from(size));
    (fits(left, right, width) && fits(top, bottom, height)).then_some([left as u16, right as u16, top as u16, bottom as u16])
}

fn could_not_read(e: impl std::fmt::Display) -> String {
    tr!("no se pudo leer la pantalla: {}", "could not read the screen: {}", e)
}

/// Whether red comes before blue in pictures of this depth and visual. None if they are not 24-bit
/// colour in 32-bit pixels, the low byte first, which is what every desktop uses.
fn red_first(setup: &Setup, depth: u8, visual: u32) -> Option<bool> {
    let bits = setup.pixmap_formats.iter().find(|f| f.depth == depth)?.bits_per_pixel;
    if bits != 32 || setup.image_byte_order != ImageOrder::LSB_FIRST {
        return None;
    }
    let visual = setup.roots.iter().flat_map(|s| &s.allowed_depths).flat_map(|d| &d.visuals).find(|v| v.visual_id == visual)?;
    match (visual.red_mask, visual.green_mask, visual.blue_mask) {
        (0xff_0000, 0xff00, 0xff) => Some(false),
        (0xff, 0xff00, 0xff_0000) => Some(true),
        _ => None,
    }
}

impl Grabber {
    fn detach_shm(&mut self) {
        if let Some(shm) = self.shm.take() {
            let _ = self.conn.shm_detach(shm.seg).map(|c| c.check());
            unsafe { libc::shmdt(shm.addr.cast()) };
        }
    }
}

impl Drop for Grabber {
    fn drop(&mut self) {
        self.detach_shm();
    }
}

/// Draws the pointer, `size` pixels of premultiplied ARGB with its top left corner `at`, onto
/// `pixels`, a picture of `frame` pixels; what falls outside is left out.
fn draw_cursor(pixels: &mut [u8], frame: (u32, u32), cursor: &[u32], (w, h): (u32, u32), at: (i32, i32), red_first: bool) {
    for cy in 0..h as i32 {
        let y = at.1 + cy;
        if y < 0 || y >= frame.1 as i32 {
            continue;
        }
        for cx in 0..w as i32 {
            let x = at.0 + cx;
            let Some(&argb) = cursor.get((cy * w as i32 + cx) as usize) else { return };
            let alpha = argb >> 24;
            if x < 0 || x >= frame.0 as i32 || alpha == 0 {
                continue;
            }
            let [b, g, r] = [argb & 0xff, (argb >> 8) & 0xff, (argb >> 16) & 0xff];
            let source = if red_first { [r, g, b] } else { [b, g, r] };
            let i = (y as usize * frame.0 as usize + x as usize) * 4;
            for (dst, src) in pixels[i..i + 3].iter_mut().zip(source) {
                *dst = (src + u32::from(*dst) * (255 - alpha) / 255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "needs an X server, such as Xvfb, without a window manager"]
    fn a_window_is_read_behind_others_resized_minimized_and_until_closed() {
        use x11rb::protocol::xproto::{ConfigureWindowAux, CreateWindowAux, PropMode, WindowClass};
        use x11rb::wrapper::ConnectionExt as _;
        let (conn, screen) = x11rb::connect(None).unwrap();
        let root = conn.setup().roots[screen].root;
        let open = |(x, y, width, height, border), colour, title: &str, class: &str| {
            let window = conn.generate_id().unwrap();
            let look = CreateWindowAux::new().background_pixel(colour).border_pixel(0);
            conn.create_window(0, window, root, x, y, width, height, border, WindowClass::INPUT_OUTPUT, 0, &look).unwrap().check().unwrap();
            conn.change_property8(PropMode::REPLACE, window, atom(&conn, "_NET_WM_NAME").unwrap(), atom(&conn, "UTF8_STRING").unwrap(), title.as_bytes()).unwrap();
            conn.change_property8(PropMode::REPLACE, window, AtomEnum::WM_CLASS, AtomEnum::STRING, class.as_bytes()).unwrap();
            conn.change_property32(PropMode::REPLACE, window, atom(&conn, "_NET_WM_PID").unwrap(), AtomEnum::CARDINAL, &[std::process::id()]).unwrap();
            conn.map_window(window).unwrap().check().unwrap();
            window
        };
        let red = open((40, 30, 64, 48, 3), 0xff_0000, "Año — 1", "one\0One\0");
        let blue = open((0, 0, 200, 200, 0), 0xff, "Panel", "two\0Two\0");
        let own = open((0, 0, 8, 8, 0), 0xff, "Tinycorder", &format!("tinycorder\0{}\0", crate::linux::APP_ID));
        let list = |name: &str, window, kind: AtomEnum, values: &[u32]| conn.change_property32(PropMode::REPLACE, window, atom(&conn, name).unwrap(), kind, values).unwrap().check().unwrap();
        list("_NET_CLIENT_LIST", root, AtomEnum::WINDOW, &[red, blue, own]);
        assert_eq!(windows(), [(red, "Año — 1 — One".to_owned()), (blue, "Panel — Two".to_owned())]);
        list("_NET_WM_WINDOW_TYPE", blue, AtomEnum::ATOM, &[atom(&conn, "_NET_WM_WINDOW_TYPE_DOCK").unwrap()]);
        assert_eq!(windows().len(), 1, "a panel");
        assert_eq!((window_open(red), window_owner(red)), (true, Some(std::process::id())));

        let mut grabber = Grabber::new(Target::Window(red), false).unwrap();
        // All of one colour, without the border or what is in front.
        let whole = |grabber: &mut Grabber, size: (u32, u32)| {
            let pixels = grabber.grab().unwrap().expect("a picture");
            assert_eq!((grabber.size(), pixels.len() as u32), (size, size.0 * size.1 * 4));
            assert!(pixels.chunks(4).all(|p| p[..3] == [0, 0, 255]), "{size:?}");
        };
        // Drawn again: what was behind another window was never drawn before it was read apart.
        let draw = || conn.clear_area(false, red, 0, 0, 0, 0).unwrap().check().unwrap();
        draw();
        whole(&mut grabber, (64, 48));
        conn.configure_window(red, &ConfigureWindowAux::new().x(10).width(100).height(30)).unwrap().check().unwrap();
        draw();
        whole(&mut grabber, (100, 30));
        assert_eq!(grabber.place.screen, (13, 33), "inside the border");
        // The shadow it draws around itself is left out; not one larger than the window.
        list("_GTK_FRAME_EXTENTS", red, AtomEnum::CARDINAL, &[10, 20, 3, 5]);
        whole(&mut grabber, (70, 22));
        assert_eq!(grabber.place.screen, (23, 36), "inside the shadow");
        list("_GTK_FRAME_EXTENTS", red, AtomEnum::CARDINAL, &[60, 60, 0, 0]);
        whole(&mut grabber, (100, 30));
        conn.delete_property(red, atom(&conn, "_GTK_FRAME_EXTENTS").unwrap()).unwrap().check().unwrap();
        conn.unmap_window(red).unwrap().check().unwrap();
        assert!(grabber.grab().unwrap().is_none() && !grabber.closed(), "minimized");
        conn.map_window(red).unwrap().check().unwrap();
        draw();
        whole(&mut grabber, (100, 30));
        conn.destroy_window(red).unwrap().check().unwrap();
        // Another one with its id is not it.
        conn.create_window(0, red, root, 0, 0, 100, 30, 0, WindowClass::INPUT_OUTPUT, 0, &CreateWindowAux::new()).unwrap().check().unwrap();
        assert!(grabber.grab().is_err() && grabber.closed());
        conn.destroy_window(red).unwrap().check().unwrap();
        assert!(!window_open(red) && window_owner(red).is_none());
    }

    #[test]
    fn the_pointer_is_drawn_over_the_picture_and_cut_at_its_edges() {
        // A 4×2 grey picture, BGRx.
        let mut pixels = [100u8, 100, 100, 0].repeat(8);
        // 2×2 pointer: opaque red, half-transparent white (premultiplied), clear, opaque blue.
        let cursor = [0xffff_0000, 0x8080_8080, 0, 0xff00_00ff];
        draw_cursor(&mut pixels, (4, 2), &cursor, (2, 2), (3, 0), false);
        let pixel = |x: usize, y: usize| &pixels[(y * 4 + x) * 4..(y * 4 + x) * 4 + 3];
        // Only its left column is inside the picture.
        assert_eq!(pixel(3, 0), [0, 0, 255], "red, as BGR");
        assert_eq!(pixel(3, 1), [100, 100, 100], "a clear pixel leaves the picture");
        assert_eq!(pixel(2, 0), [100, 100, 100], "outside the pointer");
        // Now only its right column is inside, on RGBx: half-transparent white over grey, then blue.
        let mut pixels = [100u8, 100, 100, 0].repeat(4);
        draw_cursor(&mut pixels, (2, 2), &cursor, (2, 2), (-1, 0), true);
        // 128 of white, and 100 of grey times what the pointer lets through (127 of 255).
        assert_eq!(&pixels[0..3], [177; 3]);
        assert_eq!(&pixels[8..11], [0, 0, 255], "blue, as RGB");
    }
}
