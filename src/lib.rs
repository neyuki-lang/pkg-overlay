//! @janis/overlay: animated images drawn over everything else on screen,
//! never taking input or focus.
//!
//! A background thread owns the display connection (a wlr-layer-shell
//! surface on Wayland, override-redirect windows on X11). `show` only checks
//! the image's header on the script thread; a decode thread decodes and
//! scales it and hands the finished sprite to the overlay thread, which only
//! blends frames and presents them. Decoding a big GIF takes up to seconds,
//! and doing it on the script thread froze the caller's UI meanwhile.

use neyuki_ext::{Module, Table, Value, args};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

pub mod blit;
pub mod decode;
#[cfg(target_os = "linux")]
mod wayland;
#[cfg(windows)]
mod win;
#[cfg(target_os = "linux")]
mod x11;

/// One decoded frame: premultiplied BGRA (little-endian ARGB8888), `w * h * 4` bytes.
pub struct Frame {
    pub data: Vec<u8>,
    pub delay: Duration,
}

pub struct Sprite {
    pub id: u64,
    pub w: u32,
    pub h: u32,
    pub frames: Vec<Frame>,
    /// Center of the sprite as a fraction of the screen (0..1).
    pub cx: f64,
    pub cy: f64,
    pub duration: Duration,
    pub fade: Duration,
    pub opacity: f64,
}

pub enum Cmd {
    Show(Sprite),
    Remove(u64),
    Clear,
    Stop,
}

/// A sprite on screen with its playback state.
pub struct Live {
    pub s: Sprite,
    pub frame: usize,
    pub next: Instant,
    pub born: Instant,
    pub ends: Instant,
}

const FADE_IN: f64 = 0.12;

impl Live {
    pub fn new(s: Sprite) -> Live {
        let now = Instant::now();
        Live {
            next: now + s.frames[0].delay,
            ends: now + s.duration,
            born: now,
            frame: 0,
            s,
        }
    }

    /// Opacity right now, fades included, from 0 to 1.
    pub fn alpha(&self, now: Instant) -> f64 {
        let mut a = self.s.opacity;
        let since = now.saturating_duration_since(self.born).as_secs_f64();
        a *= (since / FADE_IN).min(1.0);
        let fade = self.s.fade.as_secs_f64();
        if fade > 0.0 {
            let left = self.ends.saturating_duration_since(now).as_secs_f64();
            a *= (left / fade).min(1.0);
        }
        a.clamp(0.0, 1.0)
    }

    pub fn fading(&self, now: Instant) -> bool {
        let since = now.saturating_duration_since(self.born).as_secs_f64();
        let left = self.ends.saturating_duration_since(now);
        since < FADE_IN || left < self.s.fade
    }

    /// Steps the animation; true when the frame shown changed.
    pub fn advance(&mut self, now: Instant) -> bool {
        let n = self.s.frames.len();
        if n <= 1 {
            return false;
        }
        let mut changed = false;
        let mut steps = 0;
        while now >= self.next {
            self.frame = (self.frame + 1) % n;
            self.next += self.s.frames[self.frame].delay;
            changed = true;
            steps += 1;
            if steps > n {
                // Fell far behind (the thread was busy): resync instead of spinning.
                self.next = now + self.s.frames[self.frame].delay;
                break;
            }
        }
        changed
    }

    /// When this sprite next needs a redraw or removal.
    pub fn deadline(&self, now: Instant) -> Instant {
        if self.fading(now) {
            return now + Duration::from_millis(16);
        }
        let fade_start = self.ends.checked_sub(self.s.fade).unwrap_or(self.ends);
        let mut d = self.ends.min(fade_start.max(now));
        if self.s.frames.len() > 1 {
            d = d.min(self.next);
        }
        d
    }

    pub fn pixels(&self) -> &[u8] {
        &self.s.frames[self.frame].data
    }

    /// Top-left corner on a `sw` x `sh` screen, kept on screen where it fits.
    pub fn origin(&self, sw: u32, sh: u32) -> (i32, i32) {
        let place = |c: f64, size: u32, screen: u32| -> i32 {
            let x = (c * screen as f64 - size as f64 / 2.0).round() as i32;
            let max = screen as i32 - size as i32;
            if max <= 0 { 0 } else { x.clamp(0, max) }
        };
        (
            place(self.s.cx, self.s.w, sw),
            place(self.s.cy, self.s.h, sh),
        )
    }
}

