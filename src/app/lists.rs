//! The Startup and Services pages.
use super::*;
use crate::services::{self, Service};
use crate::startup::{self, Item};
use windows_sys::Win32::System::Services::{SERVICE_RUNNING, SERVICE_STOPPED};

pub(super) const STARTUP: i32 = 3;
pub(super) const SERVICES: i32 = 4;

pub(super) struct Lists {
    rows: Rc<VecModel<ListRow>>,
    startup: Vec<Item>,
    services: Vec<Service>,
    known: Arc<HashMap<Arc<str>, Arc<services::Config>>>,
    loading: bool,
    loaded: bool,
    /// All, running or stopped services.
    scope: i32,
    /// The service whose Stop button was pressed once, and the ones that would stop with it.
    confirm: Option<(String, Vec<String>)>,
    /// Being changed right now.
    busy: HashSet<String>,
}

impl Lists {
    pub(super) fn new(rows: Rc<VecModel<ListRow>>) -> Self {
        Lists { rows, startup: Vec::new(), services: Vec::new(), known: Arc::default(), loading: false, loaded: false, scope: 0, confirm: None, busy: HashSet::new() }
    }
}

/// The folder an app has to itself, or nothing if it shares one with other programs.
fn own_folder(path: &str) -> Option<&str> {
    let dir = &path[..path.rfind('\\')? + 1];
    let low = dir.to_lowercase();
    let shared = low.contains("\\windows\\") || low.ends_with("\\desktop\\") || low.ends_with("\\downloads\\") || low.matches('\\').count() < 3;
    (!shared).then_some(dir)
}

fn belongs(process: &str, item: &str) -> bool {
    let starts = |p: &str| process.get(..p.len()).is_some_and(|s| s.eq_ignore_ascii_case(p));
    process.eq_ignore_ascii_case(item) || own_folder(item).is_some_and(starts)
}

fn names(all: &[String]) -> String {
    match all {
        [] => String::new(),
        [a] => a.clone(),
        [a, b] => format!("{a} and {b}"),
        [a, b, rest @ ..] => format!("{a}, {b} and {} more", rest.len()),
    }
}

impl App {
    /// Called when a page opens, and for services with every update, as they come and go.
    pub(super) fn load_lists(&mut self, afresh: bool) {
        let l = &mut self.lists;
        if l.loading {
            return;
        }
        l.loading = true;
        if afresh {
            l.known = Arc::default();
        }
        let (page, known) = (self.page, l.known.clone());
        std::thread::spawn(move || {
            let (startup, services) = if page == STARTUP { (startup::list(), Vec::new()) } else { (Vec::new(), services::list(&known)) };
            let _ = slint::invoke_from_event_loop(move || with(|a| {
                a.lists.loading = false;
                if page == STARTUP {
                    a.lists.startup = startup;
                } else {
                    if a.lists.known.len() != services.len() {
                        a.lists.known = Arc::new(services.iter().map(|s| (s.name.clone(), s.config.clone())).collect());
                    }
                    a.lists.services = services;
                }
                if a.page == page {
                    a.lists.loaded = true;
                    a.show_lists();
                } else if a.page >= STARTUP {
                    a.load_lists(true);
                }
            }));
        });
    }

    pub(super) fn open_lists(&mut self) {
        self.main.set_at_sign_in(startup::opens_at_sign_in());
        self.lists.confirm = None;
        self.lists.loaded = false;
        self.lists.rows.set_vec(Vec::new());
        self.main.set_list_note("".into());
        self.load_lists(true);
    }

    pub(super) fn show_lists(&mut self) {
        let q = self.query.trim().to_lowercase();
        let rows = if self.page == STARTUP { self.startup_rows(&q) } else { self.service_rows(&q) };
        self.main.set_list_empty(
            match (self.lists.loaded, rows.is_empty(), q.is_empty()) {
                (false, ..) => "Looking…".into(),
                (_, true, false) => slint::format!("Nothing here matches “{}”.", self.query.trim()),
                (_, true, true) => "Nothing here.".into(),
                _ => "".into(),
            },
        );
        sync(&self.lists.rows, rows);
    }

