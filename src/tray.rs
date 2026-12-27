//! The icon next to the clock: two small meters, processor and graphics, with a menu. The frame
//! around them warns of a busy drive. Its hidden window is also
//! how a second start of AuraScope finds the first one.
use std::cell::RefCell;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::sys::wide;

const CLASS: &str = "AuraScope tray";
/// Missing from windows-sys: Enter or Space on the icon.
const NIN_KEYSELECT: u32 = NIN_SELECT + 1;
const ICON: u32 = WM_APP + 1;
/// Sent by a second start: which page to show, plus one, or nothing.
const OPEN: u32 = WM_APP + 2;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Event {
    /// Show the window, at a page if one is given.
    Open(Option<i32>),
    /// The menu item with this number.
    Menu(u32),
    Quit,
}

pub struct Entry {
    pub id: u32,
    pub label: &'static str,
    pub checked: bool,
}

/// The colour of the frame: how fast the busiest drive is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Frame {
    /// Purple.
    Calm,
    /// Yellow.
    Busy,
    /// Red.
    Heavy,
}

/// A line between menu items.
pub const LINE: Entry = Entry { id: 0, label: "", checked: false };

struct Tray {
    hwnd: HWND,
    icon: HICON,
    /// What the icon and the text show now.
    fill: [i32; 2],
    frame: Frame,
    tip: String,
    shown: bool,
    taskbar_made: u32,
    on: fn(Event),
    menu: fn() -> Vec<Entry>,
}

thread_local!(static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) });

/// Another AuraScope of this user that still answers.
pub fn other() -> Option<isize> {
    let h = unsafe { FindWindowW(wide(CLASS).as_ptr(), null()) };
    (!h.is_null() && unsafe { IsHungAppWindow(h) } == 0).then_some(h as isize)
}

/// Asks the other AuraScope to come forward.
pub fn call(other: isize, page: Option<i32>) {
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(other as _, &mut pid);
        AllowSetForegroundWindow(pid);
        PostMessageW(other as _, OPEN, page.map_or(0, |p| p as usize + 1), 0);
    }
}

/// Runs on the interface thread, whose message loop also serves this window.
pub fn start(on: fn(Event), menu: fn() -> Vec<Entry>) {
    unsafe {
        dark_menus();
        let class = wide(CLASS);
        let module = GetModuleHandleW(null());
        let c = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: module, lpszClassName: class.as_ptr(), ..std::mem::zeroed() };
        RegisterClassW(&c);
        // Not a message-only window, since those are not told when the taskbar restarts.
        let hwnd = CreateWindowExW(WS_EX_TOOLWINDOW, class.as_ptr(), class.as_ptr(), WS_POPUP, 0, 0, 0, 0, null_mut(), null_mut(), module, null());
        if hwnd.is_null() {
            return;
        }
        let taskbar_made = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
        // Lets these through when AuraScope runs as administrator and the sender does not.
        for m in [OPEN, taskbar_made] {
            ChangeWindowMessageFilterEx(hwnd, m, MSGFLT_ALLOW, null_mut());
        }
        TRAY.set(Some(Tray { hwnd, icon: null_mut(), fill: [-1; 2], frame: Frame::Calm, tip: "AuraScope".into(), shown: false, taskbar_made, on, menu }));
        update([0.0; 2], Frame::Calm, "AuraScope");
    }
}

pub fn stop() {
    if let Some(t) = TRAY.take() {
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &data(&t));
            DestroyWindow(t.hwnd);
            DestroyIcon(t.icon);
        }
    }
}

/// Whether the icon is there, so that the window may hide behind it.
pub fn shown() -> bool {
    TRAY.with_borrow(|t| t.as_ref().is_some_and(|t| t.shown))
}

/// `loads` are the processor's and the graphics card's, in percent.
pub fn update(loads: [f32; 2], frame: Frame, tip: &str) {
    TRAY.with_borrow_mut(|t| {
        let Some(t) = t else { return };
        let size = unsafe { GetSystemMetrics(SM_CXSMICON) }.clamp(16, 64);
        let fill = loads.map(|v| fill(v, size));
        if t.shown && fill == t.fill && frame == t.frame && tip == t.tip {
            return;
        }
        let old = t.icon;
        if fill != t.fill || frame != t.frame || old.is_null() {
            t.icon = icon(size, fill, frame);
            (t.fill, t.frame) = (fill, frame);
        }
        t.tip = tip.into();
        show(t);
        if old != t.icon {
            unsafe { DestroyIcon(old) };
        }
    });
}

