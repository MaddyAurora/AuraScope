//! Removes the native title bar but leaves Windows in charge of the window, so snapping, edge
//! resizing, shake, the system menu and the Windows 11 snap layouts keep working.
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering::Relaxed};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, ScreenToClient, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows_sys::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// Sizes shared with `ui/app.slint`, in unscaled pixels.
pub const BAR: i32 = 48;
pub const BUTTON: i32 = 46;
const EDGE: i32 = 6;

/// The left and right edge of the search box, and the right edge of the name, in real pixels.
static CONTROLS: [AtomicI32; 3] = [const { AtomicI32::new(0) }; 3];
static HOT: AtomicBool = AtomicBool::new(false);

pub fn set_controls(edges: [i32; 3]) {
    CONTROLS.iter().zip(edges).for_each(|(c, e)| c.store(e, Relaxed));
}

/// What part of the window a point is, as Windows names them.
fn part(x: i32, y: i32, width: i32, dpi: i32, maximized: bool, search: (i32, i32)) -> u32 {
    let px = |v: i32| v * dpi / 96;
    if y >= px(BAR) {
        return HTCLIENT;
    }
    if !maximized && y < px(EDGE) {
        return if x < px(EDGE) { HTTOPLEFT } else if x >= width - px(EDGE) { HTTOPRIGHT } else { HTTOP };
    }
    let from_right = width - x;
    if from_right <= px(BUTTON) * 3 {
        // Only the maximize button is handed to Windows, which is what opens the snap layouts.
        return if from_right > px(BUTTON) && from_right <= px(BUTTON) * 2 { HTMAXBUTTON } else { HTCLIENT };
    }
    if (search.0..search.1).contains(&x) { HTCLIENT } else { HTCAPTION }
}

/// The edge or corner of a window without a frame that a point is on.
fn edge(x: i32, y: i32, width: i32, height: i32, dpi: i32) -> Option<u32> {
    let (near, corner) = (EDGE * dpi / 96, 2 * EDGE * dpi / 96);
    if x >= near && x < width - near && y >= near && y < height - near {
        return None;
    }
    // Corners reach further along the edge, so they are easy to grab.
    let (left, right, top, bottom) = (x < corner, x >= width - corner, y < corner, y >= height - corner);
    Some(match (left, right, top, bottom) {
        (true, _, true, _) => HTTOPLEFT,
        (_, true, true, _) => HTTOPRIGHT,
        (true, _, _, true) => HTBOTTOMLEFT,
        (_, true, _, true) => HTBOTTOMRIGHT,
        (true, ..) => HTLEFT,
        (_, true, ..) => HTRIGHT,
        (_, _, true, _) => HTTOP,
        _ => HTBOTTOM,
    })
}

/// The top and bottom of the screen a window is on, without the taskbar.
pub fn screen(hwnd: isize) -> (i32, i32) {
    unsafe {
        let mut m: MONITORINFO = std::mem::zeroed();
        m.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        GetMonitorInfoW(MonitorFromWindow(hwnd as _, MONITOR_DEFAULTTONEAREST), &mut m);
        (m.rcWork.top, m.rcWork.bottom)
    }
}

/// Lets Windows resize the compact window by its edges and corners.
pub fn add_edges(hwnd: isize) {
    unsafe { SetWindowSubclass(hwnd as _, Some(edge_proc), 2, 0) };
}

unsafe extern "system" fn edge_proc(h: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
    match msg {
        WM_NCHITTEST if IsZoomed(h) == 0 => {
            let mut p = POINT { x: l as i16 as i32, y: (l >> 16) as i16 as i32 };
            ScreenToClient(h, &mut p);
            let mut r: RECT = std::mem::zeroed();
            GetClientRect(h, &mut r);
            if let Some(e) = edge(p.x, p.y, r.right, r.bottom, GetDpiForWindow(h) as i32) {
                return e as LRESULT;
            }
        }
        WM_NCDESTROY => {
            RemoveWindowSubclass(h, Some(edge_proc), 2);
        }
        _ => {}
    }
    DefSubclassProc(h, msg, w, l)
}

/// What a double-click on the app's name does.
static NAME_PRESSED: OnceLock<fn()> = OnceLock::new();
/// What a click anywhere but in the search box or on the buttons beside it does as well.
static CLICKED_AWAY: OnceLock<fn()> = OnceLock::new();

