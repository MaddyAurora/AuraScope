//! Living in the tray: hiding, coming back, and what the icon's menu does.
use super::*;
use crate::startup;
use crate::tray::{self, Entry, Event, Frame, LINE};
use windows_sys::Win32::UI::WindowsAndMessaging::SetForegroundWindow;

const OPEN: u32 = 1;
const COMPACT: u32 = 2;
const PAUSE: u32 = 3;
const KEEP: u32 = 4;
const SIGN_IN: u32 = 5;
const EXIT: u32 = 6;

/// Setting names in the registry.
const LEAVES: &str = "CloseExits";
const TOLD: &str = "ToldAboutTray";

/// True while no window is open, so that only the icon needs figures.
pub(super) static HIDDEN: AtomicBool = AtomicBool::new(false);

/// `--connections` and so on, as page numbers.
pub(super) fn page_argument(args: &[String]) -> Option<i32> {
    args.iter().find_map(|a| Some(match a.as_str() {
        "--processes" => 0,
        "--connections" => 1,
        "--performance" => 2,
        "--startup" => lists::STARTUP,
        "--services" => lists::SERVICES,
        _ => return None,
    }))
}

/// Hands over to an AuraScope that is already open. False means this one should start.
pub(super) fn hand_over(args: &[String]) -> bool {
    let has = |a: &str| args.iter().any(|x| x == a);
    if has("--new") {
        // Started by the old one, which is about to close.
        let end = Instant::now() + Duration::from_secs(5);
        while tray::other().is_some() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
        }
        return false;
    }
    let Some(other) = tray::other() else { return false };
    if !has("--tray") {
        tray::call(other, page_argument(args));
    }
    true
}

pub(super) fn start() {
    // These arrive in the middle of Windows' message handling, so they wait for their turn.
    let on = |e: Event| {
        let _ = slint::invoke_from_event_loop(move || handle(e));
    };
    let menu = || {
        let (mut paused, mut keep) = (false, true);
        with(|a| (paused, keep) = (a.paused, a.keep));
        let item = |id, label, checked| Entry { id, label, checked };
        vec![
            item(OPEN, "Open AuraScope", false),
            item(COMPACT, "Compact mode", false),
            LINE,
            item(PAUSE, "Pause updates", paused),
            item(KEEP, "Keep in tray when closed", keep),
            item(SIGN_IN, "Open at sign-in", startup::opens_at_sign_in()),
            LINE,
            item(EXIT, "Exit", false),
        ]
    };
    tray::start(on, menu);
}

pub(super) fn keeps_in_tray() -> bool {
    startup::setting(LEAVES) != Some(1)
}

fn handle(e: Event) {
    match e {
        Event::Open(page) => open(page),
        Event::Menu(OPEN) => open(None),
        Event::Menu(COMPACT) => {
            set_hidden(false);
            enter_compact(-1);
        }
        Event::Menu(PAUSE) => with(App::toggle_pause),
        Event::Menu(KEEP) => with(|a| a.set_keep(!a.keep)),
        Event::Menu(SIGN_IN) => with(|a| a.set_sign_in(!startup::opens_at_sign_in())),
        _ => {
            let _ = slint::quit_event_loop();
        }
    }
}

fn set_hidden(hidden: bool) {
    HIDDEN.store(hidden, Relaxed);
    with(|a| {
        let _ = a.tx.send(Cmd::List(!hidden && !a.compact));
    });
}

fn open(page: Option<i32>) {
    set_hidden(false);
    leave_compact();
    with(|a| {
        if let Some(p) = page.filter(|p| (0..=lists::SERVICES).contains(p)) {
            a.go(p);
        }
    });
    // A window that was never shown gets its handle only after this turn.
    slint::Timer::single_shot(Duration::ZERO, || {
        with(App::dress);
        let h = HWND.load(Relaxed) as _;
        unsafe {
            if IsIconic(h) != 0 {
                ShowWindow(h, SW_RESTORE);
            }
            SetForegroundWindow(h);
        }
    });
}

/// The close button: hides behind the icon, or ends the app if the user prefers that.
pub(super) fn close() {
    let mut keep = false;
    with(|a| {
        a.note_size();
        keep = a.keep;
    });
    if !keep || !tray::shown() {
        let _ = slint::quit_event_loop();
        return;
    }
    set_hidden(true);
    if let Some((main, mini)) = windows().and_then(|(a, b)| Some((a.upgrade()?, b.upgrade()?))) {
        let _ = main.hide();
        let _ = mini.hide();
    }
    if startup::setting(TOLD).is_none() {
        startup::set_setting(TOLD, 1);
        tray::notify("AuraScope is still running", "Click its icon to open it again. Right-click the icon to exit, or to make the close button exit.");
    }
}

/// The icon's frame for each drive's reads and writes together. Drives count one by one, not as a sum.
fn frame(disk: &[f64]) -> Frame {
    match disk.iter().copied().fold(0.0, f64::max) {
        v if v > 50.0 * MIB => Frame::Heavy,
        v if v > 10.0 * MIB => Frame::Busy,
        _ => Frame::Calm,
    }
}

impl App {
    pub(super) fn set_keep(&mut self, keep: bool) {
        self.keep = keep;
        startup::set_setting(LEAVES, !keep as u32);
        self.main.set_keep_in_tray(keep);
    }

    pub(super) fn set_sign_in(&mut self, on: bool) {
        match startup::open_at_sign_in(on) {
            Ok(()) => self.main.set_message(if on { "AuraScope will open in the tray when you sign in." } else { "AuraScope won’t open when you sign in." }.into()),
            Err(e) => self.main.set_message(slint::format!("That was not changed. {e}")),
        }
        self.main.set_at_sign_in(startup::opens_at_sign_in());
        if self.page == lists::STARTUP {
            self.load_lists(true);
        }
    }

    pub(super) fn toggle_pause(&mut self) {
        self.paused = !self.paused;
        self.main.set_paused(self.paused);
        self.mini.set_paused(self.paused);
        let _ = self.tx.send(Cmd::Pause(self.paused));
        self.show_tray();
    }

    pub(super) fn show_tray(&self) {
        let Some(t) = self.totals.back() else { return };
        let cpu = avg(&t.cpu);
        let gpu = t.gpu.iter().map(|g| g.0).fold(0.0, f32::max);
        let paused = if self.paused { " (paused)" } else { "" };
        tray::update([cpu, gpu], frame(&t.disk), &format!("AuraScope{paused}\nCPU {cpu:.0}%\nMemory {:.0}%\nGPU {gpu:.0}%", t.mem_used / t.mem_total.max(1.0) * 100.0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_follows_the_busiest_drive() {
        let f = |mb: &[f64]| frame(&mb.iter().map(|v| v * MIB).collect::<Vec<_>>());
        assert_eq!([f(&[]), f(&[10.0]), f(&[9.0, 9.0, 9.0])], [Frame::Calm; 3]);
        assert_eq!([f(&[0.0, 10.1]), f(&[50.0]), f(&[30.0, 30.0])], [Frame::Busy; 3]);
        assert_eq!(f(&[1.0, 50.1, 20.0]), Frame::Heavy);
    }

    #[test]
    fn reads_page_arguments() {
        let a = |s: &[&str]| page_argument(&s.iter().map(|x| x.to_string()).collect::<Vec<_>>());
        assert_eq!(a(&["x.exe", "--new", "--services"]), Some(4));
        assert_eq!(a(&["x.exe", "--connections"]), Some(1));
        assert_eq!(a(&["x.exe", "--tray"]), None);
    }
}