/// Earliest deadline among `lives`, or `idle` from now when there are none.
pub fn next_wake(lives: &[Live], idle: Duration) -> Duration {
    let now = Instant::now();
    let soonest = lives.iter().map(|l| l.deadline(now)).min();
    match soonest {
        Some(t) => t
            .saturating_duration_since(now)
            .clamp(Duration::from_millis(1), Duration::from_millis(50)),
        None => idle,
    }
}

/// Applies a command to the sprite list; false on `Stop`.
pub fn apply(lives: &mut Vec<Live>, cmd: Cmd, max: usize) -> bool {
    match cmd {
        Cmd::Show(s) => {
            if lives.len() >= max {
                lives.remove(0);
            }
            lives.push(Live::new(s));
        }
        Cmd::Remove(id) => lives.retain(|l| l.s.id != id),
        Cmd::Clear => lives.clear(),
        Cmd::Stop => return false,
    }
    true
}

pub const MAX_SPRITES: usize = 12;

// ---- shared state between the script thread and the overlay thread ----

/// What the script thread queues for the decode thread. Everything goes
/// through that one queue, so commands keep their order: an image shown
/// before another stays below it, and a `remove` or `clear` sent after a
/// `show` still applies to it.
enum Job {
    Show(ShowReq),
    Cmd(Cmd),
}

/// A `show` call whose image is not decoded yet.
struct ShowReq {
    id: u64,
    bytes: Vec<u8>,
    width: f64,
    max_height: f64,
    duration: Option<f64>,
    fade: Option<f64>,
    x: Option<f64>,
    y: Option<f64>,
    opacity: f64,
    /// `CLEARS` when it was queued: a `clear` drops the shows queued before it.
    clears: u64,
}

struct Running {
    tx: mpsc::Sender<Job>,
    backend: String,
}

static RUNNING: Mutex<Option<Running>> = Mutex::new(None);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
/// How many times `clear` was called.
static CLEARS: AtomicU64 = AtomicU64::new(0);
pub static ACTIVE: AtomicUsize = AtomicUsize::new(0);
/// Logical size of the screen sprites are placed on, (0, 0) while unknown.
pub static SCREEN: Mutex<(u32, u32)> = Mutex::new((0, 0));

pub fn set_screen(w: u32, h: u32) {
    if w > 0 && h > 0 {
        *SCREEN.lock().unwrap() = (w, h);
    }
}

fn screen() -> (u32, u32) {
    let s = *SCREEN.lock().unwrap();
    if s.0 == 0 { (1920, 1080) } else { s }
}

fn start_backend(want: &str) -> Result<String, String> {
    let mut running = RUNNING.lock().unwrap();
    if let Some(r) = running.as_ref() {
        return Ok(r.backend.clone());
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = want;
        return Err("overlays are only implemented for Linux and Windows so far".into());
    }
    #[cfg(any(target_os = "linux", windows))]
    {
        let (tx, rx) = mpsc::channel::<Cmd>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<String, String>>();
        let want = want.to_string();
        std::thread::Builder::new()
            .name("overlay".into())
            .spawn(move || run_thread(&want, rx, ready_tx))
            .map_err(|e| e.to_string())?;
        let backend = ready_rx
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| "overlay backend did not start".to_string())??;
        let (jobs_tx, jobs_rx) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("overlay-decode".into())
            .spawn(move || decode_thread(jobs_rx, tx))
            .map_err(|e| e.to_string())?;
        *running = Some(Running {
            tx: jobs_tx,
            backend: backend.clone(),
        });
        Ok(backend)
    }
}

#[cfg(windows)]
fn run_thread(want: &str, rx: mpsc::Receiver<Cmd>, ready: mpsc::Sender<Result<String, String>>) {
    if want != "auto" && want != "windows" {
        let _ = ready.send(Err(format!(
            "backend {want:?} is not available on Windows (use \"auto\")"
        )));
        return;
    }
    match win::Backend::new() {
        Ok(b) => {
            let _ = ready.send(Ok("windows-layered".into()));
            b.run(rx);
            stopped();
        }
        Err(e) => {
            let _ = ready.send(Err(format!("windows: {e}")));
        }
    }
}

