//! X11 (and XWayland): one override-redirect window per sprite. Window
//! managers never manage override-redirect windows, so tiling WMs (i3,
//! bspwm, dwm, awesome, xmonad) neither tile nor decorate them. An empty
//! XShape input region lets clicks through.
//!
//! With a compositor running, windows use a 32-bit ARGB visual and blend.
//! Without one, a 24-bit window is cut to the image's alpha with an XShape
//! bounding mask, which is exact for GIFs (their transparency is on/off).

use crate::blit;
use crate::{ACTIVE, Cmd, Live, MAX_SPRITES, apply, next_wake, set_screen};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{ConnectionExt as _, *};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

pub struct Backend {
    conn: RustConnection,
    root: Window,
    depth: u8,
    visual: Visualid,
    colormap: Colormap,
    composited: bool,
    monitor: (i32, i32, u32, u32),
    atoms: Atoms,
}

struct Atoms {
    wm_type: Atom,
    notification: Atom,
    compton_shadow: Atom,
    bypass: Atom,
}

struct Win {
    id: Window,
    gc: Gcontext,
    frame_drawn: Option<usize>,
    alpha_drawn: u32,
}

type Res<T> = Result<T, String>;

fn e<E: std::fmt::Display>(err: E) -> String {
    err.to_string()
}

fn atom(conn: &RustConnection, name: &str) -> Res<Atom> {
    Ok(conn
        .intern_atom(false, name.as_bytes())
        .map_err(e)?
        .reply()
        .map_err(e)?
        .atom)
}

impl Backend {
    pub fn new() -> Res<Backend> {
        let (conn, screen_num) = x11rb::connect(None).map_err(e)?;
        if conn
            .extension_information(shape::X11_EXTENSION_NAME)
            .map_err(e)?
            .is_none()
        {
            return Err("the X server has no SHAPE extension".into());
        }
        let screen = conn.setup().roots[screen_num].clone();
        let root = screen.root;

        let cm_atom = atom(&conn, &format!("_NET_WM_CM_S{screen_num}"))?;
        let composited = conn
            .get_selection_owner(cm_atom)
            .map_err(e)?
            .reply()
            .map_err(e)?
            .owner
            != x11rb::NONE;

        let argb = screen
            .allowed_depths
            .iter()
            .find(|d| d.depth == 32)
            .and_then(|d| {
                d.visuals
                    .iter()
                    .find(|v| v.class == VisualClass::TRUE_COLOR)
                    .map(|v| v.visual_id)
            });
        let (depth, visual, colormap) = match (composited, argb) {
            (true, Some(visual)) => {
                let cmap = conn.generate_id().map_err(e)?;
                conn.create_colormap(ColormapAlloc::NONE, cmap, root, visual)
                    .map_err(e)?;
                (32, visual, cmap)
            }
            _ => (
                screen.root_depth,
                screen.root_visual,
                screen.default_colormap,
            ),
        };

        let monitor = primary_monitor(&conn, root).unwrap_or((
            0,
            0,
            screen.width_in_pixels as u32,
            screen.height_in_pixels as u32,
        ));
        set_screen(monitor.2, monitor.3);

        let atoms = Atoms {
            wm_type: atom(&conn, "_NET_WM_WINDOW_TYPE")?,
            notification: atom(&conn, "_NET_WM_WINDOW_TYPE_NOTIFICATION")?,
            compton_shadow: atom(&conn, "_COMPTON_SHADOW")?,
            bypass: atom(&conn, "_NET_WM_BYPASS_COMPOSITOR")?,
        };
        Ok(Backend {
            conn,
            root,
            depth,
            visual,
            colormap,
            composited: depth == 32,
            monitor,
            atoms,
        })
    }

