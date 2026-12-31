use std::{env, thread, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use x11rb::{
    CURRENT_TIME,
    connection::Connection,
    protocol::{
        randr::ConnectionExt as _,
        xproto::{
            Atom, AtomEnum, ClientMessageEvent, ConnectionExt as _, EventMask, GetPropertyReply,
            MapState, Window as XWindow,
        },
    },
    rust_connection::RustConnection,
};

use super::Target;

x11rb::atom_manager! {
    Atoms: AtomCookies {
        UTF8_STRING,
        _NET_ACTIVE_WINDOW,
        _NET_CLIENT_LIST,
        _NET_CLIENT_LIST_STACKING,
        _NET_CURRENT_DESKTOP,
        _NET_WM_DESKTOP,
        _NET_WM_NAME,
        _NET_WM_PID,
        _NET_WM_STATE,
        _NET_WM_STATE_HIDDEN,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_DIALOG,
        _NET_WM_WINDOW_TYPE_NORMAL,
    }
}

struct Session {
    connection: RustConnection,
    root: XWindow,
    atoms: Atoms,
}

struct Window {
    id: XWindow,
    app: String,
    title: String,
    center: Option<(i32, i32)>,
}

struct Display {
    id: String,
    bounds: (i32, i32, i32, i32),
}

impl Session {
    fn connect() -> Result<Self> {
        ensure!(
            env::var("XDG_SESSION_TYPE").as_deref() != Ok("wayland")
                && env::var_os("WAYLAND_DISPLAY").is_none_or(|name| name.is_empty()),
            "Desktop focus switching requires an X11 session on Linux."
        );
        let (connection, screen) = x11rb::connect(None).context("Could not connect to X11.")?;
        let root = connection.setup().roots[screen].root;
        let atoms = Atoms::new(&connection)?.reply()?;
        Ok(Self {
            connection,
            root,
            atoms,
        })
    }

    fn property(&self, id: XWindow, atom: Atom, kind: impl Into<Atom>) -> Result<GetPropertyReply> {
        Ok(self
            .connection
            .get_property(false, id, atom, kind.into(), 0, 16_384)?
            .reply()?)
    }

    fn words(&self, id: XWindow, atom: Atom, kind: AtomEnum) -> Result<Vec<u32>> {
        let reply = self.property(id, atom, kind)?;
        Ok(reply.value32().into_iter().flatten().collect())
    }

    fn window(&self, id: XWindow, desktop: Option<u32>) -> Result<Option<Window>> {
        let atoms = &self.atoms;
        let kinds = self.words(id, atoms._NET_WM_WINDOW_TYPE, AtomEnum::ATOM)?;
        let normal = [
            atoms._NET_WM_WINDOW_TYPE_NORMAL,
            atoms._NET_WM_WINDOW_TYPE_DIALOG,
        ];
        if kinds.first().is_some_and(|kind| !normal.contains(kind))
            || self
                .words(id, atoms._NET_WM_PID, AtomEnum::CARDINAL)?
                .first()
                == Some(&std::process::id())
        {
            return Ok(None);
        }
        let class = self.property(id, AtomEnum::WM_CLASS.into(), AtomEnum::STRING)?;
        let app = class
            .value
            .split(|byte| *byte == 0)
            .nth(1)
            .unwrap_or_default();
        let app = String::from_utf8_lossy(app).trim().to_owned();
        if app.is_empty() {
            return Ok(None);
        }
        let title = self.property(id, atoms._NET_WM_NAME, atoms.UTF8_STRING)?;
        let title = if title.value.is_empty() {
            self.property(id, AtomEnum::WM_NAME.into(), AtomEnum::STRING)?
        } else {
            title
        };
        let title = String::from_utf8_lossy(&title.value)
            .trim_end_matches('\0')
            .trim()
            .to_owned();
        if title.is_empty() {
            return Ok(None);
        }
        let attributes = self.connection.get_window_attributes(id)?.reply()?;
        if attributes.override_redirect {
            return Ok(None);
        }
        let hidden = self
            .words(id, atoms._NET_WM_STATE, AtomEnum::ATOM)?
            .contains(&atoms._NET_WM_STATE_HIDDEN);
        let workspace = self.words(id, atoms._NET_WM_DESKTOP, AtomEnum::CARDINAL)?;
        let on_desktop = workspace.first().is_none_or(|value| {
            *value == u32::MAX || desktop.is_none_or(|desktop| desktop == *value)
        });
        let center = if !hidden && on_desktop && attributes.map_state == MapState::VIEWABLE {
            let geometry = self.connection.get_geometry(id)?.reply()?;
            let position = self
                .connection
                .translate_coordinates(id, self.root, 0, 0)?
                .reply()?;
            Some((
                i32::from(position.dst_x) + i32::from(geometry.width) / 2,
                i32::from(position.dst_y) + i32::from(geometry.height) / 2,
            ))
        } else {
            None
        };
        Ok(Some(Window {
            id,
            app,
            title,
            center,
        }))
    }

    fn windows(&self) -> Result<Vec<Window>> {
        let desktop = self
            .words(
                self.root,
                self.atoms._NET_CURRENT_DESKTOP,
                AtomEnum::CARDINAL,
            )?
            .first()
            .copied();
        let mut ids = self.words(
            self.root,
            self.atoms._NET_CLIENT_LIST_STACKING,
            AtomEnum::WINDOW,
        )?;
        if ids.is_empty() {
            ids = self.words(self.root, self.atoms._NET_CLIENT_LIST, AtomEnum::WINDOW)?;
        }
        Ok(ids
            .into_iter()
            .rev()
            .filter_map(|id| {
                // A client can close between reading the root list and querying its properties.
                self.window(id, desktop).ok().flatten()
            })
            .collect())
    }

    fn displays(&self) -> Result<Vec<Display>> {
        let monitors = self
            .connection
            .randr_get_monitors(self.root, true)?
            .reply()?
            .monitors;
        monitors
            .into_iter()
            .filter(|monitor| monitor.width > 0 && monitor.height > 0)
            .map(|monitor| {
                let name = self.connection.get_atom_name(monitor.name)?.reply()?.name;
                Ok(Display {
                    id: String::from_utf8_lossy(&name).into_owned(),
                    bounds: (
                        i32::from(monitor.x),
                        i32::from(monitor.y),
                        i32::from(monitor.width),
                        i32::from(monitor.height),
                    ),
                })
            })
            .collect()
    }

    fn focus(&self, id: XWindow) -> Result<()> {
        let active = self.atoms._NET_ACTIVE_WINDOW;
        let event = ClientMessageEvent::new(32, id, active, [1, CURRENT_TIME, 0, 0, 0]);
        self.connection
            .send_event(
                false,
                self.root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                event,
            )?
            .check()?;
        for _ in 0..5 {
            if self.words(self.root, active, AtomEnum::WINDOW)?.first() == Some(&id) {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(40));
        }
        bail!("The X11 window manager did not grant focus.")
    }
}

pub(super) struct PreviousFocus {
    window: XWindow,
    app: String,
}

pub(super) fn capture() -> Option<PreviousFocus> {
    let session = Session::connect().ok()?;
    let active = session
        .words(
            session.root,
            session.atoms._NET_ACTIVE_WINDOW,
            AtomEnum::WINDOW,
        )
        .ok()?
        .first()
        .copied()?;
    let window = session.window(active, None).ok().flatten()?;
    Some(PreviousFocus {
        window: active,
        app: window.app,
    })
}

pub(super) fn targets() -> Result<Vec<Target>> {
    let session = Session::connect()?;
    let mut targets = Vec::new();
    for Window { app, title, .. } in session.windows()? {
        targets.push(Target::App {
            name: app.clone(),
            app: app.clone(),
        });
        targets.push(Target::Window {
            name: app.clone(),
            app,
            title,
        });
    }
    // Older RandR implementations can still list and focus apps and windows.
    for Display {
        id,
        bounds: (_, _, width, height),
    } in session.displays().unwrap_or_default()
    {
        targets.push(Target::Display {
            name: format!("{id} ({width} x {height})"),
            id,
        });
    }
    Ok(targets)
}

pub(super) fn activate(target: &Target) -> Result<()> {
    let session = Session::connect()?;
    let windows = session.windows()?;
    let window = match target {
        Target::App { app, .. } => windows.iter().find(|window| &window.app == app),
        Target::Window { app, title, .. } => {
            let mut matching = windows
                .iter()
                .filter(|window| &window.app == app && &window.title == title);
            let first = matching.next();
            ensure!(
                matching.next().is_none(),
                "Multiple windows match the selected target."
            );
            first
        }
        Target::Display { id, .. } => {
            let (x, y, width, height) = session
                .displays()?
                .into_iter()
                .find(|display| &display.id == id)
                .context("Selected display is disconnected.")?
                .bounds;
            Some(
                windows
                    .iter()
                    .find(|window| {
                        window.center.is_some_and(|(cx, cy)| {
                            (x..x + width).contains(&cx) && (y..y + height).contains(&cy)
                        })
                    })
                    .context("No focusable window on the selected display.")?,
            )
        }
    }
    .context("Selected app or window is no longer available.")?;
    session.focus(window.id)
}

pub(super) fn restore(previous: &PreviousFocus) -> Result<()> {
    let session = Session::connect()?;
    let windows = session.windows()?;
    let window = windows
        .iter()
        .find(|window| window.id == previous.window)
        .or_else(|| windows.iter().find(|window| window.app == previous.app))
        .context("Previous app or window is no longer available.")?;
    session.focus(window.id)
}
