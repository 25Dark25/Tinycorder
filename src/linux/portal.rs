//! The ScreenCast portal: the user picks a screen or window in a system dialog and we get a
//! PipeWire stream of just that. The choice is remembered (a restore token) until the user
//! picks again, so later sessions start without the dialog.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::path::PathBuf;

use ashpd::desktop::screencast::{
    CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType, StartCastOptions,
};
use ashpd::desktop::{CreateSessionOptions, PersistMode, Session, SessionPortal};
use ashpd::zbus::{self, MatchRule, MessageStream, message};
use ashpd::zvariant::{self, OwnedObjectPath};
use futures_util::{FutureExt, StreamExt};

use crate::i18n::tr;

/// A running screencast: the PipeWire connection and node to read from.
pub struct Cast {
    pub fd: OwnedFd,
    pub node: u32,
    session: Session<Screencast>,
    /// The session's `Closed` signal: the desktop ended it (sharing stopped from the desktop,
    /// the screen or window went away). A portal that crashes ends the stream without it.
    closed: MessageStream,
}

impl Cast {
    /// Whether the desktop has ended the session.
    pub fn was_closed(&mut self) -> bool {
        self.closed.next().now_or_never().is_some()
    }
}

impl Drop for Cast {
    fn drop(&mut self) {
        // Ends the screencast (and the desktop's "sharing" indicator) right away.
        let _ = pollster::block_on(self.session.close());
    }
}

fn token_path() -> Option<PathBuf> {
    Some(dirs::config_dir()?.join("tinycorder").join("screencast-token"))
}

/// Whether `text` can be a restore token, which are UUIDs. The portal refuses anything else, such
/// as a file cut short by a power cut, and would do so every time; without one it asks the user.
fn is_token(text: &str) -> bool {
    text.len() == 36 && text.bytes().enumerate().all(|(i, b)| if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_hexdigit() })
}

/// Asks the portal for a stream; shows the dialog unless an earlier choice can be restored.
pub fn start(cursor: bool) -> Result<Cast, String> {
    let token = token_path().and_then(|p| std::fs::read_to_string(p).ok()).filter(|t| is_token(t));
    let result = pollster::block_on(async {
        let proxy = Screencast::new().await?;
        let session = proxy.create_session(CreateSessionOptions::default()).await?;
        let closed = closed_signal(proxy.connection(), &session).await?;
        let cursor = if cursor { CursorMode::Embedded } else { CursorMode::Hidden };
        let options = SelectSourcesOptions::default()
            .set_cursor_mode(cursor)
            .set_sources(SourceType::Monitor | SourceType::Window)
            .set_multiple(false)
            .set_restore_token(token.as_deref())
            .set_persist_mode(PersistMode::ExplicitlyRevoked);
        proxy.select_sources(&session, options).await?;
        let streams = proxy.start(&session, None, StartCastOptions::default()).await?.response()?;
        let node = streams.streams().first().map(|s| s.pipe_wire_node_id());
        let new_token = streams.restore_token().map(str::to_owned);
        let fd = proxy.open_pipe_wire_remote(&session, OpenPipeWireRemoteOptions::default()).await?;
        Ok::<_, ashpd::Error>((session, closed, fd, node, new_token))
    });
    let (session, closed, fd, node, new_token) = result.map_err(|e| match e {
        ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled) => {
            tr!("se canceló la elección de pantalla o ventana", "choosing a screen or window was cancelled").to_owned()
        }
        // Cinnamon, MATE and Xfce have none: say so instead of naming the D-Bus interface, and, on
        // X11, where their screens are listed, what works instead.
        ashpd::Error::PortalNotFound(_) if super::x11::session() => {
            tr!("este escritorio no ofrece compartir pantalla a las apps: usa Captura de pantalla", "this desktop does not offer screen sharing to apps: use Display Capture").to_owned()
        }
        ashpd::Error::PortalNotFound(_) => {
            tr!("este escritorio no ofrece compartir pantalla a las apps (GNOME y KDE Plasma sí)", "this desktop does not offer screen sharing to apps (GNOME and KDE Plasma do)").to_owned()
        }
        e => e.to_string(),
    })?;
    // Restore tokens are single use: keep the new one for next time.
    if let (Some(token), Some(path)) = (new_token, token_path()) {
        let _ = std::fs::create_dir_all(path.parent().unwrap_or(&path));
        // Whole or not at all: a disk that is full leaves the file empty.
        let new = path.with_extension("new");
        if std::fs::write(&new, token).and_then(|()| std::fs::rename(&new, &path)).is_err() {
            let _ = std::fs::remove_file(&new);
        }
    }
    let node = node.ok_or_else(|| tr!("el portal no devolvió ninguna imagen", "the portal returned no stream").to_owned())?;
    Ok(Cast { fd, node, session, closed })
}

/// The `Closed` signal of `session`, on the connection the portal sends it to.
pub(super) async fn closed_signal<T: SessionPortal>(connection: &zbus::Connection, session: &Session<T>) -> Result<MessageStream, ashpd::Error> {
    // ashpd does not give out the session's path, only its D-Bus encoding.
    let context = zvariant::serialized::Context::new_dbus(zvariant::LE, 0);
    let path: OwnedObjectPath = zvariant::to_bytes(context, session)?.deserialize()?.0;
    let rule = MatchRule::builder()
        .msg_type(message::Type::Signal)
        .interface("org.freedesktop.portal.Session")?
        .member("Closed")?
        .path(path)?
        .build();
    Ok(MessageStream::for_match_rule(rule, connection, Some(1)).await?)
}