    fn startup_rows(&mut self, q: &str) -> Vec<ListRow> {
        let on = self.lists.startup.iter().filter(|i| i.on).count();
        if self.lists.loaded {
            self.main.set_list_note(slint::format!("{on} of {} open when you sign in.", self.lists.startup.len()));
        }
        let admin = self.main.get_admin();
        let mut out = Vec::new();
        for i in &self.lists.startup {
            if !q.is_empty() && !format!("{} {} {}", i.name, i.maker, i.registered()).to_lowercase().contains(q) {
                continue;
            }
            let key = i.key();
            let icon = i.icon.as_ref().map(|px| self.icons.entry(i.path.clone()).or_insert_with(|| Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(px, 32, 32))).clone());
            let mine: Vec<&Proc> = if i.path.is_empty() { Vec::new() } else { self.procs.iter().filter(|p| p.info.as_ref().is_some_and(|x| belongs(&x.path, &i.path))).collect() };
            let locked = if i.fixed { "Set by policy" } else if i.for_everyone() && !admin { "Needs admin" } else { "" };
            out.push(ListRow {
                name: i.name.as_str().into(),
                letter: letter(&i.name),
                has_icon: icon.is_some(),
                icon: icon.unwrap_or_default(),
                second: if i.maker.is_empty() { "–".into() } else { i.maker.as_str().into() },
                third: if i.missing { "File missing".into() } else if i.path.is_empty() { "–".into() } else if mine.is_empty() { "Not running".into() } else {
                    match mine.iter().map(|p| p.mem).sum::<f64>() {
                        m if m < MIB => "Under 1 MB".into(),
                        m => mem(m),
                    }
                },
                status: if i.on { "On" } else { "Off" }.into(),
                on: i.on,
                button: if !locked.is_empty() || self.lists.busy.contains(&key) { "" } else if i.on { "Turn off" } else { "Turn on" }.into(),
                locked: locked.into(),
                key: key.into(),
                ..Default::default()
            });
        }
        out
    }

    fn service_rows(&mut self, q: &str) -> Vec<ListRow> {
        let l = &self.lists;
        let running = l.services.iter().filter(|s| s.state == SERVICE_RUNNING).count();
        if l.loaded {
            self.main.set_list_note(slint::format!("{running} of {} running.", l.services.len()));
        }
        let admin = self.main.get_admin();
        l.services
            .iter()
            .filter(|s| match l.scope {
                1 => s.state != SERVICE_STOPPED,
                2 => s.state == SERVICE_STOPPED,
                _ => true,
            })
            .filter(|s| q.is_empty() || format!("{} {}", s.title, s.name).to_lowercase().contains(q))
            .map(|s| {
                let (c, busy) = (&s.config, l.busy.contains(&*s.name));
                let refused = if admin { "Protected" } else { "Needs admin" };
                let sure = l.confirm.as_ref().is_some_and(|x| *x.0 == *s.name);
                let (button, locked) = match s.state {
                    _ if busy => ("", "Working…"),
                    SERVICE_RUNNING if !s.stoppable => ("", "Always on"),
                    SERVICE_RUNNING if !c.may_stop => ("", refused),
                    SERVICE_RUNNING if sure => ("Really stop", ""),
                    SERVICE_RUNNING => ("Stop", ""),
                    SERVICE_STOPPED if c.disabled => ("", "Disabled"),
                    SERVICE_STOPPED if !c.may_start => ("", refused),
                    SERVICE_STOPPED => ("Start", ""),
                    _ => ("", "Working…"),
                };
                ListRow {
                    key: (&*s.name).into(),
                    name: s.title.as_str().into(),
                    about: c.about.as_str().into(),
                    second: (&*s.name).into(),
                    third: c.starts.into(),
                    status: match s.state {
                        SERVICE_RUNNING => "Running",
                        SERVICE_STOPPED => "Stopped",
                        2 => "Starting",
                        3 => "Stopping",
                        7 => "Paused",
                        _ => "Changing",
                    }
                    .into(),
                    on: s.state == SERVICE_RUNNING,
                    button: button.into(),
                    locked: locked.into(),
                    danger: sure,
                    ..Default::default()
                }
            })
            .collect()
    }

    pub(super) fn set_list_scope(&mut self, scope: i32) {
        self.lists.scope = scope;
        self.lists.confirm = None;
        self.main.set_list_scope(scope);
        self.show_lists();
    }

    pub(super) fn list_act(&mut self, key: &str) {
        if self.lists.busy.contains(key) {
            return;
        }
        if self.page == STARTUP { self.switch_startup(key) } else { self.switch_service(key) }
        self.show_lists();
    }

    fn switch_startup(&mut self, key: &str) {
        let Some(i) = self.lists.startup.iter_mut().find(|i| i.key() == key) else { return };
        let on = !i.on;
        let msg = match startup::switch(i, on) {
            Ok(()) => {
                i.on = on;
                self.main.set_at_sign_in(startup::opens_at_sign_in());
                slint::format!("{} {} when you sign in.", i.name, if on { "will open" } else { "won’t open" })
            }
            Err(e) => slint::format!("{} was not changed. {e}", i.name),
        };
        self.main.set_message(msg);
    }

    fn switch_service(&mut self, key: &str) {
        let Some(s) = self.lists.services.iter().find(|s| *s.name == *key) else { return };
        let (title, run) = (s.title.clone(), s.state == SERVICE_STOPPED);
        let mut also = Vec::new();
        if !run {
            match self.lists.confirm.take() {
                Some((k, list)) if k == key => also = list,
                _ => {
                    let needs = services::dependents(key);
                    let shown: Vec<String> = needs.iter().map(|d| d.1.clone()).collect();
                    self.main.set_message(if shown.is_empty() {
                        slint::format!("Stop {title}? Whatever uses it stops working until it starts again.")
                    } else {
                        slint::format!("Stop {title}? This also stops {}.", names(&shown))
                    });
                    self.lists.confirm = Some((key.into(), needs.into_iter().map(|d| d.0).collect()));
                    return;
                }
            }
        }
        self.lists.confirm = None;
        self.lists.busy.insert(key.into());
        self.main.set_message(slint::format!("{} {title}…", if run { "Starting" } else { "Stopping" }));
        let key = key.to_string();
        std::thread::spawn(move || {
            let r = services::switch(&key, run, &also);
            let _ = slint::invoke_from_event_loop(move || with(|a| {
                a.lists.busy.remove(&key);
                let did = if run { "started" } else { "stopped" };
                a.main.set_message(match r {
                    Ok(()) => slint::format!("{title} {did}."),
                    Err(e) => slint::format!("{title} was not {did}. {e}"),
                });
                if a.page == SERVICES {
                    a.load_lists(false);
                }
            }));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_running_apps() {
        let discord = "C:\\Users\\a\\AppData\\Local\\Discord\\Update.exe";
        assert!(belongs("c:\\users\\a\\appdata\\local\\discord\\app-1\\Discord.exe", discord));
        assert!(!belongs("C:\\Users\\a\\AppData\\Local\\Discord2\\x.exe", discord));
        assert!(!belongs("C:\\Windows\\System32\\notepad.exe", "C:\\Windows\\System32\\SecurityHealthSystray.exe"));
        assert!(!belongs("C:\\Tools\\b.exe", "C:\\Tools\\a.exe"), "a folder of unrelated tools");
        assert!(!belongs("é", discord), "short and odd names are harmless");
    }

    #[test]
    fn names_what_else_stops() {
        let l: Vec<String> = ["A", "B", "C", "D"].map(String::from).into();
        assert_eq!(names(&l[..1]), "A");
        assert_eq!(names(&l[..2]), "A and B");
        assert_eq!(names(&l), "A, B and 2 more");
    }
}