/// A message from Windows' notification area.
pub fn notify(title: &str, text: &str) {
    TRAY.with_borrow(|t| {
        let Some(t) = t else { return };
        let mut d = data(t);
        d.uFlags |= NIF_INFO;
        put(&mut d.szInfoTitle, title);
        put(&mut d.szInfo, text);
        d.dwInfoFlags = NIIF_NONE;
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &d) };
    });
}

fn show(t: &mut Tray) {
    let mut d = data(t);
    unsafe {
        if t.shown && Shell_NotifyIconW(NIM_MODIFY, &d) != 0 {
            return;
        }
        t.shown = Shell_NotifyIconW(NIM_ADD, &d) != 0;
        d.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        Shell_NotifyIconW(NIM_SETVERSION, &d);
    }
}

fn data(t: &Tray) -> NOTIFYICONDATAW {
    let mut d: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    d.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    (d.hWnd, d.uID, d.hIcon, d.uCallbackMessage) = (t.hwnd, 1, t.icon, ICON);
    d.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    put(&mut d.szTip, &t.tip);
    d
}

/// Copies a text into a fixed space, cut to fit.
fn put(to: &mut [u16], s: &str) {
    let max = to.len() - 1;
    to.iter_mut().zip(s.encode_utf16().take(max)).for_each(|(a, b)| *a = b);
}

/// How many rows of a meter are lit. At least one, so that it never looks switched off.
fn fill(load: f32, size: i32) -> i32 {
    let rows = size - 2 * (size / 16 + size / 8);
    ((load.clamp(0.0, 100.0) / 100.0 * rows as f32).round() as i32).clamp(1, rows)
}

/// Blue, green, red and alpha for each point: a rounded box with two meters that
/// fill from below, the processor's on the left and the graphics card's on the right.
fn face(size: i32, fill: [i32; 2], frame: Frame) -> Vec<u8> {
    let (edge, gap, round) = (size / 16, size / 16 + size / 8, size as f32 / 4.5);
    // The space between the meters is the same width on either side of the middle.
    let (left, right) = (size / 2 - size / 16, (size + 1) / 2 + size / 16);
    let outline = match frame {
        Frame::Calm => [246, 92, 139],
        Frame::Busy => [21, 204, 250],
        Frame::Heavy => [68, 68, 239],
    };
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            // Distance to the rounded outline, negative inside.
            let half = size as f32 / 2.0;
            let d = |v: i32| ((v as f32 + 0.5 - half).abs() - half + round).max(0.0);
            let out_by = (d(x).powi(2) + d(y).powi(2)).sqrt() - round;
            let cover = (0.5 - out_by).clamp(0.0, 1.0);
            let meter = if (gap..left).contains(&x) { Some(0) } else if (right..size - gap).contains(&x) { Some(1) } else { None };
            let lit = meter.filter(|m| (size - gap - fill[*m]..size - gap).contains(&y));
            let c = if let Some(m) = lit { [[250, 139, 167], [249, 232, 103]][m] } else if out_by > -(edge as f32) - 0.5 { outline } else { [33, 20, 24] };
            out.extend(c.map(|v: u8| (v as f32 * cover) as u8));
            out.push((255.0 * cover) as u8);
        }
    }
    out
}

fn icon(size: i32, fill: [i32; 2], frame: Frame) -> HICON {
    unsafe {
        let mut bi: BITMAPINFO = std::mem::zeroed();
        bi.bmiHeader = BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: size, biHeight: -size, biPlanes: 1, biBitCount: 32, ..std::mem::zeroed() };
        let mut bits = null_mut();
        let color = CreateDIBSection(null_mut(), &bi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if color.is_null() {
            return null_mut();
        }
        let px = face(size, fill, frame);
        std::ptr::copy_nonoverlapping(px.as_ptr(), bits.cast(), px.len());
        let blank = vec![0u8; (size * size) as usize];
        let mask = CreateBitmap(size, size, 1, 1, blank.as_ptr().cast());
        let i = CreateIconIndirect(&ICONINFO { fIcon: 1, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color });
        DeleteObject(color);
        DeleteObject(mask);
        i
    }
}

