//! Global hotkeys of an X11 session whose desktop has no portal for them (Cinnamon, MATE and Xfce,
//! as on Linux Mint): each combination is grabbed from the X server, which then reports it. Not on
//! Wayland, where the keys typed in a Wayland window never reach the X server.

use std::sync::Arc;
use std::thread::{self, JoinHandle};

use eframe::egui::Key;
use x11rb::connection::Connection;
use x11rb::cookie::VoidCookie;
use x11rb::errors::{ConnectionError, ReplyError, ReplyOrIdError};
use x11rb::protocol::Event;
use x11rb::protocol::xinput::{self, ConnectionExt as _, XIEventMask};
use x11rb::protocol::xproto::{Allow, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, Grab, GrabMode, Mapping, ModMask, Window, WindowClass};
use x11rb::rust_connection::RustConnection;

use super::hotkeys::keysym;

/// What the listener reports.
pub enum Report {
    /// A combination, by its index, was pressed (`true`) or let go.
    Key(usize, bool),
    /// The keyboard's layout changed, and a combination is on another key now: grab them again.
    Moved,
    /// The X server ended the connection: no key will be reported any more.
    Lost,
}

/// Combinations grabbed until this is dropped.
pub struct KeyGrabs {
    conn: Arc<RustConnection>,
    /// Never shown: a message to it ends the listener, which sleeps until the server has something.
    window: Window,
    listener: Option<JoinHandle<()>>,
}

impl KeyGrabs {
    /// Grabs the combinations; also returns those that cannot be had, as another program has them
    /// or the keyboard has no such key.
    pub fn new(texts: Vec<String>, report: impl Fn(Report) + Send + 'static) -> Result<(Self, Vec<String>), String> {
        let (conn, screen) = x11rb::connect(None).map_err(|e| e.to_string())?;
        let root = conn.setup().roots[screen].root;
        let start = || -> Result<_, ReplyOrIdError> {
            // Since 2.1 a key let go is reported also while another program holds the keyboard.
            conn.xinput_xi_query_version(2, 2)?.reply()?;
            let window = conn.generate_id()?;
            conn.create_window(0, window, root, 0, 0, 1, 1, 0, WindowClass::INPUT_ONLY, 0, &CreateWindowAux::new())?.check()?;
            let keys = Keys::read(&conn, &texts)?;
            let mut grabbed = Vec::with_capacity(texts.len());
            for &wanted in &keys.combinations {
                grabbed.push(match wanted {
                    Some(combo) if grab(&conn, root, combo, keys.locks)? => Some(combo),
                    _ => None,
                });
            }
            Ok((window, keys, grabbed))
        };
        let (window, keys, grabbed) = start().map_err(|e| e.to_string())?;
        let failed = texts.iter().zip(&grabbed).filter(|(_, grabbed)| grabbed.is_none()).map(|(text, _)| text.clone()).collect();
        let conn = Arc::new(conn);
        let listener = thread::spawn({
            let conn = conn.clone();
            move || {
                if listen(&conn, root, &keys, &grabbed, &texts, &report).is_err() {
                    report(Report::Lost);
                }
            }
        });
        Ok((Self { conn, window, listener: Some(listener) }, failed))
    }
}

impl Drop for KeyGrabs {
    /// Waits until the keys are free: they may be grabbed again at once, by another connection.
    fn drop(&mut self) {
        let end = ClientMessageEvent::new(32, self.window, 0u32, [0u32; 5]);
        let _ = self.conn.send_event(false, self.window, EventMask::NO_EVENT, end);
        let _ = self.conn.flush();
        if let Some(listener) = self.listener.take() {
            let start = std::time::Instant::now();
            while !listener.is_finished() && start.elapsed() < std::time::Duration::from_millis(100) {
                thread::sleep(std::time::Duration::from_millis(1));
            }
            if !listener.is_finished() {
                let _ = socket2::SockRef::from(self.conn.stream()).shutdown(std::net::Shutdown::Both);
            }
            let _ = listener.join();
        }
    }
}

/// Where the combinations are on the keyboard as it is now.
#[derive(PartialEq)]
struct Keys {
    /// The keycode and the modifiers of each; None if the keyboard has no such key.
    combinations: Vec<Option<(u8, u16)>>,
    /// CapsLock, NumLock and ScrollLock: modifiers too, to the server.
    locks: u16,
}

