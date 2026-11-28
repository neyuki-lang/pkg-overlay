//! Wayland: one fullscreen wlr-layer-shell surface on the overlay layer,
//! with an empty input region (clicks pass through) and no keyboard
//! interactivity, created while sprites are on screen and destroyed when the
//! last one ends. Tiling compositors (niri, sway, Hyprland, river) never
//! tile layer surfaces, and the overlay layer sits above fullscreen windows.

use crate::blit::{self, Rect};
use crate::{ACTIVE, Cmd, Live, MAX_SPRITES, apply, next_wake, set_screen};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, Region},
    delegate_compositor, delegate_layer, delegate_output, delegate_registry, delegate_shm,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
    },
    shm::{
        Shm, ShmHandler,
        slot::{Buffer, SlotPool},
    },
};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};
use wayland_client::{
    Connection, EventQueue, QueueHandle,
    backend::WaylandError,
    globals::registry_queue_init,
    protocol::{wl_output, wl_shm, wl_surface},
};

struct Surf {
    layer: LayerSurface,
    configured: bool,
    closed: bool,
    w: u32,
    h: u32,
    /// Buffers with the rectangles last drawn into each.
    buffers: Vec<(Buffer, Vec<Rect>)>,
    /// Rectangles of the frame the compositor shows now.
    shown: Vec<Rect>,
    dirty: bool,
}

struct State {
    registry: RegistryState,
    outputs: OutputState,
    compositor: CompositorState,
    layer_shell: LayerShell,
    shm: Shm,
    pool: Option<SlotPool>,
    surf: Option<Surf>,
}

pub struct Backend {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
}

impl Backend {
    pub fn new() -> Result<Backend, String> {
        let conn = Connection::connect_to_env().map_err(|e| e.to_string())?;
        let (globals, mut queue) =
            registry_queue_init::<State>(&conn).map_err(|e| e.to_string())?;
        let qh = queue.handle();
        let compositor = CompositorState::bind(&globals, &qh).map_err(|_| "no wl_compositor")?;
        let layer_shell = LayerShell::bind(&globals, &qh).map_err(|_| {
            "the compositor has no wlr-layer-shell (GNOME does not offer it); \
             falling back to X11 needs XWayland"
        })?;
        let shm = Shm::bind(&globals, &qh).map_err(|_| "no wl_shm")?;
        let mut state = State {
            registry: RegistryState::new(&globals),
            outputs: OutputState::new(&globals, &qh),
            compositor,
            layer_shell,
            shm,
            pool: None,
            surf: None,
        };
        // Two roundtrips: the outputs are announced, then their details.
        queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
        queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
        if let Some((w, h)) = state
            .outputs
            .outputs()
            .filter_map(|o| state.outputs.info(&o).and_then(|i| i.logical_size))
            .next()
        {
            set_screen(w.max(0) as u32, h.max(0) as u32);
        }
        Ok(Backend { conn, queue, state })
    }