/// Menus follow the app's dark look. Windows offers this without a name, so it may be missing.
unsafe fn dark_menus() {
    let lib = LoadLibraryW(wide("uxtheme.dll").as_ptr());
    if !lib.is_null() {
        if let Some(f) = GetProcAddress(lib, 135 as *const u8) {
            let set: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(f);
            set(2);
        }
    }
}

unsafe fn open_menu(hwnd: HWND, entries: Vec<Entry>, x: i32, y: i32) -> u32 {
    let m = CreatePopupMenu();
    for e in &entries {
        let flags = if e.id == 0 { MF_SEPARATOR } else if e.checked { MF_STRING | MF_CHECKED } else { MF_STRING };
        AppendMenuW(m, flags, e.id as usize, wide(e.label).as_ptr());
    }
    SetMenuDefaultItem(m, 0, 1);
    // Without this, the menu would stay open after a click elsewhere.
    SetForegroundWindow(hwnd);
    let picked = TrackPopupMenuEx(m, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, x, y, hwnd, null()) as u32;
    PostMessageW(hwnd, WM_NULL, 0, 0);
    DestroyMenu(m);
    picked
}

unsafe extern "system" fn proc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let Some((on, menu, taskbar_made)) = TRAY.try_with(|t| t.try_borrow().ok().and_then(|t| t.as_ref().map(|t| (t.on, t.menu, t.taskbar_made)))).ok().flatten() else {
        return DefWindowProcW(h, msg, w, l);
    };
    match msg {
        ICON => match l as u32 & 0xFFFF {
            NIN_SELECT | NIN_KEYSELECT => on(Event::Open(None)),
            WM_CONTEXTMENU => {
                let picked = open_menu(h, menu(), w as i16 as i32, (w >> 16) as i16 as i32);
                if picked != 0 {
                    on(Event::Menu(picked));
                }
            }
            _ => {}
        },
        OPEN => on(Event::Open((w > 0).then(|| w as i32 - 1))),
        WM_CLOSE => on(Event::Quit),
        m if m == taskbar_made => TRAY.with(|t| {
            if let Ok(mut t) = t.try_borrow_mut() {
                if let Some(t) = t.as_mut() {
                    t.shown = false;
                    show(t);
                }
            }
        }),
        _ => return DefWindowProcW(h, msg, w, l),
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meter_rises_with_load() {
        assert_eq!((fill(0.0, 16), fill(50.0, 16), fill(100.0, 16), fill(500.0, 16)), (1, 5, 10, 10));
        // Each meter is four points wide, and they do not affect each other.
        let lit = |f: [i32; 2]| [167, 103].map(|red| face(16, f, Frame::Calm).chunks(4).filter(|p| p[2] == red).count());
        assert_eq!((lit([1, 10]), lit([10, 1])), ([4, 40], [40, 4]));
        let f = face(32, [5, 9], Frame::Calm);
        assert_eq!((f.len(), f[3]), (32 * 32 * 4, 0), "corners are clear");
    }

    #[test]
    fn frame_changes_colour() {
        // The middle of the top edge, as blue, green, red and alpha.
        let top = |f| face(16, [1, 1], f)[8 * 4..9 * 4].to_vec();
        assert_eq!([Frame::Calm, Frame::Busy, Frame::Heavy].map(top), [[246, 92, 139, 255], [21, 204, 250, 255], [68, 68, 239, 255]]);
    }

    /// Writes the icon at several sizes, to look at. Run with `--ignored`.
    #[test]
    #[ignore]
    fn print_faces() {
        for size in [16, 20, 24, 32] {
            for (i, l) in [[0.0, 0.0], [15.0, 3.0], [40.0, 75.0], [90.0, 20.0], [100.0, 100.0]].iter().enumerate() {
                std::fs::write(format!("{}/face_{size}_{i}.raw", std::env::var("FACES").unwrap()), face(size, l.map(|v| fill(v, size)), [Frame::Calm, Frame::Busy, Frame::Heavy][i % 3])).unwrap();
            }
        }
    }

    #[test]
    fn cuts_long_texts() {
        let mut b = [9u16; 4];
        b[3] = 0;
        put(&mut b, "abcdef");
        assert_eq!(b, [97, 98, 99, 0]);
    }
}