impl Keys {
    fn read(conn: &RustConnection, texts: &[String]) -> Result<Self, ReplyError> {
        let first = conn.setup().min_keycode;
        let symbols = conn.get_keyboard_mapping(first, conn.setup().max_keycode - first + 1)?;
        let rows = conn.get_modifier_mapping()?.reply()?;
        let symbols = symbols.reply()?;
        // What each key types, from `first` on: alone, with Shift, then in the other layouts.
        let keys: Vec<&[u32]> = symbols.keysyms.chunks_exact(usize::from(symbols.keysyms_per_keycode).max(1)).collect();
        // Shift, CapsLock and Ctrl are always the same; the other five are what the layout says.
        let modifier = |symbol: u32| {
            let is = |&code: &u8| code >= first && keys.get(usize::from(code - first)).is_some_and(|key| key.contains(&symbol));
            let row = rows.keycodes.chunks_exact((rows.keycodes.len() / 8).max(1)).skip(3).position(|row| row.iter().any(is));
            row.map(|i| u16::from(ModMask::M1) << i)
        };
        let alt = modifier(0xffe9).unwrap_or(ModMask::M1.into());
        let [num_lock, scroll_lock] = [0xff7f, 0xff14].map(|symbol| modifier(symbol).unwrap_or(0));
        let locks = (u16::from(ModMask::LOCK) | num_lock | scroll_lock) & !alt;
        let combination = |text: &String| {
            let mut parts: Vec<&str> = text.split('+').collect();
            let (_, symbol) = keysym(Key::from_name(parts.pop()?)?)?;
            let mods = parts.into_iter().try_fold(0, |mods, part| match part {
                "Ctrl" => Some(mods | u16::from(ModMask::CONTROL)),
                "Alt" => Some(mods | alt),
                "Shift" => Some(mods | u16::from(ModMask::SHIFT)),
                _ => None,
            })?;
            let widest = keys.first().map_or(0, |key| key.len());
            let typed = (0..widest).find_map(|i| keys.iter().position(|key| key[i] == symbol));
            Some((typed.map(|i| first + i as u8).or_else(|| usual_place(symbol))?, mods))
        };
        Ok(Self { combinations: texts.iter().map(combination).collect(), locks })
    }
}

/// Where a letter or digit is on a US keyboard, for a layout without Latin letters, such as
/// Russian alone: Settings names its keys that way too.
fn usual_place(symbol: u32) -> Option<u8> {
    const ROWS: [(u8, &str); 4] = [(10, "1234567890"), (24, "qwertyuiop"), (38, "asdfghjkl"), (52, "zxcvbnm")];
    let typed = char::from_u32(symbol)?;
    ROWS.iter().find_map(|(first, row)| Some(first + row.find(typed)? as u8))
}

/// Each mix of CapsLock, NumLock and ScrollLock: a grab is for exactly the modifiers it names.
fn mixes(locks: u16) -> impl Iterator<Item = u16> {
    (0..=locks).filter(move |mix| mix & !locks == 0)
}

/// Grabs a combination whatever the locks are. False, with nothing of it kept, if another program
/// has it.
fn grab(conn: &RustConnection, root: Window, (code, mods): (u8, u16), locks: u16) -> Result<bool, ReplyError> {
    // XGrabKey can succeed and take a shortcut already registered through XInput2 (Cinnamon).
    // Ask XInput2 first. Only failed modifiers appear in its reply, so release every variant
    // even on partial success. Queue the release before waiting for either reply.
    let variants: Vec<_> = mixes(locks).map(|mix| u32::from(mods | mix)).collect();
    let probe = conn.xinput_xi_passive_grab_device(
        x11rb::CURRENT_TIME, root, x11rb::NONE, code.into(), xinput::Device::ALL_MASTER,
        xinput::GrabType::KEYCODE, xinput::GrabMode22::ASYNC, GrabMode::ASYNC,
        xinput::GrabOwner::NO_OWNER, &[XIEventMask::KEY_PRESS.into()], &variants,
    )?;
    let release = conn.xinput_xi_passive_ungrab_device(root, code.into(), xinput::Device::ALL_MASTER, xinput::GrabType::KEYCODE, &variants)?;
    let conflicts = probe.reply()?.modifiers;
    release.check()?;
    if !conflicts.is_empty() {
        return Ok(false);
    }

    // All asked at once, for one answer to wait for.
    let asked: Vec<_> = mixes(locks).map(|mix| grab_key(conn, root, code, mods | mix)).collect();
    let all = asked.into_iter().all(|asked| asked.is_ok_and(|asked| asked.check().is_ok()));
    if !all {
        for mix in mixes(locks) {
            let _ = conn.ungrab_key(code, root, (mods | mix).into());
        }
    }
    Ok(all)
}