    pub fn name(&self) -> &'static str {
        if self.composited { "x11" } else { "x11-shaped" }
    }

    pub fn run(self, rx: Receiver<Cmd>) {
        let _ = self.run_inner(rx);
    }

    fn run_inner(&self, rx: Receiver<Cmd>) -> Res<()> {
        let mut lives: Vec<Live> = Vec::new();
        let mut wins: HashMap<u64, Win> = HashMap::new();
        let mut last_raise = Instant::now();
        loop {
            match rx.recv_timeout(next_wake(&lives, Duration::from_millis(500))) {
                Ok(cmd) => {
                    if !apply(&mut lives, cmd, MAX_SPRITES) {
                        break;
                    }
                    let mut stop = false;
                    while let Ok(cmd) = rx.try_recv() {
                        if !apply(&mut lives, cmd, MAX_SPRITES) {
                            stop = true;
                            break;
                        }
                    }
                    if stop {
                        break;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            let now = Instant::now();
            lives.retain(|l| now < l.ends);

            // Windows for sprites that ended or were removed go away.
            let alive: Vec<u64> = lives.iter().map(|l| l.s.id).collect();
            wins.retain(|id, w| {
                let keep = alive.contains(id);
                if !keep {
                    let _ = self.conn.destroy_window(w.id);
                    let _ = self.conn.free_gc(w.gc);
                }
                keep
            });

            while let Some(event) = self.conn.poll_for_event().map_err(e)? {
                if let Event::Expose(ev) = event {
                    if let Some(w) = wins.values_mut().find(|w| w.id == ev.window) {
                        w.frame_drawn = None;
                    }
                }
            }

            let raise = now.duration_since(last_raise) > Duration::from_millis(400);
            for l in lives.iter_mut() {
                l.advance(now);
                let win = match wins.get_mut(&l.s.id) {
                    Some(w) => w,
                    None => {
                        let w = self.create(l)?;
                        wins.entry(l.s.id).or_insert(w)
                    }
                };
                let alpha = if self.composited {
                    (l.alpha(now) * 255.0).round() as u32
                } else {
                    255
                };
                if win.frame_drawn != Some(l.frame) || win.alpha_drawn != alpha {
                    self.paint(win, l, alpha)?;
                    win.frame_drawn = Some(l.frame);
                    win.alpha_drawn = alpha;
                }
                if raise {
                    // Other override-redirect windows (menus, other overlays) may cover ours.
                    self.conn
                        .configure_window(
                            win.id,
                            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                        )
                        .map_err(e)?;
                }
            }
            if raise {
                last_raise = now;
            }
            ACTIVE.store(lives.len(), Ordering::Relaxed);
            self.conn.flush().map_err(e)?;
        }
        for w in wins.values() {
            let _ = self.conn.destroy_window(w.id);
        }
        let _ = self.conn.flush();
        Ok(())
    }

    fn create(&self, l: &Live) -> Res<Win> {
        let (mx, my, mw, mh) = self.monitor;
        let (ox, oy) = l.origin(mw, mh);
        let id = self.conn.generate_id().map_err(e)?;
        let aux = CreateWindowAux::new()
            .background_pixel(0)
            .border_pixel(0)
            .override_redirect(1)
            .colormap(self.colormap)
            .event_mask(EventMask::EXPOSURE);
        self.conn
            .create_window(
                self.depth,
                id,
                self.root,
                (mx + ox) as i16,
                (my + oy) as i16,
                l.s.w as u16,
                l.s.h as u16,
                0,
                WindowClass::INPUT_OUTPUT,
                self.visual,
                &aux,
            )
            .map_err(e)?;
        // Click-through: an empty input shape.
        self.conn
            .shape_rectangles(
                shape::SO::SET,
                shape::SK::INPUT,
                ClipOrdering::UNSORTED,
                id,
                0,
                0,
                &[],
            )
            .map_err(e)?;
        let c = &self.conn;
        c.change_property32(
            PropMode::REPLACE,
            id,
            self.atoms.wm_type,
            AtomEnum::ATOM,
            &[self.atoms.notification],
        )
        .map_err(e)?;
        // picom/compton: no drop shadow around the image.
        c.change_property32(
            PropMode::REPLACE,
            id,
            self.atoms.compton_shadow,
            AtomEnum::CARDINAL,
            &[0],
        )
        .map_err(e)?;
        c.change_property32(
            PropMode::REPLACE,
            id,
            self.atoms.bypass,
            AtomEnum::CARDINAL,
            &[2],
        )
        .map_err(e)?;
        c.change_property8(
            PropMode::REPLACE,
            id,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"giflauncher\0giflauncher\0",
        )
        .map_err(e)?;
        if !self.composited {
            self.set_bounding(id, l)?;
        }
        let gc = self.conn.generate_id().map_err(e)?;
        self.conn
            .create_gc(gc, id, &CreateGCAux::new())
            .map_err(e)?;
        self.conn.map_window(id).map_err(e)?;
        self.conn
            .configure_window(id, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))
            .map_err(e)?;
        Ok(Win {
            id,
            gc,
            frame_drawn: None,
            alpha_drawn: 0,
        })
    }

    /// Cuts a 24-bit window to the pixels of the current frame that are mostly opaque.
    fn set_bounding(&self, id: Window, l: &Live) -> Res<()> {
        let (w, h) = (l.s.w as usize, l.s.h as usize);
        let px = l.pixels();
        let mut rects = Vec::new();
        for y in 0..h {
            let mut x = 0;
            while x < w {
                while x < w && px[(y * w + x) * 4 + 3] < 128 {
                    x += 1;
                }
                let start = x;
                while x < w && px[(y * w + x) * 4 + 3] >= 128 {
                    x += 1;
                }
                if x > start {
                    rects.push(Rectangle {
                        x: start as i16,
                        y: y as i16,
                        width: (x - start) as u16,
                        height: 1,
                    });
                }
            }
        }
        self.conn
            .shape_rectangles(
                shape::SO::SET,
                shape::SK::BOUNDING,
                ClipOrdering::YX_SORTED,
                id,
                0,
                0,
                &rects,
            )
            .map_err(e)?;
        Ok(())
    }

    fn paint(&self, win: &Win, l: &Live, alpha: u32) -> Res<()> {
        let (w, h) = (l.s.w, l.s.h);
        let src = l.pixels();
        let scaled;
        let data: &[u8] = if alpha >= 255 {
            src
        } else {
            let mut buf = vec![0u8; src.len()];
            blit::over(&mut buf, w, h, src, w, h, 0, 0, alpha);
            scaled = buf;
            &scaled
        };
        if !self.composited {
            self.set_bounding(win.id, l)?;
        }
        // Split into strips that fit in one request.
        let row = w as usize * 4;
        let max = self
            .conn
            .maximum_request_bytes()
            .saturating_sub(64)
            .max(row);
        let rows_per = (max / row).max(1);
        let mut y = 0usize;
        while y < h as usize {
            let n = rows_per.min(h as usize - y);
            self.conn
                .put_image(
                    ImageFormat::Z_PIXMAP,
                    win.id,
                    win.gc,
                    w as u16,
                    n as u16,
                    0,
                    y as i16,
                    0,
                    self.depth,
                    &data[y * row..(y + n) * row],
                )
                .map_err(e)?;
            y += n;
        }
        Ok(())
    }
}

/// The primary RandR monitor (or the first), as x, y, width, height.
fn primary_monitor(conn: &RustConnection, root: Window) -> Option<(i32, i32, u32, u32)> {
    let reply = conn.randr_get_monitors(root, true).ok()?.reply().ok()?;
    let m = reply
        .monitors
        .iter()
        .find(|m| m.primary)
        .or_else(|| reply.monitors.first())?;
    Some((m.x as i32, m.y as i32, m.width as u32, m.height as u32))
}