/// Forgets the remembered choice, so the next session asks again.
pub fn forget() {
    if let Some(path) = token_path() {
        let _ = std::fs::remove_file(path);
    }
}

/// Keeps the screen on, and the computer from sleeping, while it lives: desktops turn both off when
/// nobody touches them, and a screen that is off is recorded black or as a frozen picture.
pub struct Awake(Option<zbus::Connection>);

impl Awake {
    /// Asks the Inhibit portal. The desktop holds to it for as long as the connection it was asked
    /// on, so this one is its own and even a crash ends it. `None` without a session bus.
    pub fn new() -> Option<Self> {
        Self::on(zbus::connection::Builder::session().ok()?)
    }

    fn on(bus: zbus::connection::Builder) -> Option<Self> {
        let connection = pollster::block_on(bus.build()).ok()?;
        let asking = connection.clone();
        // A portal that is slow, or hangs, must not hold up the recording; closing the connection
        // ends the wait.
        std::thread::spawn(move || {
            pollster::block_on(async {
                let (portal, path) = (Some("org.freedesktop.portal.Desktop"), "/org/freedesktop/portal/desktop");
                // Cinnamon refuses a request that does not say whose it is. In Flatpak the portal
                // knows, and refuses to be told: no matter. Waited for, as the portal can take the
                // next call before it is done with this one.
                let app = (super::APP_ID, HashMap::<&str, zvariant::Value>::new());
                let _ = asking.call_method(portal, path, Some("org.freedesktop.host.portal.Registry"), "Register", &app).await;
                let options = HashMap::from([("reason", zvariant::Value::from("Recording the screen"))]);
                // The first is the window it is asked for: none.
                let what = ("", SUSPEND | IDLE, options);
                let _ = asking.call_method(portal, path, Some("org.freedesktop.portal.Inhibit"), "Inhibit", &what).await;
            });
        });
        Some(Self(Some(connection)))
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        if let Some(connection) = self.0.take() {
            let _ = pollster::block_on(connection.close());
        }
    }
}

/// What the Inhibit portal is asked to keep from happening.
const SUSPEND: u32 = 4;
const IDLE: u32 = 8;

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    use super::*;

    #[test]
    fn a_recording_asks_to_stay_awake_until_it_ends() {
        // A session bus of the test's own, and on it a pretend portal.
        let bus = Command::new("dbus-daemon").args(["--session", "--nofork", "--print-address"]).stdout(Stdio::piped()).spawn();
        let Ok(mut bus) = bus else { return eprintln!("skipped, no dbus-daemon") };
        let mut address = String::new();
        BufReader::new(bus.stdout.take().unwrap()).read_line(&mut address).unwrap();
        let builder = || zbus::connection::Builder::address(address.trim()).unwrap();
        pollster::block_on(async {
            let portal = builder().name("org.freedesktop.portal.Desktop").unwrap().build().await.unwrap();
            let mut calls = MessageStream::from(&portal).filter_map(async |m| m.ok().filter(|m| m.message_type() == message::Type::MethodCall)).boxed_local();
            let awake = Awake::on(builder()).expect("a connection");
            let told = calls.next().await.unwrap();
            assert_eq!(told.header().member().unwrap().as_str(), "Register");
            assert_eq!(told.body().deserialize::<(String, HashMap<String, zvariant::OwnedValue>)>().unwrap().0, super::super::APP_ID);
            // Asked only once the portal has answered that.
            std::thread::sleep(std::time::Duration::from_millis(200));
            assert!(calls.next().now_or_never().is_none());
            portal.reply(&told.header(), &()).await.unwrap();
            let asked = calls.next().await.unwrap();
            assert_eq!(asked.header().member().unwrap().as_str(), "Inhibit");
            let (window, what, _): (String, u32, HashMap<String, zvariant::OwnedValue>) = asked.body().deserialize().unwrap();
            assert_eq!((window.as_str(), what), ("", SUSPEND | IDLE));
            // The desktop forgets the request when who made it leaves the bus.
            let desktop = zbus::fdo::DBusProxy::new(&portal).await.unwrap();
            let leaves = async |call: &zbus::Message, awake: Awake| {
                let who = call.header().sender().unwrap().to_owned();
                assert!(desktop.name_has_owner(who.clone().into()).await.unwrap());
                drop(awake);
                let left = std::time::Instant::now();
                while desktop.name_has_owner(who.clone().into()).await.unwrap() {
                    assert!(left.elapsed().as_secs() < 5, "still asking");
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            };
            leaves(&asked, awake).await;
            // Also with a portal that never answers.
            let awake = Awake::on(builder()).expect("a connection");
            let told = calls.next().await.unwrap();
            leaves(&told, awake).await;
        });
        let _ = bus.kill();
        let _ = bus.wait();
    }

    #[test]
    fn a_token_cut_short_is_not_used() {
        assert!(is_token("5f1c2b1e-0a4d-4f6b-9c3a-1b2d3e4f5a6b"));
        for cut in ["", "5f1c2b1e-0a4d", "5f1c2b1e-0a4d-4f6b-9c3a-1b2d3e4f5a6\0", "5f1c2b1e_0a4d_4f6b_9c3a_1b2d3e4f5a6b"] {
            assert!(!is_token(cut), "{cut:?}");
        }
    }
}
