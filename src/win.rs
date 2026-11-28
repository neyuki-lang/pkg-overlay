//! Windows: one layered popup window per sprite.
//!
//! - `WS_EX_LAYERED` + `UpdateLayeredWindow` with a 32-bit premultiplied DIB:
//!   per-pixel alpha, no DWM tricks. The frames are already premultiplied
//!   BGRA, the exact layout the DIB wants; fades use the window's constant
//!   alpha, so frames are never re-blended.
//! - `WS_EX_TRANSPARENT`: clicks fall through to what is underneath.
//! - `WS_EX_TOPMOST`, re-asserted periodically: above other windows,
//!   borderless-fullscreen games included (exclusive fullscreen cannot be
//!   drawn over by any window).
//! - `WS_EX_NOACTIVATE` + `WS_EX_TOOLWINDOW`: never focused, not in the
//!   taskbar or Alt+Tab.

use crate::{ACTIVE, Cmd, Live, MAX_SPRITES, apply, next_wake, set_screen};
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub struct Backend {
    class: Vec<u16>,
    title: Vec<u16>,
    hinst: HINSTANCE,
    /// Primary monitor in physical pixels: x, y, width, height.
    monitor: (i32, i32, u32, u32),
}

struct Win {
    hwnd: HWND,
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    x: i32,
    y: i32,
    frame_drawn: Option<usize>,
    alpha_drawn: u32,
    shown: bool,
}

impl Drop for Win {
    fn drop(&mut self) {
        unsafe {
            DestroyWindow(self.hwnd);
            SelectObject(self.dc, self.old);
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
        }
    }
}

impl Backend {
    pub fn new() -> Result<Backend, String> {
        unsafe {
            // Physical pixels everywhere, so a sprite is not blurred by DPI virtualization.
            // Fails harmlessly before Windows 10 1703.
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

            let hinst = GetModuleHandleW(null());
            let class = wide("giflauncher-overlay");
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(DefWindowProcW),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinst,
                hIcon: null_mut(),
                hCursor: null_mut(),
                hbrBackground: null_mut(),
                lpszMenuName: null(),
                lpszClassName: class.as_ptr(),
                hIconSm: null_mut(),
            };
            if RegisterClassExW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return Err(format!("RegisterClassExW failed ({})", GetLastError()));
            }

            let mon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = size_of::<MONITORINFO>() as u32;
            let monitor = if GetMonitorInfoW(mon, &mut info) != 0 {
                let r = info.rcMonitor;
                (
                    r.left,
                    r.top,
                    (r.right - r.left) as u32,
                    (r.bottom - r.top) as u32,
                )
            } else {
                (
                    0,
                    0,
                    GetSystemMetrics(SM_CXSCREEN) as u32,
                    GetSystemMetrics(SM_CYSCREEN) as u32,
                )
            };
            set_screen(monitor.2, monitor.3);
            Ok(Backend {
                class,
                title: wide("GifLauncher overlay"),
                hinst,
                monitor,
            })
        }
    }

    pub fn run(self, rx: Receiver<Cmd>) {
        let mut lives: Vec<Live> = Vec::new();
        let mut wins: HashMap<u64, Win> = HashMap::new();
        let mut last_raise = Instant::now();
        'outer: loop {
            // Short waits while sprites are up so the message queue keeps moving.
            let wait = next_wake(&lives, Duration::from_millis(100)).min(Duration::from_millis(50));
            match rx.recv_timeout(wait) {
                Ok(cmd) => {
                    if !apply(&mut lives, cmd, MAX_SPRITES) {
                        break;
                    }
                    while let Ok(cmd) = rx.try_recv() {
                        if !apply(&mut lives, cmd, MAX_SPRITES) {
                            break 'outer;
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            pump();

            let now = Instant::now();
            lives.retain(|l| now < l.ends);
            wins.retain(|id, _| lives.iter().any(|l| l.s.id == *id));

            let raise = now.duration_since(last_raise) > Duration::from_millis(500);
            for l in lives.iter_mut() {
                l.advance(now);
                if !wins.contains_key(&l.s.id) {
                    match self.create(l) {
                        Ok(w) => {
                            wins.insert(l.s.id, w);
                        }
                        Err(_) => continue,
                    }
                }
                let win = wins.get_mut(&l.s.id).unwrap();
                let alpha = (l.alpha(now) * 255.0).round() as u32;
                if win.frame_drawn != Some(l.frame) || win.alpha_drawn != alpha {
                    self.paint(win, l, alpha);
                }
                if raise {
                    unsafe {
                        SetWindowPos(
                            win.hwnd,
                            HWND_TOPMOST,
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                        );
                    }
                }
            }
            if raise {
                last_raise = now;
            }
            ACTIVE.store(lives.len(), Ordering::Relaxed);
        }
        drop(wins);
        pump();
    }

    fn create(&self, l: &Live) -> Result<Win, String> {
        let (mx, my, mw, mh) = self.monitor;
        let (ox, oy) = l.origin(mw, mh);
        let (x, y) = (mx + ox, my + oy);
        let (w, h) = (l.s.w as i32, l.s.h as i32);
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE,
                self.class.as_ptr(),
                self.title.as_ptr(),
                WS_POPUP,
                x,
                y,
                w,
                h,
                null_mut(),
                null_mut(),
                self.hinst,
                null(),
            );
            if hwnd.is_null() {
                return Err(format!("CreateWindowExW failed ({})", GetLastError()));
            }
            let screen = GetDC(null_mut());
            let dc = CreateCompatibleDC(screen);
            ReleaseDC(null_mut(), screen);
            let mut bmi: BITMAPINFO = std::mem::zeroed();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down rows, like the frames
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            };
            let mut bits: *mut c_void = null_mut();
            let bitmap = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bitmap.is_null() || bits.is_null() {
                DeleteDC(dc);
                DestroyWindow(hwnd);
                return Err("CreateDIBSection failed".into());
            }
            let old = SelectObject(dc, bitmap);
            Ok(Win {
                hwnd,
                dc,
                bitmap,
                old,
                bits: bits as *mut u8,
                x,
                y,
                frame_drawn: None,
                alpha_drawn: 0,
                shown: false,
            })
        }
    }

    fn paint(&self, win: &mut Win, l: &Live, alpha: u32) {
        let (w, h) = (l.s.w as i32, l.s.h as i32);
        unsafe {
            if win.frame_drawn != Some(l.frame) {
                let px = l.pixels();
                std::ptr::copy_nonoverlapping(px.as_ptr(), win.bits, px.len());
                GdiFlush();
            }
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: alpha.min(255) as u8,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let pos = POINT { x: win.x, y: win.y };
            let size = SIZE { cx: w, cy: h };
            let src = POINT { x: 0, y: 0 };
            UpdateLayeredWindow(
                win.hwnd,
                null_mut(),
                &pos,
                &size,
                win.dc,
                &src,
                0,
                &blend,
                ULW_ALPHA,
            );
            if !win.shown {
                ShowWindow(win.hwnd, SW_SHOWNOACTIVATE);
                win.shown = true;
            }
        }
        win.frame_drawn = Some(l.frame);
        win.alpha_drawn = alpha;
    }
}

/// Handles whatever window messages are queued for this thread.
fn pump() {
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