#[cfg(target_os = "linux")]
fn run_thread(want: &str, rx: mpsc::Receiver<Cmd>, ready: mpsc::Sender<Result<String, String>>) {
    let mut errors = Vec::new();
    let on_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    if want == "wayland" || (want == "auto" && on_wayland) {
        match wayland::Backend::new() {
            Ok(b) => {
                let _ = ready.send(Ok("wayland-layer-shell".into()));
                b.run(rx);
                return stopped();
            }
            Err(e) => errors.push(format!("wayland: {e}")),
        }
    }
    if want == "x11" || want == "auto" {
        match x11::Backend::new() {
            Ok(b) => {
                let _ = ready.send(Ok(b.name().into()));
                b.run(rx);
                return stopped();
            }
            Err(e) => errors.push(format!("x11: {e}")),
        }
    }
    if errors.is_empty() {
        errors.push(format!(
            "unknown backend {want:?} (use \"auto\", \"wayland\" or \"x11\")"
        ));
    }
    let _ = ready.send(Err(errors.join("; ")));
}

fn stopped() {
    ACTIVE.store(0, Ordering::Relaxed);
    *RUNNING.lock().unwrap() = None;
}

fn send(job: Job) -> Result<(), String> {
    let running = RUNNING.lock().unwrap();
    let r = running
        .as_ref()
        .ok_or("overlay is not started; call overlay.start() first")?;
    r.tx.send(job)
        .map_err(|_| "overlay thread has stopped".to_string())
}

/// Decodes queued images in order and passes them, and every other command,
/// on to the overlay thread. Ends with the overlay thread or on `Stop`.
fn decode_thread(rx: mpsc::Receiver<Job>, tx: mpsc::Sender<Cmd>) {
    while let Ok(job) = rx.recv() {
        let cmd = match job {
            Job::Cmd(cmd) => cmd,
            Job::Show(req) => {
                if req.clears != CLEARS.load(Ordering::Relaxed) {
                    continue;
                }
                match prepare(req) {
                    Ok(sprite) => Cmd::Show(sprite),
                    Err(e) => {
                        eprintln!("@janis/overlay: {e}");
                        continue;
                    }
                }
            }
        };
        let stop = matches!(cmd, Cmd::Stop);
        if tx.send(cmd).is_err() || stop {
            return;
        }
    }
}

/// Decodes and scales a queued image into a sprite (on the decode thread).
fn prepare(req: ShowReq) -> Result<Sprite, String> {
    let (sw, sh) = screen();
    let max_w = (sw as f64 * req.width).round().max(8.0) as u32;
    let max_h = (sh as f64 * req.max_height) as u32;
    let decoded = decode::decode(&req.bytes, max_w, max_h.max(8))?;

    let loop_time: Duration = decoded.frames.iter().map(|f| f.delay).sum();
    let default_secs = if decoded.frames.len() > 1 {
        // Whole loops, at least ~4 seconds of them.
        let one = loop_time.as_secs_f64().max(0.05);
        (one * (4.0 / one).ceil()).min(15.0)
    } else {
        5.0
    };
    let duration = req.duration.unwrap_or(default_secs).clamp(0.2, 86_400.0);
    let fade = req.fade.unwrap_or(0.35).clamp(0.0, duration / 2.0);

    // Without x/y: a random spot that keeps the whole sprite on screen.
    let rand_axis = |size: u32, screen: u32| {
        let half = (size as f64 / 2.0) / screen as f64;
        if half >= 0.5 {
            0.5
        } else {
            half + random_unit() * (1.0 - 2.0 * half)
        }
    };
    let cx = req.x.unwrap_or_else(|| rand_axis(decoded.w, sw));
    let cy = req.y.unwrap_or_else(|| rand_axis(decoded.h, sh));

    Ok(Sprite {
        id: req.id,
        w: decoded.w,
        h: decoded.h,
        frames: decoded.frames,
        cx: cx.clamp(0.0, 1.0),
        cy: cy.clamp(0.0, 1.0),
        duration: Duration::from_secs_f64(duration),
        fade: Duration::from_secs_f64(fade),
        opacity: req.opacity,
    })
}