/// Called on the interface thread. `changed` gets (maximized, pointer is on the maximize button).
pub fn take_over(hwnd: isize, changed: fn(bool, bool), name_pressed: fn(), clicked_away: fn()) {
    let _ = CLICKED_AWAY.set(clicked_away);
    let _ = NAME_PRESSED.set(name_pressed);
    unsafe {
        SetWindowSubclass(hwnd as _, Some(proc), 1, changed as usize);
        SetWindowPos(hwnd as _, std::ptr::null_mut(), 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        changed(IsZoomed(hwnd as _) != 0, false);
    }
}

unsafe extern "system" fn proc(h: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, data: usize) -> LRESULT {
    let changed: fn(bool, bool) = std::mem::transmute(data);
    let hot = |on: bool| {
        if HOT.swap(on, Relaxed) != on {
            changed(IsZoomed(h) != 0, on);
        }
    };
    let below_bar = || (l >> 16) as i16 as i32 >= BAR * GetDpiForWindow(h) as i32 / 96;
    if (msg == WM_LBUTTONDOWN && below_bar()) || (msg == WM_NCLBUTTONDOWN && w == HTCAPTION as usize) {
        if let Some(f) = CLICKED_AWAY.get() {
            f();
        }
    }
    match msg {
        WM_NCCALCSIZE if w != 0 => {
            let r = &mut (*(l as *mut NCCALCSIZE_PARAMS)).rgrc[0];
            let top = r.top;
            let out = DefSubclassProc(h, msg, w, l);
            // Keep the invisible resize borders at the sides, and give the title bar to the app.
            // A maximized window hangs over the screen edge by its frame, so that part stays out.
            let r = &mut (*(l as *mut NCCALCSIZE_PARAMS)).rgrc[0];
            let dpi = GetDpiForWindow(h);
            let over = if IsZoomed(h) != 0 { GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi) } else { 0 };
            r.top = top + over;
            out
        }
        WM_NCHITTEST => {
            let out = DefSubclassProc(h, msg, w, l);
            if out != HTCLIENT as LRESULT {
                return out;
            }
            let mut p = POINT { x: l as i16 as i32, y: (l >> 16) as i16 as i32 };
            ScreenToClient(h, &mut p);
            let mut r: RECT = std::mem::zeroed();
            GetClientRect(h, &mut r);
            let c = (CONTROLS[0].load(Relaxed), CONTROLS[1].load(Relaxed));
            part(p.x, p.y, r.right, GetDpiForWindow(h) as i32, IsZoomed(h) != 0, c) as LRESULT
        }
        WM_NCMOUSEMOVE => {
            hot(w == HTMAXBUTTON as usize);
            let mut t = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE | TME_NONCLIENT, hwndTrack: h, dwHoverTime: 0 };
            TrackMouseEvent(&mut t);
            DefSubclassProc(h, msg, w, l)
        }
        WM_NCMOUSELEAVE | WM_MOUSEMOVE => {
            hot(false);
            DefSubclassProc(h, msg, w, l)
        }
        // Left to Windows, these would draw an old-style button on top of ours.
        WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK if w == HTMAXBUTTON as usize => 0,
        WM_NCLBUTTONDBLCLK if w == HTCAPTION as usize && {
            let mut p = POINT { x: l as i16 as i32, y: (l >> 16) as i16 as i32 };
            ScreenToClient(h, &mut p);
            p.x < CONTROLS[2].load(Relaxed)
        } =>
        {
            if let Some(f) = NAME_PRESSED.get() {
                f();
            }
            0
        }
        WM_NCLBUTTONUP if w == HTMAXBUTTON as usize => {
            ShowWindow(h, if IsZoomed(h) != 0 { SW_RESTORE } else { SW_MAXIMIZE });
            0
        }
        WM_SIZE => {
            changed(w == SIZE_MAXIMIZED as usize, HOT.load(Relaxed));
            DefSubclassProc(h, msg, w, l)
        }
        WM_NCDESTROY => {
            RemoveWindowSubclass(h, Some(proc), 1);
            DefSubclassProc(h, msg, w, l)
        }
        _ => DefSubclassProc(h, msg, w, l),
    }
}

pub fn minimize(hwnd: isize) {
    unsafe { ShowWindow(hwnd as _, SW_MINIMIZE) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_bar_parts() {
        let c = (200, 620);
        let at = |x, y, max| part(x, y, 1200, 96, max, c);
        assert_eq!(at(400, 24, false), HTCLIENT, "search box");
        assert_eq!(at(100, 24, false), HTCAPTION, "logo");
        assert_eq!(at(900, 24, false), HTCAPTION, "empty bar");
        assert_eq!(at(1130, 24, false), HTMAXBUTTON);
        assert_eq!(at(1080, 24, false), HTCLIENT, "minimize");
        assert_eq!(at(1180, 24, false), HTCLIENT, "close");
        assert_eq!(at(900, 2, false), HTTOP);
        assert_eq!(at(900, 2, true), HTCAPTION, "a maximized window drags from its very top");
        assert_eq!(at(1199, 2, false), HTTOPRIGHT);
        assert_eq!(at(900, 60, false), HTCLIENT);
        assert_eq!(part(1130 * 2, 48, 2400, 192, false, c), HTMAXBUTTON, "scaled to 200%");
    }

    #[test]
    fn compact_edges() {
        let at = |x, y| edge(x, y, 288, 311, 96);
        assert_eq!([at(0, 0), at(287, 0), at(0, 310), at(287, 310)], [Some(HTTOPLEFT), Some(HTTOPRIGHT), Some(HTBOTTOMLEFT), Some(HTBOTTOMRIGHT)]);
        assert_eq!([at(0, 150), at(287, 150), at(140, 0), at(140, 310)], [Some(HTLEFT), Some(HTRIGHT), Some(HTTOP), Some(HTBOTTOM)]);
        assert_eq!([at(140, 150), at(20, 20)], [None, None]);
    }
}