/// From its press on, the keyboard waits for `listen`: whatever is pressed next is not lost.
fn grab_key(conn: &RustConnection, root: Window, code: u8, mods: u16) -> Result<VoidCookie<'_, RustConnection>, ConnectionError> {
    conn.grab_key(false, root, mods.into(), code, GrabMode::ASYNC, GrabMode::SYNC)
}

/// Reports the keys until the window gets its message (see `KeyGrabs`).
///
/// The server gives the whole keyboard to a program from the press of a key it grabbed until that
/// key is let go: nobody could walk in a game while talking. So the keyboard is given back at once,
/// before anything that could take time, and the releases are listened for separately (XInput's raw
/// events), only while a hotkey is held.
fn listen(conn: &RustConnection, root: Window, keys: &Keys, grabbed: &[Option<(u8, u16)>], texts: &[String], report: &impl Fn(Report)) -> Result<(), ReplyError> {
    let listen_for = |releases| {
        let mask = xinput::EventMask { deviceid: xinput::Device::ALL_MASTER.into(), mask: vec![releases] };
        conn.xinput_xi_select_events(root, &[mask]).map(drop)
    };
    // Leave configured combinations alone: already grabbed, or another program's.
    let temporary = |code| (0..=0xff).filter(move |mods| !keys.combinations.contains(&Some((code, mods & !keys.locks))));
    // The keys held, and the combination each was pressed in.
    let mut held: Vec<(u8, usize)> = Vec::new();
    let mut moved = false;
    let mut next = None;
    loop {
        let event = match next.take() { Some(event) => event, None => conn.wait_for_event()? };
        match event {
            Event::KeyPress(key) => {
                let combination = Some((key.detail, u16::from(key.state) & 0xff & !keys.locks));
                if held.iter().any(|(code, _)| *code == key.detail) {
                    conn.ungrab_keyboard(x11rb::CURRENT_TIME)?; // it repeats
                } else if let Some(index) = grabbed.iter().position(|grabbed| *grabbed == combination) {
                    listen_for(XIEventMask::RAW_KEY_RELEASE)?;
                    conn.ungrab_keyboard(x11rb::CURRENT_TIME)?;
                    conn.flush()?;
                    report(Report::Key(index, true));
                    held.push((key.detail, index));
                    // It repeats with the modifiers of that moment: if Ctrl was let go first, it
                    // would type in the window in front. So until it is let go it is grabbed with any.
                    for mods in temporary(key.detail) {
                        grab_key(conn, root, key.detail, mods)?;
                    }
                } else {
                    // Grabbed only for its repeats, and pressed anew since: for the window in front.
                    conn.allow_events(Allow::REPLAY_KEYBOARD, x11rb::CURRENT_TIME)?;
                }
            }
            Event::XinputRawKeyRelease(key) => {
                if let Some(i) = held.iter().position(|(code, _)| u32::from(*code) == key.detail) {
                    let (code, index) = held.remove(i);
                    report(Report::Key(index, false));
                    for mods in temporary(code) {
                        conn.ungrab_key(code, root, mods.into())?;
                    }
                    if held.is_empty() {
                        listen_for(XIEventMask::default())?;
                    }
                }
            }
            Event::MappingNotify(change) if change.request != Mapping::POINTER => moved = Keys::read(conn, texts)? != *keys,
            Event::ClientMessage(_) => return conn.ungrab_key(Grab::ANY, root, ModMask::ANY)?.check(),
            _ => {}
        }
        // Not while one is held: grabbed again, its next repeat would be a press.
        if moved && held.is_empty() {
            // A mapping notification can precede a press already waiting in the queue. Reading
            // the layout above can see a later change, so process that press before reporting it.
            next = conn.poll_for_event()?;
            if next.is_none() {
                report(Report::Moved);
                moved = false;
            }
        }
        conn.flush()?;
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc::{self, Receiver};
    use std::time::{Duration, Instant};

    use x11rb::protocol::xproto::{GrabStatus, InputFocus, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, MappingStatus, NotifyMode};
    use x11rb::protocol::xtest::ConnectionExt as _;

    use super::*;
    use crate::hotkeys::{Binding, GlobalHotkeys};

    /// Longer than anything takes: only a test that fails waits for it.
    const LONG: Duration = Duration::from_secs(30);

    // Keycodes of a PC keyboard.
    const CTRL: u8 = 37;
    const SHIFT: u8 = 50;
    const ALT: u8 = 64;
    const SUPER: u8 = 133;
    const ALTGR: u8 = 108;
    const CAPS: u8 = 66;
    const NUM: u8 = 77;
    const SCROLL: u8 = 78;
    const R: u8 = 27;
    const T: u8 = 28;
    const O: u8 = 32;
    const W: u8 = 25;
    const F9: u8 = 75;
    const F10: u8 = 76;

    /// An X server of the test's own; it ends with the test.
    struct Screen(Child);

    impl Drop for Screen {
        fn drop(&mut self) {
            // Not killed: it removes its socket and its lock.
            unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) };
            let _ = self.0.wait();
        }
    }

    /// The hotkeys on an X11 desktop without portals, and the keyboard and the window in front there.
    struct Desk {
        hotkeys: GlobalHotkeys,
        server: i32,
        bindings: Vec<Binding>,
        refused: Vec<String>,
        told: Receiver<(usize, bool)>,
        conn: RustConnection,
        root: Window,
        window: Window,
        /// The keys the window got.
        typed: RefCell<Vec<u8>>,
    }

    impl Desk {
        /// Runs the test `name` again in a process with an X server of its own, where this gives the
        /// desk; here it gives None. Only a child of a test sends keys: never to the user's screen.
        fn new(name: &str, taken: &[(u8, ModMask)], texts: &[&str]) -> Option<Self> {
            const PARENT: &str = "TINYCORDER_TEST_PARENT";
            if std::env::var(PARENT).ok() != Some(std::os::unix::process::parent_id().to_string()) {
                // Keys repeat soon and fast.
                let server = Command::new("Xvfb").args(["-displayfd", "1", "-nolisten", "tcp", "-ardelay", "40", "-arinterval", "5"]).stdout(Stdio::piped()).stderr(Stdio::null()).spawn();
                let Ok(server) = server else {
                    eprintln!("skipped, no Xvfb");
                    return None;
                };
                let (mut server, mut display) = (Screen(server), String::new());
                if BufReader::new(server.0.stdout.take().unwrap()).read_line(&mut display).unwrap() == 0 {
                    eprintln!("skipped, Xvfb does not start");
                    return None;
                }
                let mut test = Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", &format!("linux::key_grabs::tests::{name}"), "--nocapture"])
                    .env(PARENT, std::process::id().to_string()).env("DISPLAY", format!(":{}", display.trim()))
                    .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
                    .env_remove("WAYLAND_DISPLAY").env_remove("WAYLAND_SOCKET").env_remove("XDG_SESSION_TYPE").env_remove("XAUTHORITY")
                    .stdin(Stdio::piped()).spawn().unwrap();
                writeln!(test.stdin.take().unwrap(), ":{} {}", display.trim(), server.0.id()).unwrap();
                assert!(test.wait().unwrap().success(), "see the output above");
                return None;
            }
            let mut display = String::new();
            std::io::stdin().read_line(&mut display).unwrap();
            let (display, server) = display.trim().split_once(' ').expect("no private display handshake");
            assert!(!display.is_empty() && std::env::var("DISPLAY").as_deref() == Ok(display), "no private display");
            let server: i32 = server.parse().unwrap();
            assert!(server > 1);
            let (conn, screen) = x11rb::connect(None).unwrap();
            let root = conn.setup().roots[screen].root;
            let window = conn.generate_id().unwrap();
            let events = CreateWindowAux::new().event_mask(EventMask::KEY_PRESS | EventMask::FOCUS_CHANGE);
            conn.create_window(0, window, root, 0, 0, 9, 9, 0, WindowClass::INPUT_OUTPUT, 0, &events).unwrap().check().unwrap();
            conn.map_window(window).unwrap().check().unwrap();
            conn.set_input_focus(InputFocus::NONE, window, x11rb::CURRENT_TIME).unwrap().check().unwrap();
            for &(code, mods) in taken {
                conn.grab_key(false, root, mods, code, GrabMode::ASYNC, GrabMode::ASYNC).unwrap().check().unwrap();
            }
            let (tell, told) = mpsc::channel();
            let mut hotkeys = GlobalHotkeys::new(move |index, down| tell.send((index, down)).unwrap()).expect("no hotkeys");
            // F10 comes last: see `reported`.
            let bindings: Vec<Binding> = texts.iter().chain(&["F10"]).map(|&text| Binding { id: "", description: String::new(), text: text.into() }).collect();
            let refused = hotkeys.bind(&bindings);
            Some(Self { hotkeys, server, bindings, refused, told, conn, root, window, typed: RefCell::default() })
        }

        fn send(&self, kind: u8, codes: &[u8]) {
            for &code in codes {
                self.conn.xtest_fake_input(kind, code, 0, self.root, 0, 0, 0).unwrap().check().unwrap();
            }
        }

        fn press(&self, codes: &[u8]) {
            self.send(KEY_PRESS_EVENT, codes);
        }

        fn let_go(&self, codes: &[u8]) {
            self.send(KEY_RELEASE_EVENT, codes);
        }

        /// Presses the keys in this order and lets them go in the other.
        fn tap(&self, codes: &[u8]) {
            self.press(codes);
            codes.iter().rev().for_each(|&code| self.let_go(&[code]));
        }

        /// What was reported since the last time: all that comes before a tap of F10.
        fn reported(&self) -> Vec<(usize, bool)> {
            self.tap(&[F10]);
            let last = self.bindings.len() - 1;
            let all: Vec<_> = std::iter::from_fn(|| Some(self.told.recv_timeout(LONG).expect("F10 was lost"))).take_while(|told| *told != (last, false)).collect();
            all.into_iter().filter(|told| *told != (last, true)).collect()
        }

        /// The keys the window got since the last time. After `reported`, or some may be on their way.
        fn typed(&self) -> Vec<u8> {
            self.conn.get_input_focus().unwrap().reply().unwrap();
            self.repeats(0);
            self.typed.take()
        }

        /// Waits for `n` keyboard grabs, from a hotkey's first press or its repeats.
        fn repeats(&self, mut n: usize) {
            let since = Instant::now();
            loop {
                match self.conn.poll_for_event().unwrap() {
                    Some(Event::KeyPress(key)) => self.typed.borrow_mut().push(key.detail),
                    Some(Event::FocusOut(out)) if out.mode == NotifyMode::GRAB => n = n.saturating_sub(1),
                    Some(_) => {}
                    None if n == 0 => return,
                    None => {
                        assert!(since.elapsed() < LONG, "it does not repeat");
                        thread::sleep(Duration::from_millis(1));
                    }
                }
            }
        }

        fn until(&self, what: &str, done: impl Fn(&GlobalHotkeys) -> bool) {
            let since = Instant::now();
            while !done(&self.hotkeys) {
                assert!(since.elapsed() < LONG, "{what}");
                thread::sleep(Duration::from_millis(5));
            }
        }
    }

    #[test]
    fn hotkeys_work_on_an_x11_desktop_without_the_portal() {
        // Another program has two of them, if only while no lock is on.
        let taken = [(R, ModMask::CONTROL | ModMask::M1), (F9, ModMask::CONTROL)];
        let Some(mut desk) = Desk::new("hotkeys_work_on_an_x11_desktop_without_the_portal", &taken, &["Ctrl+Alt+R", "F9", "Ctrl+F9", "Ctrl+Alt+O"]) else { return };
        assert_eq!(desk.refused, ["Ctrl+Alt+R", "Ctrl+F9"]);
        for lock in [None, Some(CAPS), Some(NUM)] {
            lock.iter().for_each(|&lock| desk.tap(&[lock]));
            desk.tap(&[F9]);
            desk.tap(&[CTRL, ALT, O]);
            assert_eq!(desk.reported(), [(1, true), (1, false), (3, true), (3, false)], "{lock:?}");
            // Neither those refused nor others.
            desk.tap(&[CTRL, F9]);
            desk.tap(&[CTRL, ALT, R]);
            desk.tap(&[CTRL, ALT, SHIFT, O]);
            desk.tap(&[SUPER, F9]);
            assert_eq!(desk.reported(), [], "{lock:?}");
            lock.iter().for_each(|&lock| desk.tap(&[lock]));
        }

        // Settings open: the keys are free at once, to be typed there or taken by others.
        desk.typed();
        desk.hotkeys.unbind();
        desk.tap(&[F9]);
        assert_eq!(desk.typed(), [F9]);
        assert!(desk.hotkeys.take_rebind(), "resuming needs a new grab");
        assert!(!desk.hotkeys.take_rebind());
        desk.conn.ungrab_key(Grab::ANY, desk.root, ModMask::ANY).unwrap().check().unwrap();
        for _ in 0..20 {
            assert!(desk.hotkeys.bind(&desk.bindings).is_empty(), "its own keys are in its way");
        }
        desk.tap(&[CTRL, ALT, R]);
        assert_eq!(desk.reported(), [(0, true), (0, false)]);

        // The server ends the connection, whose window is the other one.
        assert_eq!(desk.hotkeys.take_error(), None);
        let windows = desk.conn.query_tree(desk.root).unwrap().reply().unwrap().children;
        desk.conn.kill_client(*windows.iter().find(|w| **w != desk.window).unwrap()).unwrap().check().unwrap();
        desk.until("nothing said that they ended", |hotkeys| hotkeys.take_error().is_some());
        assert!(desk.hotkeys.bind(&desk.bindings).is_empty(), "nor do they come back");
    }

    #[test]
    fn xinput_shortcuts_stay_with_the_desktop() {
        let Some(mut desk) = Desk::new("xinput_shortcuts_stay_with_the_desktop", &[], &["Ctrl+Alt+T", "Ctrl+Shift+T"]) else { return };
        desk.hotkeys.unbind();
        desk.conn.xinput_xi_query_version(2, 2).unwrap().reply().unwrap();
        let devices = desk.conn.xinput_xi_query_device(xinput::Device::ALL_MASTER).unwrap().reply().unwrap();
        let keyboard = devices.infos.iter().find(|d| d.type_ == xinput::DeviceType::MASTER_KEYBOARD).unwrap().deviceid;
        let mods = u32::from(ModMask::CONTROL | ModMask::M1);
        // The desktop owns just one variant. Tinycorder must leave the entire shortcut free.
        let reserve = |mask| {
            let reply = desk.conn.xinput_xi_passive_grab_device(
                x11rb::CURRENT_TIME, desk.root, x11rb::NONE, T.into(), keyboard,
                xinput::GrabType::KEYCODE, xinput::GrabMode22::ASYNC, GrabMode::ASYNC,
                xinput::GrabOwner::NO_OWNER, &[XIEventMask::KEY_PRESS.into()], &[mask],
            ).unwrap().reply().unwrap();
            assert!(reply.modifiers.is_empty());
        };
        reserve(mods);
        assert_eq!(desk.hotkeys.bind(&desk.bindings), ["Ctrl+Alt+T"]);
        let caps = mods | u32::from(ModMask::LOCK);
        reserve(caps); // No successful part of the probe was left behind.
        desk.tap(&[CTRL, SHIFT, T]);
        desk.tap(&[CTRL, ALT, T]);
        desk.tap(&[CAPS]);
        desk.tap(&[CTRL, ALT, T]);
        assert_eq!(desk.reported(), [(1, true), (1, false)]);
        let events = std::iter::from_fn(|| desk.conn.poll_for_event().unwrap());
        assert_eq!(events.filter(|e| matches!(e, Event::XinputKeyPress(k) if k.detail == u32::from(T))).count(), 2);

        desk.conn.xinput_xi_passive_ungrab_device(desk.root, T.into(), keyboard, xinput::GrabType::KEYCODE, &[mods, caps]).unwrap().check().unwrap();
        assert!(desk.hotkeys.bind(&desk.bindings).is_empty());
        desk.tap(&[CTRL, ALT, T]);
        assert_eq!(desk.reported(), [(0, true), (0, false)]);
    }

    #[test]
    fn scroll_lock_and_combined_locks_do_not_change_hotkeys() {
        let Some(mut desk) = Desk::new("scroll_lock_and_combined_locks_do_not_change_hotkeys", &[], &["F9", "Ctrl+Alt+R"]) else { return };
        let mapping = [SHIFT, CAPS, CTRL, ALT, NUM, SCROLL, SUPER, ALTGR];
        assert_eq!(desk.conn.set_modifier_mapping(&mapping).unwrap().reply().unwrap().status, MappingStatus::SUCCESS);
        assert!(desk.hotkeys.bind(&desk.bindings).is_empty());
        for lock in [SCROLL, CAPS, NUM] {
            desk.tap(&[lock]);
            desk.tap(&[F9]);
            desk.tap(&[CTRL, ALT, R]);
            assert_eq!(desk.reported(), [(0, true), (0, false), (1, true), (1, false)], "{lock}");
        }
        assert!(!desk.hotkeys.take_rebind());
    }

    #[test]
    fn a_held_hotkey_counts_once_and_its_release_is_never_lost() {
        let Some(desk) = Desk::new("a_held_hotkey_counts_once_and_its_release_is_never_lost", &[], &["F9", "Ctrl+Alt+R"]) else { return };
        for _ in 0..200 {
            desk.tap(&[F9]);
            assert_eq!(desk.reported(), [(0, true), (0, false)]);
            assert!(desk.typed().is_empty());
            // Drain the tap's focus events first, so these include real repeats of this press.
            desk.press(&[F9]);
            desk.repeats(3);
            desk.let_go(&[F9]);
            assert_eq!(desk.reported(), [(0, true), (0, false)]);
            assert!(desk.typed().is_empty());
        }
        // What is typed meanwhile gets to its window.
        desk.press(&[F9]);
        desk.repeats(2);
        desk.tap(&[W]);
        desk.let_go(&[F9]);
        assert_eq!((desk.reported(), desk.typed()), (vec![(0, true), (0, false)], vec![W]));
        // Its modifiers let go first, or another pressed: it types nothing while it repeats.
        desk.press(&[CTRL, ALT, R]);
        desk.let_go(&[ALT, CTRL]);
        desk.repeats(5);
        desk.press(&[SUPER, ALTGR, SHIFT]);
        desk.repeats(5);
        desk.let_go(&[R, SHIFT, ALTGR, SUPER]);
        assert_eq!((desk.reported(), desk.typed()), (vec![(1, true), (1, false)], vec![CTRL, ALT, SUPER, ALTGR, SHIFT]));
        // Another program takes the whole keyboard meanwhile (a menu).
        desk.press(&[F9]);
        desk.repeats(2);
        let menu = || desk.conn.grab_keyboard(false, desk.root, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC).unwrap().reply().unwrap().status;
        while menu() != GrabStatus::SUCCESS {}
        desk.let_go(&[F9]);
        desk.conn.ungrab_keyboard(x11rb::CURRENT_TIME).unwrap().check().unwrap();
        assert_eq!(desk.reported(), [(0, true), (0, false)]);
    }

    #[test]
    fn hotkeys_can_be_held_together_without_losing_typing_or_releases() {
        let Some(desk) = Desk::new("hotkeys_can_be_held_together_without_losing_typing_or_releases", &[], &["F9", "Ctrl+Alt+R"]) else { return };
        desk.press(&[F9]);
        desk.repeats(3);
        desk.press(&[CTRL, ALT, R]);
        desk.repeats(3);
        desk.let_go(&[ALT, CTRL]);
        desk.repeats(3);
        // X11 repeats only the most recently pressed key: typing W stops R's repeats.
        desk.tap(&[W]);
        desk.let_go(&[R, F9]);
        assert_eq!(desk.reported(), [(0, true), (1, true), (1, false), (0, false)]);
        assert_eq!(desk.typed(), [CTRL, ALT, W]);
    }

    #[test]
    fn unbinding_does_not_wait_for_a_stopped_x_server() {
        let Some(mut desk) = Desk::new("unbinding_does_not_wait_for_a_stopped_x_server", &[], &["F9"]) else { return };
        desk.tap(&[F9]);
        assert_eq!(desk.reported(), [(0, true), (0, false)]);
        // Resume even if unbind blocks: the test must fail without leaving a stopped server.
        let (resume, resumed) = mpsc::channel();
        let server = desk.server;
        let stopped = unsafe { libc::kill(server, libc::SIGSTOP) };
        assert_eq!(stopped, 0);
        let watchdog = thread::spawn(move || {
            let _ = resumed.recv_timeout(Duration::from_secs(2));
            assert_eq!(unsafe { libc::kill(server, libc::SIGCONT) }, 0);
        });
        let start = Instant::now();
        desk.hotkeys.unbind();
        let elapsed = start.elapsed();
        let _ = resume.send(());
        watchdog.join().unwrap();
        assert!(elapsed < Duration::from_secs(1), "unbind waited {elapsed:?}");
        assert_eq!(desk.hotkeys.take_error(), None, "intentional shutdown is not a lost connection");
        assert!(desk.hotkeys.bind(&desk.bindings).is_empty());
        desk.tap(&[F9]);
        assert_eq!(desk.reported(), [(0, true), (0, false)]);
    }

    #[test]
    fn keys_pressed_before_a_hotkey_is_seen_are_not_lost() {
        let Some(desk) = Desk::new("keys_pressed_before_a_hotkey_is_seen_are_not_lost", &[], &["F9", "Ctrl+F9"]) else { return };
        // The server answers nobody else meanwhile, as if Tinycorder was slow.
        desk.conn.grab_server().unwrap().check().unwrap();
        desk.press(&[F9]);
        desk.tap(&[W]);
        desk.let_go(&[F9]);
        desk.tap(&[CTRL, F9]);
        desk.tap(&[SHIFT, F9]);
        desk.conn.ungrab_server().unwrap().check().unwrap();
        assert_eq!(desk.reported(), [(0, true), (0, false), (1, true), (1, false)]);
        assert_eq!(desk.typed(), [W, CTRL, SHIFT, F9]);
    }

    #[test]
    fn a_new_layout_is_followed_once_no_hotkey_is_held() {
        let Some(mut desk) = Desk::new("a_new_layout_is_followed_once_no_hotkey_is_held", &[], &["Ctrl+Alt+R", "F9"]) else { return };
        // Hold the server so a startup MappingNotify is read after the layout has changed,
        // but before the listener gets F9's already queued press.
        desk.conn.grab_server().unwrap().check().unwrap();
        desk.press(&[F9]);
        // R on the key of O, and NumLock another modifier (Mod3).
        let old = desk.conn.get_keyboard_mapping(R, 1).unwrap().reply().unwrap();
        let change = |code, symbols: &[u32]| desk.conn.change_keyboard_mapping(1, code, old.keysyms_per_keycode, symbols).unwrap().check().unwrap();
        change(R, &vec![0; old.keysyms.len()]);
        change(O, &old.keysyms);
        desk.conn.ungrab_server().unwrap().check().unwrap();
        desk.repeats(3);
        assert!(!desk.hotkeys.take_rebind(), "it would be pressed again");
        desk.let_go(&[F9]);
        assert_eq!(desk.reported(), [(1, true), (1, false)]);
        desk.until("the new layout went unseen", GlobalHotkeys::take_rebind);
        assert_eq!(desk.conn.set_modifier_mapping(&[SHIFT, CAPS, CTRL, ALT, 0, NUM, 0, 0]).unwrap().reply().unwrap().status, MappingStatus::SUCCESS);
        assert!(desk.hotkeys.bind(&desk.bindings).is_empty());
        desk.tap(&[NUM]);
        desk.tap(&[CTRL, ALT, O]);
        assert_eq!(desk.reported(), [(0, true), (0, false)]);
        assert!(!desk.hotkeys.take_rebind(), "a retired listener requested another rebind");
    }
}