// ---- script-facing functions ----

fn field_f64(t: &Option<Table>, key: &str) -> Result<Option<f64>, String> {
    let Some(t) = t else { return Ok(None) };
    match t.get(key)? {
        Value::Nil => Ok(None),
        v => v
            .as_f64()
            .map(Some)
            .ok_or_else(|| format!("{key} must be a number")),
    }
}

fn random_unit() -> f64 {
    // xorshift seeded from the clock: plenty for picking a spot on screen.
    static STATE: AtomicU64 = AtomicU64::new(0);
    let mut x = STATE.load(Ordering::Relaxed);
    if x == 0 {
        x = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9e3779b97f4a7c15)
            | 1;
    }
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    STATE.store(x, Ordering::Relaxed);
    (x >> 11) as f64 / (1u64 << 53) as f64
}

fn bytes_arg(a: &[Value], index: usize, name: &str) -> Result<Vec<u8>, String> {
    match a.get(index) {
        Some(Value::Buffer(b)) => b.to_vec(),
        Some(Value::String(s)) => Ok(s.as_bytes().to_vec()),
        None | Some(Value::Nil) => Err(format!("{name} must be provided")),
        Some(other) => Err(format!(
            "{name} must be a buffer or string, got {}",
            other.type_name()
        )),
    }
}

/// overlay.show(data, options?) -> id
///
/// Reads the image's header (bad data raises here) and queues the decoding,
/// so it returns at once; the image appears when it is decoded.
fn show(a: &[Value]) -> Result<i64, String> {
    let bytes = bytes_arg(a, 0, "data")?;
    let opts = args::opt_table_arg(a, 1, "options")?;
    decode::probe(&bytes)?;
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    send(Job::Show(ShowReq {
        id,
        bytes,
        width: field_f64(&opts, "width")?.unwrap_or(0.3).clamp(0.02, 10.0),
        max_height: field_f64(&opts, "maxHeight")?.unwrap_or(0.9).clamp(0.02, 10.0),
        duration: field_f64(&opts, "duration")?,
        fade: field_f64(&opts, "fade")?,
        x: field_f64(&opts, "x")?,
        y: field_f64(&opts, "y")?,
        opacity: field_f64(&opts, "opacity")?.unwrap_or(1.0).clamp(0.0, 1.0),
        clears: CLEARS.load(Ordering::Relaxed),
    }))?;
    Ok(id as i64)
}

/// overlay.probe(data) -> width, height, frames: decodes without showing.
fn probe(a: &[Value]) -> Result<(i64, i64, i64), String> {
    let bytes = bytes_arg(a, 0, "data")?;
    let (w, h, n) = decode::probe(&bytes)?;
    Ok((w as i64, h as i64, n as i64))
}

fn init(m: &mut Module) -> Result<(), String> {
    m.function("start", |a| {
        let want = args::opt_str_arg(a, 0, "backend")?.unwrap_or("auto");
        start_backend(want)
    })?;
    m.function("backend", |_| {
        Ok(RUNNING.lock().unwrap().as_ref().map(|r| r.backend.clone()))
    })?;
    m.function("show", show)?;
    m.function("probe", probe)?;
    m.function("remove", |a| {
        send(Job::Cmd(Cmd::Remove(args::int_arg(a, 0, "id")? as u64)))
    })?;
    m.function("clear", |_| {
        if RUNNING.lock().unwrap().is_some() {
            CLEARS.fetch_add(1, Ordering::Relaxed);
            send(Job::Cmd(Cmd::Clear))
        } else {
            Ok(())
        }
    })?;
    m.function("count", |_| Ok(ACTIVE.load(Ordering::Relaxed) as i64))?;
    m.function("screen", |_| {
        let (w, h) = *SCREEN.lock().unwrap();
        Ok((w as i64, h as i64))
    })?;
    m.function("stop", |_| {
        let r = RUNNING.lock().unwrap().take();
        if let Some(r) = r {
            let _ = r.tx.send(Job::Cmd(Cmd::Stop));
        }
        Ok(())
    })?;
    Ok(())
}

neyuki_ext::export!(init);