    pub fn run(mut self, rx: Receiver<Cmd>) {
        let mut lives: Vec<Live> = Vec::new();
        loop {
            // Wait for a command or the next frame deadline.
            match rx.recv_timeout(next_wake(&lives, Duration::from_millis(500))) {
                Ok(cmd) => {
                    if !apply(&mut lives, cmd, MAX_SPRITES) {
                        return;
                    }
                    while let Ok(cmd) = rx.try_recv() {
                        if !apply(&mut lives, cmd, MAX_SPRITES) {
                            return;
                        }
                    }
                    if let Some(s) = self.state.surf.as_mut() {
                        s.dirty = true;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            if self.pump().is_err() {
                return;
            }

            let now = Instant::now();
            let before = lives.len();
            lives.retain(|l| now < l.ends);
            let mut changed = lives.len() != before;
            for l in lives.iter_mut() {
                changed |= l.advance(now);
                changed |= l.fading(now);
            }
            ACTIVE.store(lives.len(), Ordering::Relaxed);

            let qh = self.queue.handle();
            if lives.is_empty() {
                // Nothing to show: drop the surface so it cannot get in the way.
                if self.state.surf.take().is_some() {
                    self.state.pool = None;
                    let _ = self.conn.flush();
                }
                continue;
            }
            if self.state.surf.as_ref().is_some_and(|s| s.closed) {
                self.state.surf = None;
                self.state.pool = None;
            }
            if self.state.surf.is_none() {
                self.create_surface(&qh);
                continue;
            }
            let surf = self.state.surf.as_mut().unwrap();
            if surf.configured && (changed || surf.dirty) {
                let pool = self.state.pool.get_or_insert_with(|| {
                    SlotPool::new((surf.w * surf.h * 4) as usize, &self.state.shm)
                        .expect("shm pool")
                });
                if draw(surf, pool, &lives, now) {
                    surf.dirty = false;
                }
                let _ = self.conn.flush();
            }
        }
    }

    /// Sends queued requests and handles whatever events have arrived, without blocking.
    fn pump(&mut self) -> Result<(), ()> {
        if let Err(e) = self.conn.flush() {
            if !matches!(e, WaylandError::Io(ref io) if io.kind() == std::io::ErrorKind::WouldBlock)
            {
                return Err(());
            }
        }
        if let Some(guard) = self.queue.prepare_read() {
            if let Err(e) = guard.read() {
                if !matches!(e, WaylandError::Io(ref io) if io.kind() == std::io::ErrorKind::WouldBlock)
                {
                    return Err(());
                }
            }
        }
        self.queue
            .dispatch_pending(&mut self.state)
            .map(|_| ())
            .map_err(|_| ())
    }

    fn create_surface(&mut self, qh: &QueueHandle<State>) {
        let surface = self.state.compositor.create_surface(qh);
        let layer = self.state.layer_shell.create_layer_surface(
            qh,
            surface,
            Layer::Overlay,
            Some("giflauncher-overlay"),
            None, // the compositor picks the output, usually the focused one
        );
        layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        layer.set_size(0, 0);
        layer.set_exclusive_zone(-1); // cover panels too, and push nothing aside
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        if let Ok(region) = Region::new(&self.state.compositor) {
            // An empty input region: every click goes to what is below.
            layer
                .wl_surface()
                .set_input_region(Some(region.wl_region()));
        }
        layer.commit();
        self.state.surf = Some(Surf {
            layer,
            configured: false,
            closed: false,
            w: 0,
            h: 0,
            buffers: Vec::new(),
            shown: Vec::new(),
            dirty: true,
        });
        let _ = self.conn.flush();
    }
}

/// Draws the sprites into a free buffer and commits it; false when every buffer is still in use.
fn draw(surf: &mut Surf, pool: &mut SlotPool, lives: &[Live], now: Instant) -> bool {
    let (w, h) = (surf.w, surf.h);
    let stride = w as i32 * 4;
    let mut index = None;
    for (i, (b, _)) in surf.buffers.iter().enumerate() {
        if b.canvas(pool).is_some() {
            index = Some(i);
            break;
        }
    }
    if index.is_none() && surf.buffers.len() < 3 {
        let Ok((buffer, canvas)) =
            pool.create_buffer(w as i32, h as i32, stride, wl_shm::Format::Argb8888)
        else {
            return false;
        };
        canvas.fill(0);
        surf.buffers.push((buffer, Vec::new()));
        index = Some(surf.buffers.len() - 1);
    }
    let Some(i) = index else { return false };

    let rects: Vec<Rect> = lives
        .iter()
        .map(|l| {
            let (x, y) = l.origin(w, h);
            Rect {
                x,
                y,
                w: l.s.w as i32,
                h: l.s.h as i32,
            }
        })
        .collect();
    let (buffer, previous) = &mut surf.buffers[i];
    let canvas = buffer.canvas(pool).unwrap();
    for r in previous.iter() {
        blit::clear(canvas, w, h, *r);
    }
    for (l, r) in lives.iter().zip(&rects) {
        let a = (l.alpha(now) * 255.0).round() as u32;
        blit::over(canvas, w, h, l.pixels(), l.s.w, l.s.h, r.x, r.y, a);
    }
    let surface = surf.layer.wl_surface();
    for r in surf.shown.iter().chain(&rects) {
        if let Some(r) = r.clip(w, h) {
            surface.damage_buffer(r.x, r.y, r.w, r.h);
        }
    }
    if buffer.attach_to(surface).is_err() {
        return false;
    }
    surf.layer.commit();
    *previous = rects.clone();
    surf.shown = rects;
    true
}

impl LayerShellHandler for State {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        if let Some(s) = self.surf.as_mut() {
            s.closed = true;
        }
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        let Some(s) = self.surf.as_mut() else { return };
        let (w, h) = configure.new_size;
        if w == 0 || h == 0 {
            return;
        }
        if (w, h) != (s.w, s.h) {
            s.buffers.clear();
            s.shown.clear();
            self.pool = None;
        }
        s.w = w;
        s.h = h;
        s.configured = true;
        s.dirty = true;
        set_screen(w, h);
    }
}

impl CompositorHandler for State {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: i32,
    ) {
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for State {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl ShmHandler for State {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for State {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState];
}

delegate_compositor!(State);
delegate_output!(State);
delegate_shm!(State);
delegate_layer!(State);
delegate_registry!(State);
