//! Turns readings from `sys` into what the two windows show.
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering::Relaxed};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::{ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel};
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic, IsZoomed, ShowWindow, SW_MAXIMIZE, SW_RESTORE};

use crate::frame;
use crate::graph::{self, POINTS};
use crate::sys::{self, Action, Collector, Disk, Gpu, Kind, Proc, Snapshot, Totals};

mod background;
mod connections;
mod lists;
mod performance;
use connections::NetPage;
use lists::Lists;

slint::include_modules!();

const MIB: f64 = 1024.0 * 1024.0;
const SPEEDS: [(u64, &str); 4] = [(500, "0.5 s"), (1000, "1 s"), (2000, "2 s"), (5000, "5 s")];
/// VRAM below this is not worth a graph or a figure.
const VRAM_SHOWN: f64 = 10.0 * MIB;

type Id = (u32, i64);

#[derive(Default)]
struct Series {
    cpu: VecDeque<f32>,
    mem: VecDeque<f32>,
    vram: VecDeque<f32>,
    net: VecDeque<f32>,
    down: VecDeque<f32>,
    up: VecDeque<f32>,
}

#[derive(Clone, PartialEq)]
pub enum Pick {
    Group(String),
    One(Id),
}

impl Pick {
    fn key(&self) -> SharedString {
        match self {
            Pick::Group(g) => slint::format!("g{g}"),
            Pick::One((p, c)) => slint::format!("p{p}:{c}"),
        }
    }
    fn parse(s: &str) -> Option<Pick> {
        if let Some(g) = s.strip_prefix('g') {
            return Some(Pick::Group(g.into()));
        }
        let (p, c) = s.strip_prefix('p')?.split_once(':')?;
        Some(Pick::One((p.parse().ok()?, c.parse().ok()?)))
    }
}

enum Cmd {
    Every(Duration),
    Pause(bool),
    /// True while the process list is on screen.
    List(bool),
    /// True while the Connections page is on screen.
    Conns(bool),
    Now,
}

struct App {
    main: MainWindow,
    mini: CompactWindow,
    tx: Sender<Cmd>,
    rows: Rc<VecModel<Row>>,
    gpus: Arc<Vec<Gpu>>,
    disks: Arc<Vec<Disk>>,
    procs: Vec<Proc>,
    groups: HashMap<Id, String>,
    totals: VecDeque<Totals>,
    series: HashMap<Id, Series>,
    icons: HashMap<String, Image>,
    view: i32,
    sort: i32,
    down: bool,
    query: String,
    toggled: HashSet<String>,
    /// The pointer is over the list, so rows must not move under it.
    hold: bool,
    ranks: HashMap<SharedString, usize>,
    dressed: isize,
    picked: Option<Pick>,
    confirm: bool,
    speed: usize,
    paused: bool,
    compact: bool,
    open: i32,
    /// Width of the compact window and how far it is stretched, as a list and as a row.
    sizes: [Option<(f32, f32)>; 2],
    /// The height of the compact window in pixels where the screen left it less than it asked for.
    squeezed: u32,
    page: i32,
    net: NetPage,
    lists: Lists,
    /// The close button leaves AuraScope running in the tray.
    keep: bool,
    /// Which one the Performance page shows, in the order of `meters()`.
    resource: i32,
    machine: sys::Machine,
}

thread_local!(static APP: RefCell<Option<App>> = const { RefCell::new(None) });
/// The main window, so the reader can rest while it is minimized.
static HWND: AtomicIsize = AtomicIsize::new(0);

fn with(f: impl FnOnce(&mut App)) {
    APP.with(|a| {
        if let Ok(mut a) = a.try_borrow_mut() {
            if let Some(a) = a.as_mut() {
                f(a)
            }
        }
    });
}

/// Windows are shown and hidden outside `with`, since that can call back into the app.
fn windows() -> Option<(slint::Weak<MainWindow>, slint::Weak<CompactWindow>)> {
    APP.with(|a| a.borrow().as_ref().map(|a| (a.main.as_weak(), a.mini.as_weak())))
}

fn mem(v: f64) -> SharedString {
    if v >= 1000.0 * MIB { slint::format!("{:.1} GB", v / MIB / 1024.0) } else { slint::format!("{:.0} MB", v / MIB) }
}

fn pct(v: f32) -> SharedString {
    if v < 0.05 { "0".into() } else if v < 9.95 { slint::format!("{v:.1}%") } else { slint::format!("{v:.0}%") }
}

fn bytes(v: f64) -> SharedString {
    if v < 512.0 {
        "0".into()
    } else if v < 1000.0 * 1024.0 {
        slint::format!("{:.0} KB/s", v / 1024.0)
    } else if v < 10.0 * MIB {
        slint::format!("{:.1} MB/s", v / MIB)
    } else {
        slint::format!("{:.0} MB/s", v / MIB)
    }
}

fn bits(v: f64) -> SharedString {
    let b = v * 8.0;
    if b < 500.0 {
        "0".into()
    } else if b < 1e6 {
        slint::format!("{:.0} Kbps", b / 1e3)
    } else if b < 1e7 {
        slint::format!("{:.1} Mbps", b / 1e6)
    } else {
        slint::format!("{:.0} Mbps", b / 1e6)
    }
}

fn gpu_text(load: f32, vram: f64) -> SharedString {
    match gpu_parts(load, vram) {
        (load, vram) if vram.is_empty() => load,
        (load, vram) => slint::format!("{load} / {vram}"),
    }
}

/// Load and VRAM, which is empty when there is too little of it to show.
fn gpu_parts(load: f32, vram: f64) -> (SharedString, SharedString) {
    if vram > VRAM_SHOWN { (if load < 0.05 { "0%".into() } else { pct(load) }, mem(vram)) } else { (pct(load), "".into()) }
}

fn letter(s: &str) -> SharedString {
    s.chars().next().map(|c| c.to_uppercase().collect::<String>()).unwrap_or_default().into()
}

fn avg(v: &[f32]) -> f32 {
    v.iter().sum::<f32>() / v.len().max(1) as f32
}

/// How to write a figure from a graph.
#[derive(Clone, Copy, PartialEq)]
enum Unit {
    Percent,
    Memory,
    /// Memory that is kept in MiB.
    Mebibytes,
    Disk,
    Network,
}

/// When each reading was taken: the PC's own, and those of the processes, which rest at times.
#[derive(Clone, Copy)]
enum Clock {
    Pc,
    Processes,
}

thread_local!(static CLOCKS: RefCell<[VecDeque<Instant>; 2]> = const { RefCell::new([VecDeque::new(), VecDeque::new()]) });

fn say(unit: i32, a: f32, b: f32, two: bool) -> SharedString {
    let one = |v: f32| match unit {
        u if u == Unit::Percent as i32 => pct(v),
        u if u == Unit::Memory as i32 => mem(v as f64),
        u if u == Unit::Mebibytes as i32 => mem(v as f64 * MIB),
        u if u == Unit::Disk as i32 => bytes(v as f64),
        _ => bits(v as f64),
    };
    match two {
        false => one(a),
        true if unit == Unit::Disk as i32 => slint::format!("Read {}, write {}", one(a), one(b)),
        true => slint::format!("↓ {}  ↑ {}", one(a), one(b)),
    }
}

fn seconds_ago(s: u64) -> SharedString {
    match s {
        0 => "now".into(),
        1..=59 => slint::format!("{s} s ago"),
        _ if s % 60 == 0 => slint::format!("{} min ago", s / 60),
        _ => slint::format!("{} min {} s ago", s / 60, s % 60),
    }
}

/// How long before the newest reading another one was taken, counted back from the newest.
fn taken(clock: i32, back: i32) -> SharedString {
    CLOCKS.with_borrow(|c| {
        let c = &c[clock.clamp(0, 1) as usize];
        let at = (c.len() as i32 - 1 - back) as usize;
        match (c.get(at), c.back()) {
            (Some(t), Some(last)) => seconds_ago((*last - *t).as_secs_f64().round() as u64),
            _ => "".into(),
        }
    })
}

/// A picture with the readings behind it. The last line is the one named first.
fn plot(lines: &[(&[f32], graph::Ink)], max: f32, size: (f32, f32), k: f32, unit: Unit, clock: Clock) -> Plot {
    let model = |v: &[f32]| ModelRc::new(VecModel::from(v.to_vec()));
    Plot {
        picture: graph::lines(lines, max, ((size.0 * k) as u32).clamp(1, 8000), ((size.1 * k) as u32).clamp(1, 4000)),
        values: lines.last().map(|l| model(l.0)).unwrap_or_default(),
        more: if lines.len() > 1 { model(lines[0].0) } else { ModelRc::default() },
        unit: unit as i32,
        clock: clock as i32,
    }
}

/// Puts new values into a list that is on screen, so that what is under the mouse stays there.
fn renew<T: Clone + PartialEq + 'static>(old: ModelRc<T>, new: Vec<T>) -> ModelRc<T> {
    let mut out = old.clone();
    sync_model(&old, new, |m| out = m);
    out
}

/// The drive that moves the most right now. The first one when all are at rest.
fn top_drive(disk: &[f64]) -> Option<(usize, f64)> {
    disk.iter().copied().enumerate().reduce(|a, b| if b.1 > a.1 { b } else { a })
}

/// "C:/" for a drive, or "C:/ +2" when it holds more letters than fit.
fn drive_letters(d: &Disk) -> SharedString {
    let mut all = d.letters.split(' ').filter(|l| l.ends_with(':'));
    match (all.next(), all.count()) {
        (None, _) => slint::format!("Disk {}", d.index),
        (Some(l), 0) => slint::format!("{l}/"),
        (Some(l), n) => slint::format!("{l}/ +{n}"),
    }
}

/// The order after a click on heading `c`: names and PIDs start low, figures start high.
fn next_sort(sort: i32, down: bool, c: i32) -> (i32, bool) {
    if sort == c { (c, !down) } else { (c, c > 1) }
}

fn push<T>(q: &mut VecDeque<T>, v: T) {
    if q.len() == POINTS {
        q.pop_front();
    }
    q.push_back(v);
}

/// The top of a graph for figures with no natural maximum.
fn ceiling(v: &[f32], floor: f32) -> f32 {
    v.iter().copied().fold(floor, f32::max) * 1.15
}

/// Names each process's group: the same program together, web views with the app that hosts them.
fn group(procs: &[Proc]) -> HashMap<Id, String> {
    let by_pid: HashMap<u32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
    procs
        .iter()
        .map(|p| {
            let mut top = p;
            for _ in 0..8 {
                match by_pid.get(&top.ppid) {
                    Some(up) if top.exe.eq_ignore_ascii_case("msedgewebview2.exe") && up.create <= top.create && up.kind != Kind::Windows => top = up,
                    _ => break,
                }
            }
            let key = match &top.info {
                // Every service runs in svchost, so grouping those by file would hide them.
                Some(i) if !top.exe.eq_ignore_ascii_case("svchost.exe") => i.path.to_lowercase(),
                _ => format!("{}:{}", top.exe, top.pid),
            };
            ((p.pid, p.create), key)
        })
        .collect()
}

struct Sums {
    cpu: f32,
    mem: f64,
    io: f64,
    gpu: f32,
    vram: f64,
    net: Option<f64>,
    net_total: f64,
    split: Option<(f64, f64)>,
}

fn sums(ps: &[&Proc]) -> Sums {
    ps.iter().fold(Sums { cpu: 0.0, mem: 0.0, io: 0.0, gpu: 0.0, vram: 0.0, net: None, net_total: 0.0, split: None }, |s, p| Sums {
        cpu: s.cpu + p.cpu,
        mem: s.mem + p.mem,
        io: s.io + p.io,
        gpu: (s.gpu + p.gpu).min(100.0),
        vram: s.vram + p.vram,
        net: p.net.map_or(s.net, |n| Some(s.net.unwrap_or(0.0) + n)),
        net_total: s.net_total + p.net_total,
        split: p.split.map_or(s.split, |(d, u)| s.split.map_or(Some((d, u)), |(a, b)| Some((a + d, b + u)))),
    })
}

/// The process that gives a group its name and icon: the one started first.
fn lead<'a>(ps: &[&'a Proc]) -> &'a Proc {
    ps.iter().copied().min_by_key(|p| (p.exe.eq_ignore_ascii_case("msedgewebview2.exe"), p.create)).expect("groups are never empty")
}

impl App {
    fn icon(&mut self, p: &Proc) -> (Image, bool) {
        let Some(i) = &p.info else { return Default::default() };
        let Some(px) = &i.icon else { return Default::default() };
        let img = self.icons.entry(i.path.clone()).or_insert_with(|| Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(px, 32, 32)));
        (img.clone(), true)
    }

    fn sort<'a, T>(&self, items: &mut Vec<T>, of: impl Fn(&T) -> (Pick, Vec<&'a Proc>)) {
        struct Place {
            rank: usize,
            value: f64,
            name: String,
            pid: u32,
        }
        let mut placed: Vec<(Place, T)> = items
            .drain(..)
            .map(|item| {
                let (pick, ps) = of(&item);
                let (s, first) = (sums(&ps), lead(&ps));
                let value = match self.sort {
                    0 => 0.0,
                    1 => first.pid as f64,
                    2 => s.cpu as f64,
                    3 => s.mem,
                    4 => s.gpu as f64,
                    5 => s.vram,
                    6 => s.io,
                    _ => s.net.unwrap_or(-1.0),
                };
                let rank = if self.hold { self.ranks.get(&pick.key()).copied().unwrap_or(usize::MAX) } else { 0 };
                (Place { rank, value, name: first.name.to_lowercase(), pid: first.pid }, item)
            })
            .collect();
        placed.sort_by(|(a, _), (b, _)| {
            let turn = |o: std::cmp::Ordering, yes: bool| if yes { o.reverse() } else { o };
            // Ties fall back to a fixed order, so idle rows do not shuffle on every update.
            a.rank
                .cmp(&b.rank)
                .then_with(|| turn(a.value.total_cmp(&b.value), self.down))
                .then_with(|| turn(a.name.cmp(&b.name), self.down && self.sort == 0))
                .then(a.pid.cmp(&b.pid))
        });
        items.extend(placed.into_iter().map(|p| p.1));
    }

    fn row(&mut self, ps: &[&Proc], pick: Pick, depth: i32, kids: bool) -> Row {
        let (s, first) = (sums(ps), lead(ps));
        let (icon, has_icon) = self.icon(first);
        let key = pick.key();
        let heat = |f: f64| if f < 0.02 { 0.0 } else { (f * 0.42).min(0.42) as f32 };
        Row {
            open: kids && (self.toggled.contains(key.as_str()) != (self.view == 1)),
            selected: self.picked.as_ref() == Some(&pick),
            key,
            head: false,
            name: first.name.as_ref().into(),
            note: if ps.iter().all(|p| p.suspended) { "Suspended".into() } else if ps.len() > 1 { slint::format!("({})", ps.len()) } else { "".into() },
            letter: letter(&first.name),
            icon,
            has_icon,
            pid: if ps.len() > 1 { "".into() } else { slint::format!("{}", first.pid) },
            cpu: pct(s.cpu),
            mem: mem(s.mem),
            gpu: gpu_text(s.gpu, s.vram),
            io: bytes(s.io),
            net: s.net.map_or("–".into(), bits),
            heat_cpu: heat(s.cpu as f64 / 25.0),
            heat_mem: heat(s.mem / MIB / 4096.0),
            heat_gpu: heat((s.gpu as f64 / 50.0).max(s.vram / MIB / 6000.0)),
            heat_io: heat(s.io / MIB / 20.0),
            heat_net: heat(s.net.unwrap_or(0.0) / 6_250_000.0),
            kids,
            depth,
        }
    }

    fn build(&mut self) -> Vec<Row> {
        let procs = std::mem::take(&mut self.procs);
        let q = self.query.trim().to_lowercase();
        let hit = |p: &Proc| q.is_empty() || p.name.to_lowercase().contains(&q) || p.exe.to_lowercase().contains(&q) || p.pid.to_string().starts_with(&q);
        let list: Vec<&Proc> = procs.iter().filter(|p| hit(p)).collect();
        let one = |p: &Proc| Pick::One((p.pid, p.create));
        let mut out = Vec::new();
        if self.view == 0 {
            let mut groups: HashMap<&str, Vec<&Proc>> = HashMap::new();
            for p in &list {
                groups.entry(self.groups[&(p.pid, p.create)].as_str()).or_default().push(p);
            }
            let mut groups: Vec<(String, Vec<&Proc>)> = groups.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
            self.sort(&mut groups, |g| (if g.1.len() > 1 { Pick::Group(g.0.clone()) } else { one(g.1[0]) }, g.1.clone()));
            for (kind, title) in [(Kind::App, "Apps"), (Kind::Background, "Background"), (Kind::Windows, "Windows")] {
                let of = |ps: &[&Proc]| if ps.iter().any(|p| p.kind == Kind::App) { Kind::App } else { lead(ps).kind };
                let mine: Vec<_> = groups.iter().filter(|g| of(&g.1) == kind).collect();
                if mine.is_empty() {
                    continue;
                }
                out.push(Row { key: slint::format!("h{title}"), head: true, name: title.into(), note: slint::format!("{}", mine.len()), ..Default::default() });
                for (key, ps) in mine {
                    if ps.len() == 1 {
                        out.push(self.row(ps, one(ps[0]), 0, false));
                        continue;
                    }
                    let r = self.row(ps, Pick::Group(key.clone()), 0, true);
                    let open = r.open;
                    out.push(r);
                    if open {
                        let mut ps = ps.clone();
                        self.sort(&mut ps, |p| (one(p), vec![*p]));
                        out.extend(ps.into_iter().map(|p| self.row(&[p], one(p), 1, false)));
                    }
                }
            }
        } else if self.view == 2 || !q.is_empty() {
            let mut list = list;
            self.sort(&mut list, |p| (one(p), vec![*p]));
            out.extend(list.into_iter().map(|p| self.row(&[p], one(p), 0, false)));
        } else {
            let by_pid: HashMap<u32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
            let mut kids: HashMap<u32, Vec<&Proc>> = HashMap::new();
            let mut stack: Vec<(&Proc, i32)> = Vec::new();
            for p in &procs {
                // A parent younger than its child is another program that got the same PID later.
                match by_pid.get(&p.ppid) {
                    Some(up) if up.pid != p.pid && up.create <= p.create => kids.entry(p.ppid).or_default().push(p),
                    _ => stack.push((p, 0)),
                }
            }
            self.sort(&mut stack, |p| (one(p.0), vec![p.0]));
            stack.reverse();
            while let Some((p, depth)) = stack.pop() {
                let below = kids.remove(&p.pid);
                let r = self.row(&[p], one(p), depth, below.is_some());
                if let (true, Some(mut below)) = (r.open, below) {
                    self.sort(&mut below, |p| (one(p), vec![*p]));
                    stack.extend(below.into_iter().rev().map(|k| (k, depth + 1)));
                }
                out.push(r);
            }
        }
        self.procs = procs;
        if !self.hold {
            self.ranks = out.iter().enumerate().map(|(i, r)| (r.key.clone(), i)).collect();
        }
        out
    }

    fn members(&self, pick: &Pick) -> Vec<&Proc> {
        self.procs
            .iter()
            .filter(|p| match pick {
                Pick::One(id) => *id == (p.pid, p.create),
                Pick::Group(g) => self.groups.get(&(p.pid, p.create)) == Some(g),
            })
            .collect()
    }

    fn scale(&self) -> f32 {
        if self.compact { self.mini.window().scale_factor() } else { self.main.window().scale_factor() }
    }

    fn graph(&self, v: &[f32], max: f32, w: f32, h: f32, unit: Unit) -> Plot {
        plot(&[(v, graph::ACCENT)], max, (w, h), self.scale(), unit, Clock::Pc)
    }

    fn detail(&mut self) -> Option<Detail> {
        let pick = self.picked.clone()?;
        let ps: Vec<Proc> = self.members(&pick).into_iter().cloned().collect();
        if ps.is_empty() {
            self.picked = None;
            return None;
        }
        let refs: Vec<&Proc> = ps.iter().collect();
        let (s, first) = (sums(&refs), lead(&refs).clone());
        let (icon, has_icon) = self.icon(&first);
        let sum = |f: fn(&Series) -> &VecDeque<f32>| {
            let all: Vec<&VecDeque<f32>> = ps.iter().filter_map(|p| self.series.get(&(p.pid, p.create))).map(f).collect();
            let n = all.iter().map(|v| v.len()).max().unwrap_or(0);
            let mut out = vec![0.0; n];
            for v in all {
                for (i, x) in v.iter().enumerate() {
                    out[n - v.len() + i] += x;
                }
            }
            out
        };
        let (cpu, memory, vram) = (sum(|s| &s.cpu), sum(|s| &s.mem), sum(|s| &s.vram));
        let me = ps.iter().any(|p| p.pid == std::process::id());
        let locked = me || ps.iter().any(|p| p.critical);
        let is = |n: &str| first.exe.eq_ignore_ascii_case(n);
        let (level, verdict, why) = if me {
            (2, "This is AuraScope", "Close its window to end it.")
        } else if locked {
            (2, "Do not close", "Windows needs this to run. Ending it would sign you out or crash the PC.")
        } else if is("explorer.exe") {
            (1, "Close with care", "The taskbar and desktop disappear until Explorer starts again.")
        } else if is("MsMpEng.exe") {
            (1, "Close with care", "This is your virus protection. Windows normally protects it from being ended.")
        } else if is("svchost.exe") {
            (1, "Close with care", "This runs a Windows service. The feature it provides stops until the service restarts.")
        } else if first.kind == Kind::Windows {
            (1, "Close with care", "This is part of Windows. A feature may stop working until it restarts.")
        } else if ps.iter().any(|p| p.kind == Kind::App) {
            (0, "Safe to close", "Unsaved work in this app will be lost.")
        } else {
            (0, "Usually safe to close", "It runs in the background. An app that relies on it may lose a feature.")
        };
        let mut facts = vec![("PID", if ps.len() > 6 { format!("{} processes", ps.len()) } else { ps.iter().map(|p| p.pid.to_string()).collect::<Vec<_>>().join(", ") })];
        if s.vram > VRAM_SHOWN {
            let main = ps.iter().max_by(|a, b| a.vram.total_cmp(&b.vram)).map_or(0, |p| p.gpu_idx);
            facts.push(("GPU", format!("{} on {}", if s.gpu < 0.05 { "0%".into() } else { pct(s.gpu) }, self.gpus.get(main).map_or("GPU", |g| &g.name))));
        }
        let parent = self.procs.iter().find(|p| p.pid == first.ppid && p.create <= first.create);
        facts.push(("Started by", parent.map_or("A program that has closed".into(), |p| p.name.to_string())));
        facts.push(("Network", if s.net.is_some() { format!("{} since it opened", mem(s.net_total)) } else { "Needs administrator rights".into() }));
        facts.push(("Threads", ps.iter().map(|p| p.threads).sum::<u32>().to_string()));
        let facts: Vec<Fact> = facts.into_iter().map(|(k, v)| Fact { key: k.into(), value: v.into() }).collect();
        let old = self.main.get_detail().facts;
        let k = self.scale();
        let draw = |v: &[f32], floor: f32, unit| plot(&[(v, graph::ACCENT)], ceiling(v, floor), (280.0, 46.0), k, unit, Clock::Processes);
        Some(Detail {
            name: first.name.as_ref().into(),
            exe: first.exe.as_ref().into(),
            letter: letter(&first.name),
            icon,
            has_icon,
            verdict: verdict.into(),
            level,
            why: why.into(),
            locked,
            suspended: ps.iter().all(|p| p.suspended),
            confirm: self.confirm,
            can_restart: !locked && ps.iter().all(|p| p.exe.eq_ignore_ascii_case("explorer.exe")),
            cpu: pct(s.cpu),
            mem: mem(s.mem),
            vram: mem(s.vram),
            has_vram: s.vram > VRAM_SHOWN,
            cpu_graph: draw(&cpu, 5.0, Unit::Percent),
            mem_graph: draw(&memory, 20.0, Unit::Mebibytes),
            vram_graph: draw(&vram, 20.0, Unit::Mebibytes),
            facts: renew(old, facts),
            location: first.info.as_ref().map_or_else(Default::default, |i| i.path.as_str().into()),
        })
    }

    fn meters(&self) -> Vec<Meter> {
        let Some(t) = self.totals.back() else { return Vec::new() };
        let hist = |f: &dyn Fn(&Totals) -> f64| self.totals.iter().map(|t| f(t) as f32).collect::<Vec<f32>>();
        let busiest = |t: &Totals| t.gpu.iter().map(|g| g.0).fold(0.0, f32::max) as f64;
        let vram_all: f64 = self.gpus.iter().map(|g| g.vram).sum();
        let vram = |t: &Totals| t.gpu.iter().map(|g| g.1).sum::<f64>();
        let disk = |t: &Totals| t.disk.iter().sum::<f64>();
        let strip = self.mini.get_strip();
        let mini = (self.mini.get_graph_w(), self.mini.get_graph_h());
        let draw = |v: &[f32], max: f32, unit| if self.compact { self.graph(v, max, mini.0, mini.1, unit) } else if self.page == 2 { self.graph(v, max, 58.0, 32.0, unit) } else { Plot::default() };
        let small = |v: &[f32], max: f32, unit| self.graph(v, max, self.mini.get_part_w(), self.mini.get_part_h(), unit);
        let some = |n: usize, one: &str, many: &str| if n == 1 { slint::format!("1 {one}") } else { slint::format!("{n} {many}") };
        // Shared by the drives, and by down and up, so their graphs can be compared.
        let peak = |f: &dyn Fn(&Totals) -> f64, floor: f64| ceiling(&hist(f), floor as f32);
        let cpu = |t: &Totals| avg(&t.cpu) as f64;
        let net = |t: &Totals| t.down + t.up;
        let disk_top = peak(&|t| t.disk.iter().copied().fold(0.0, f64::max), 5.0 * MIB);
        let net_top = peak(&|t| t.down.max(t.up), 125_000.0);
        let mut out = vec![
            Meter { label: "CPU".into(), sub: some(t.cpu.len(), "thread", "threads"), value: pct(cpu(t) as f32), fill: cpu(t) as f32 / 100.0, graph: draw(&hist(&cpu), 100.0, Unit::Percent), ..Default::default() },
            Meter { label: "Memory".into(), sub: slint::format!("{} of {}", mem(t.mem_used), mem(t.mem_total)), value: pct((t.mem_used / t.mem_total * 100.0) as f32), fill: (t.mem_used / t.mem_total) as f32, graph: draw(&hist(&|t| t.mem_used), t.mem_total as f32, Unit::Memory), ..Default::default() },
            Meter { label: "GPU".into(), sub: some(self.gpus.len(), "card", "cards"), value: pct(busiest(t) as f32), fill: busiest(t) as f32 / 100.0, graph: draw(&hist(&busiest), 100.0, Unit::Percent), ..Default::default() },
            Meter { label: "VRAM".into(), sub: slint::format!("{} of {}", mem(vram(t)), mem(vram_all)), value: mem(vram(t)), fill: (vram(t) / vram_all.max(1.0)) as f32, graph: draw(&hist(&vram), vram_all as f32, Unit::Memory), ..Default::default() },
            Meter { label: "Disk".into(), sub: some(t.disk.len(), "drive", "drives"), value: bytes(disk(t)), fill: (disk(t) as f32 / peak(&disk, 20.0 * MIB)).min(1.0), graph: draw(&hist(&disk), peak(&disk, 5.0 * MIB), Unit::Disk), ..Default::default() },
            Meter { label: "Network".into(), value: bits(net(t)), fill: (net(t) as f32 / peak(&net, 1_250_000.0)).min(1.0), graph: draw(&hist(&net), peak(&net, 125_000.0), Unit::Network), ..Default::default() },
        ];
        if !self.compact {
            return out;
        }
        for m in &mut out {
            (m.lead, m.lead_value) = (m.label.clone(), m.value.clone());
        }
        let each = |f: &dyn Fn(&Totals) -> f64| ModelRc::new(VecModel::from(hist(f)));
        let card = |t: &Totals, i: usize| t.gpu.get(i).copied().unwrap_or_default();
        // Two cards get a line each.
        if let ([a, b], [x, y]) = (&self.gpus[..], &t.gpu[..]) {
            let m = &mut out[2];
            (m.lead, m.lead_value, m.sub, m.sub_value, m.even) = ("GPU 0".into(), pct(x.0), "GPU 1".into(), pct(y.0), true);
            (m.first, m.second) = (each(&|t| card(t, 0).0 as f64), each(&|t| card(t, 1).0 as f64));
            let of = |used: f64, all: f64| slint::format!("{} of {}", mem(used), mem(all));
            let m = &mut out[3];
            (m.lead, m.lead_value, m.sub, m.even) = (of(x.1, a.vram), "".into(), of(y.1, b.vram), true);
            (m.first, m.second) = (each(&|t| card(t, 0).1), each(&|t| card(t, 1).1));
        }
        if let Some((i, v)) = top_drive(&t.disk) {
            if let Some(d) = self.disks.get(i) {
                out[4].sub_value = slint::format!("{} {}", drive_letters(d), bytes(v));
            }
        }
        let m = &mut out[5];
        (m.lead_value, m.sub_value, m.even) = (slint::format!("↓ {}", bits(t.down)), slint::format!("↑ {}", bits(t.up)), true);
        (m.first, m.second, m.arrows) = (each(&|t| t.down), each(&|t| t.up), true);
        if self.open < 0 {
            return out;
        }
        let part = |name: SharedString, value: SharedString, graph: Plot| Part { name, value, graph };
        let parts: Vec<Part> = match self.open {
            0 => (0..t.cpu.len()).map(|i| part(slint::format!("{i}"), pct(t.cpu[i]), small(&hist(&|t| t.cpu.get(i).copied().unwrap_or(0.0) as f64), 100.0, Unit::Percent))).collect(),
            1 => vec![
                part("Cached".into(), mem(t.cached), small(&hist(&|t| t.cached), t.mem_total as f32, Unit::Memory)),
                part("Committed".into(), mem(t.committed), small(&hist(&|t| t.committed), t.commit_limit as f32, Unit::Memory)),
            ],
            2 => self.gpus.iter().enumerate().map(|(i, g)| part(g.name.as_str().into(), pct(t.gpu[i].0), small(&hist(&|t| t.gpu[i].0 as f64), 100.0, Unit::Percent))).collect(),
            3 => self.gpus.iter().enumerate().map(|(i, g)| part(g.name.as_str().into(), mem(t.gpu[i].1), small(&hist(&|t| t.gpu[i].1), g.vram as f32, Unit::Memory))).collect(),
            4 => self
                .disks
                .iter()
                .enumerate()
                .map(|(i, d)| {
                    let name = if d.letters.is_empty() { slint::format!("Disk {}", d.index) } else { d.letters.as_str().into() };
                    let name = if strip { name } else { slint::format!("{name} {}", d.media.split(' ').next().unwrap_or("")) };
                    let v = hist(&|t| t.disk.get(i).copied().unwrap_or(0.0));
                    part(name, bytes(t.disk.get(i).copied().unwrap_or(0.0)), small(&v, disk_top, Unit::Disk))
                })
                .collect(),
            _ => vec![part("Down".into(), bits(t.down), small(&hist(&|t| t.down), net_top, Unit::Network)), part("Up".into(), bits(t.up), small(&hist(&|t| t.up), net_top, Unit::Network))],
        };
        let m = &mut out[self.open as usize];
        m.open = true;
        m.cols = if self.open == 0 { 4 } else { 2 };
        m.parts = renew(self.mini.get_parts(), parts);
        out
    }

    fn note_totals(&mut self, t: Totals) {
        push(&mut self.totals, t);
        CLOCKS.with_borrow_mut(|c| push(&mut c[Clock::Pc as usize], Instant::now()));
    }

    fn take(&mut self, s: Snapshot, gpus: Arc<Vec<Gpu>>, disks: Arc<Vec<Disk>>, settled: bool) {
        if disks.len() != self.disks.len() {
            // A drive came or went, so older readings no longer line up with the list.
            self.totals.iter_mut().for_each(|t| t.disk.clear());
        }
        (self.gpus, self.disks) = (gpus, disks);
        if !settled {
            self.totals.pop_back();
            CLOCKS.with_borrow_mut(|c| c[Clock::Pc as usize].pop_back());
        }
        self.note_totals(s.totals);
        if let Some(procs) = s.procs {
            if settled {
                CLOCKS.with_borrow_mut(|c| push(&mut c[Clock::Processes as usize], Instant::now()));
                for p in &procs {
                    let s = self.series.entry((p.pid, p.create)).or_default();
                    push(&mut s.cpu, p.cpu);
                    push(&mut s.mem, (p.mem / MIB) as f32);
                    push(&mut s.vram, (p.vram / MIB) as f32);
                    push(&mut s.net, p.net.unwrap_or(0.0) as f32);
                    if let Some((d, u)) = p.split {
                        push(&mut s.down, d as f32);
                        push(&mut s.up, u as f32);
                    }
                }
                if self.series.len() > procs.len() {
                    let alive: HashSet<Id> = procs.iter().map(|p| (p.pid, p.create)).collect();
                    self.series.retain(|id, _| alive.contains(id));
                }
            }
            self.groups = group(&procs);
            if settled {
                self.net.note(&procs, &self.groups);
            }
            self.procs = procs;
        }
        if let Some(c) = s.conns {
            self.net.take(c);
        }
        self.show();
    }

    fn show(&mut self) {
        self.dress();
        let meters = self.meters();
        if self.compact {
            let open = meters.iter().find(|m| m.open);
            self.mini.set_open(if open.is_some() { self.open } else { -1 });
            self.mini.set_part_count(open.map_or(0, |m| m.parts.row_count() as i32));
            self.mini.set_part_cols(open.map_or(1, |m| m.cols));
            self.mini.set_parts(open.map_or_else(Default::default, |m| m.parts.clone()));
            sync_model(&self.mini.get_meters(), meters, |m| self.mini.set_meters(m));
            return;
        }
        sync_model(&self.main.get_meters(), meters, |m| self.main.set_meters(m));
        self.main.set_process_count(self.procs.len() as i32);
        match self.page {
            1 => return self.show_connections(),
            2 => return self.show_performance(),
            lists::SERVICES => return self.load_lists(false),
            lists::STARTUP => return self.show_lists(),
            _ => {}
        }
        let rows = self.build();
        sync(&self.rows, rows);
        if let Some(t) = self.totals.back() {
            let gpu = t.gpu.iter().map(|g| g.0).fold(0.0, f32::max);
            let (load, vram) = gpu_parts(gpu, t.gpu.iter().map(|g| g.1).sum());
            let totals: Vec<SharedString> = vec![
                pct(avg(&t.cpu)),
                pct((t.mem_used / t.mem_total * 100.0) as f32),
                load,
                bytes(self.procs.iter().map(|p| p.io).sum()),
                bits(t.down + t.up),
                vram,
            ];
            sync_model(&self.main.get_totals(), totals, |m| self.main.set_totals(m));
        }
        let (text, link) = match self.busiest() {
            Some((_, name, cpu)) if cpu >= 15.0 => (slint::format!("{name} is using {cpu:.0}% of your processor."), "Look closer"),
            Some(_) => ("Nothing is straining your PC.".into(), "See the busiest"),
            None => ("".into(), ""),
        };
        self.main.set_verdict(text);
        self.main.set_verdict_link(link.into());
        self.show_detail();
    }

    /// Showing a window can create it anew, so this looks for a handle it has not seen yet.
    fn dress(&mut self) {
        let Some(h) = hwnd(if self.compact { self.mini.window() } else { self.main.window() }) else { return };
        if h == self.dressed {
            return;
        }
        self.dressed = h;
        if !self.compact {
            HWND.store(h, Relaxed);
        }
        // Dark frame and rounded corners.
        for (attr, value) in [(20u32, 1u32), (33, 2)] {
            unsafe { DwmSetWindowAttribute(h as _, attr as _, (&value as *const u32).cast(), 4) };
        }
        if !self.compact {
            self.place_controls();
            frame::take_over(h, |maximized, hot| {
                let _ = slint::invoke_from_event_loop(move || {
                    with(|a| {
                        a.main.set_zoomed(maximized);
                        a.main.set_max_hot(hot);
                    })
                });
            }, || {
                let _ = slint::invoke_from_event_loop(|| enter_compact(-1));
            }, || {
                // Takes the keyboard from the search box, so that Space pauses again.
                let _ = slint::invoke_from_event_loop(|| {
                    if let Some(main) = windows().and_then(|w| w.0.upgrade()) {
                        main.invoke_rest();
                    }
                });
            });
        } else {
            frame::add_edges(h);
        }
    }

    /// Tells the frame where the search box and name are; the rest of the bar drags.
    fn place_controls(&self) {
        let (m, k) = (&self.main, self.main.window().scale_factor());
        frame::set_controls([m.get_search_from(), m.get_search_to(), m.get_logo_to()].map(|v| (v * k) as i32));
    }

    fn go(&mut self, page: i32) {
        self.query.clear();
        self.main.invoke_clear_search();
        self.open_page(page);
    }

    fn open_page(&mut self, page: i32) {
        self.page = page;
        self.hold = false;
        self.ranks.clear();
        self.main.set_page(page);
        let _ = self.tx.send(Cmd::Conns(page == 1));
        self.main.set_message("".into());
        if page >= lists::STARTUP {
            self.open_lists();
        }
        self.show();
    }

    fn show_detail(&mut self) {
        let d = self.detail();
        self.main.set_has_detail(d.is_some());
        if let Some(d) = d {
            self.main.set_detail(d);
        }
    }

    fn busiest(&self) -> Option<(Pick, String, f32)> {
        let mut by: HashMap<&str, Vec<&Proc>> = HashMap::new();
        for p in &self.procs {
            by.entry(self.groups.get(&(p.pid, p.create))?).or_default().push(p);
        }
        by.into_iter()
            .map(|(k, ps)| (sums(&ps).cpu, k, ps))
            .max_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(cpu, k, ps)| (if ps.len() > 1 { Pick::Group(k.into()) } else { Pick::One((ps[0].pid, ps[0].create)) }, lead(&ps).name.to_string(), cpu))
    }

    fn act(&mut self, what: Action) {
        let Some(pick) = self.picked.clone() else { return };
        let ps = self.members(&pick);
        if ps.is_empty() || ps.iter().any(|p| p.critical || p.pid == std::process::id()) {
            return;
        }
        let name = lead(&ps).name.to_string();
        let targets: Vec<Id> = ps.iter().map(|p| (p.pid, p.create)).collect();
        let results: Vec<_> = targets.iter().map(|(pid, create)| sys::act(*pid, *create, what)).collect();
        let failed = results.iter().filter(|r| r.is_err()).count();
        let done = match what {
            Action::End => "ended",
            Action::Suspend => "suspended",
            Action::Resume => "resumed",
        };
        let msg = match results.into_iter().find_map(Result::err) {
            None => format!("{name} {done}"),
            // Closing a main process often takes its helpers along before we reach them.
            Some(_) if what == Action::End && failed < targets.len() => format!("{name} ended"),
            Some(e) => format!("{name} was not {done}. {e}"),
        };
        self.main.set_message(msg.into());
        self.confirm = false;
        let _ = self.tx.send(Cmd::Now);
    }

    /// Only offered for Windows Explorer.
    fn restart(&mut self) {
        let Some(pick) = self.picked.clone() else { return };
        if !self.main.get_detail().can_restart {
            return;
        }
        let ps = self.members(&pick);
        let name = lead(&ps).name.to_string();
        let targets: Vec<Id> = ps.iter().map(|p| (p.pid, p.create)).collect();
        self.confirm = false;
        self.main.set_message(slint::format!("Restarting {name}…"));
        std::thread::spawn(move || {
            let msg = match sys::restart_explorer(&targets) {
                Ok(()) => slint::format!("{name} restarted"),
                Err(e) => slint::format!("{name} was not restarted. {e}"),
            };
            let _ = slint::invoke_from_event_loop(move || {
                with(|a| {
                    a.main.set_message(msg);
                    let _ = a.tx.send(Cmd::Now);
                })
            });
        });
    }
}

/// Changes only the rows that differ, so unchanged parts of the window are not redrawn.
fn sync<T: Clone + PartialEq + 'static>(model: &VecModel<T>, new: Vec<T>) {
    while model.row_count() > new.len() {
        model.remove(model.row_count() - 1);
    }
    for (i, v) in new.into_iter().enumerate() {
        match model.row_data(i) {
            Some(old) if old == v => {}
            Some(_) => model.set_row_data(i, v),
            None => model.push(v),
        }
    }
}

fn sync_model<T: Clone + PartialEq + 'static>(model: &ModelRc<T>, new: Vec<T>, set: impl FnOnce(ModelRc<T>)) {
    match model.as_any().downcast_ref::<VecModel<T>>() {
        Some(m) => sync(m, new),
        None => set(ModelRc::new(VecModel::from(new))),
    }
}

fn read_loop(rx: Receiver<Cmd>) {
    let mut c = Collector::new();
    let (mut every, mut paused, mut list, mut conns) = (Duration::from_millis(1000), false, true, false);
    let mut due = Instant::now() + Duration::from_millis(120);
    loop {
        let cmd = if paused { rx.recv().map_err(|_| RecvTimeoutError::Disconnected) } else { rx.recv_timeout(due.saturating_duration_since(Instant::now())) };
        // Two readings very close together would give wild rates.
        let soon = Instant::now() + Duration::from_millis(150);
        match cmd {
            Ok(Cmd::Every(d)) => {
                every = d;
                due = due.min(Instant::now() + d);
            }
            Ok(Cmd::Pause(p)) => {
                paused = p;
                due = soon;
            }
            Ok(Cmd::List(l)) => {
                list = l;
                due = soon;
            }
            Ok(Cmd::Conns(c)) => {
                conns = c;
                due = due.min(soon);
            }
            Ok(Cmd::Now) => {
                due = due.min(soon);
                if paused {
                    std::thread::sleep(Duration::from_millis(150));
                    send(&mut c, true, conns, true);
                }
            }
            Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {
                let hidden = background::HIDDEN.load(Relaxed) || list && unsafe { IsIconic(HWND.load(Relaxed) as _) } != 0;
                send(&mut c, list && !hidden, conns && list && !hidden, !hidden);
                due = Instant::now() + if c.pending && list && !hidden { Duration::from_millis(100) } else { every };
            }
        }
    }
}

fn send(c: &mut Collector, list: bool, conns: bool, visible: bool) {
    let s = c.snapshot(list, conns);
    let (gpus, disks, settled) = (c.gpus.clone(), c.disks.clone(), !(c.pending && list));
    let _ = slint::invoke_from_event_loop(move || {
        with(|a| {
            if visible {
                // A reading taken just before a switch may lack the process list; the next one has it.
                a.take(s, gpus, disks, settled);
            } else {
                a.note_totals(s.totals);
            }
            a.show_tray();
        })
    });
}

fn hwnd(w: &slint::Window) -> Option<isize> {
    let h = w.window_handle();
    match h.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

impl App {
    /// Remembers the size the user gave the compact window.
    fn note_size(&mut self) {
        if self.compact && self.mini.window().is_visible() {
            let w = self.mini.window();
            if w.size().height == self.squeezed {
                return;
            }
            self.sizes[self.mini.get_strip() as usize] = Some((w.size().width as f32 / w.scale_factor(), self.mini.get_grow()));
        }
    }
}

/// Changes what the compact window shows and gives it a size to match.
fn reshape(change: impl FnOnce(&mut App)) {
    let mut to = None;
    with(|a| {
        a.note_size();
        change(a);
        a.show();
        let (w, grow) = a.sizes[a.mini.get_strip() as usize].unwrap_or((a.mini.get_wide(), 1.0));
        let (k, at) = (a.scale(), a.mini.window().position());
        let wanted = ((47.0 + (a.mini.get_tall() - 47.0) * grow) * k).round() as u32;
        let (top, bottom) = hwnd(a.mini.window()).map_or((i32::MIN / 2, i32::MAX / 2), frame::screen);
        let (y, h) = fit(at.y, wanted, top, bottom);
        a.squeezed = if h < wanted { h } else { 0 };
        to = Some((slint::PhysicalSize::new((w * k).round() as u32, h), slint::PhysicalPosition::new(at.x, y), y != at.y));
    });
    // Resizing calls back into the app, so this waits until `with` is done.
    if let (Some((size, at, moved)), Some(mini)) = (to, windows().and_then(|w| w.1.upgrade())) {
        mini.window().set_size(size);
        if moved {
            mini.window().set_position(at);
        }
    }
}

/// Where a window of height `h` at `y` has to go to stay between `top` and `bottom`.
fn fit(y: i32, h: u32, top: i32, bottom: i32) -> (i32, u32) {
    let h = h.min((bottom - top) as u32);
    (y.min(bottom - h as i32).max(top), h)
}

fn enter_compact(open: i32) {
    with(|a| {
        a.compact = true;
        if open >= 0 {
            a.open = open;
        }
        a.show();
        let _ = a.tx.send(Cmd::List(false));
    });
    if let Some((main, mini)) = windows().and_then(|(a, b)| Some((a.upgrade()?, b.upgrade()?))) {
        let at = main.window().position();
        let _ = mini.show();
        let _ = main.hide();
        mini.invoke_rest();
        mini.window().set_position(slint::PhysicalPosition::new(at.x + 40, at.y + 40));
        reshape(|_| {});
        // The window's handle may be new.
        slint::Timer::single_shot(Duration::ZERO, || with(App::dress));
    }
}

fn leave_compact() {
    with(|a| {
        a.note_size();
        a.compact = false;
        a.show();
        let _ = a.tx.send(Cmd::List(true));
    });
    if let Some((main, mini)) = windows().and_then(|(a, b)| Some((a.upgrade()?, b.upgrade()?))) {
        let _ = main.show();
        let _ = mini.hide();
        main.invoke_rest();
        with(App::dress);
    }
}

pub fn run() -> Result<(), slint::PlatformError> {
    let args: Vec<String> = std::env::args().collect();
    if background::hand_over(&args) {
        return Ok(());
    }
    let (main, mini) = (MainWindow::new()?, CompactWindow::new()?);
    let (tx, rx) = channel();
    let rows = Rc::new(VecModel::default());
    main.set_rows(ModelRc::from(rows.clone()));
    main.set_interval(SPEEDS[1].1.into());
    main.set_sort_col(2);
    main.set_sort_down(true);

    main.on_pick(|k| with(|a| {
        a.picked = Pick::parse(&k);
        a.confirm = false;
        a.show();
    }));
    main.on_toggle(|k| with(|a| {
        if !a.toggled.remove(k.as_str()) {
            a.toggled.insert(k.into());
        }
        a.show();
    }));
    main.on_sort(|c| with(|a| {
        (a.sort, a.down) = next_sort(a.sort, a.down, c);
        let c = a.sort;
        a.ranks.clear();
        a.main.set_sort_col(c);
        a.main.set_sort_down(a.down);
        a.show();
    }));
    main.on_set_view(|v| with(|a| {
        a.view = v;
        a.toggled.clear();
        a.ranks.clear();
        a.main.set_view_mode(v);
        a.show();
    }));
    main.on_searched(|q| with(|a| {
        a.query = q.into();
        a.ranks.clear();
        // There is nothing to search on the Performance page, so look among the processes.
        match a.page {
            2 => a.open_page(0),
            p if p >= lists::STARTUP => a.show_lists(),
            _ => a.show(),
        }
    }));
    main.on_hovering(|h| with(|a| a.hold = h));
    main.on_look_closer(|| with(|a| {
        a.picked = a.busiest().map(|b| b.0);
        a.confirm = false;
        a.show();
    }));
    main.on_close_detail(|| with(|a| {
        a.picked = None;
        a.show();
    }));
    main.on_suspend(|| with(|a| {
        let resume = a.main.get_detail().suspended;
        a.act(if resume { Action::Resume } else { Action::Suspend });
    }));
    main.on_restart(|| with(|a| a.restart()));
    main.on_end_task(|| with(|a| {
        if a.main.get_detail().level > 0 && !a.confirm {
            a.confirm = true;
            a.show_detail();
        } else {
            a.act(Action::End);
        }
    }));
    main.on_next_interval(|| with(|a| {
        a.speed = (a.speed + 1) % SPEEDS.len();
        a.main.set_interval(SPEEDS[a.speed].1.into());
        let _ = a.tx.send(Cmd::Every(Duration::from_millis(SPEEDS[a.speed].0)));
    }));
    main.on_pause(|| with(App::toggle_pause));
    mini.on_pause(|| with(App::toggle_pause));
    main.on_set_sign_in(|on| with(|a| a.set_sign_in(on)));
    main.on_set_keep(|on| with(|a| a.set_keep(on)));
    main.set_keep_in_tray(background::keeps_in_tray());
    main.set_at_sign_in(crate::startup::opens_at_sign_in());
    main.on_compact(enter_compact);
    main.on_perf_pick(|r| with(|a| {
        a.resource = r;
        a.main.set_perf_current(r);
        if a.page == 2 { a.show() } else { a.go(2) }
    }));
    main.on_perf_open_user(|k| with(|a| {
        a.picked = Pick::parse(&k);
        a.confirm = false;
        (a.sort, a.down) = (performance::column(a.resource), true);
        a.main.set_sort_col(a.sort);
        a.main.set_sort_down(true);
        a.go(0);
    }));
    main.on_go(|p| with(|a| a.go(p)));
    main.on_bar_moved(|| with(|a| a.place_controls()));
    main.on_minimize(|| frame::minimize(HWND.load(Relaxed)));
    // The mouse reaches this button through Windows; this is for the keyboard and screen readers.
    main.on_maximize(|| {
        let h = HWND.load(Relaxed) as _;
        unsafe { ShowWindow(h, if IsZoomed(h) != 0 { SW_RESTORE } else { SW_MAXIMIZE }) };
    });
    main.on_quit(background::close);
    main.on_net_pick(|k| with(|a| {
        a.net.picked = Some(k.into());
        a.show();
    }));
    main.on_net_close(|| with(|a| {
        a.net.picked = None;
        a.show();
    }));
    main.on_net_set_scope(|s| with(|a| {
        a.net.scope = s;
        a.main.set_net_scope(s);
        a.ranks.clear();
        a.show();
    }));
    main.on_net_sort_by(|c| with(|a| {
        a.net.down = if a.net.sort == c { !a.net.down } else { c > 0 };
        a.net.sort = c;
        a.ranks.clear();
        a.main.set_net_sort(c);
        a.main.set_net_sort_down(a.net.down);
        a.show();
    }));
    main.on_net_show_process(|| with(|a| {
        a.picked = a.picked_connection();
        a.confirm = false;
        a.go(0);
    }));
    main.on_net_unlock(|| {
        // Windows asks the user on its own screen, so this waits on another thread.
        let page = APP.with(|a| a.borrow().as_ref().map_or(0, |a| a.page));
        std::thread::spawn(move || {
            let started = sys::start_as_admin(match page {
                lists::STARTUP => "--new --startup",
                lists::SERVICES => "--new --services",
                _ => "--new --connections",
            });
            let _ = slint::invoke_from_event_loop(move || {
                if started {
                    let _ = slint::quit_event_loop();
                } else {
                    with(|a| a.main.set_message("Still running without administrator rights.".into()));
                }
            });
        });
    });
    main.on_list_act(|k| with(|a| a.list_act(&k)));
    main.on_list_set_scope(|s| with(|a| a.set_list_scope(s)));
    let list_rows = Rc::new(VecModel::default());
    main.set_list_rows(ModelRc::from(list_rows.clone()));
    main.set_admin(sys::is_admin());
    let net_rows = Rc::new(VecModel::default());
    main.set_net_rows(ModelRc::from(net_rows.clone()));

    mini.on_restore(leave_compact);
    mini.on_pin(|| with(|a| a.mini.set_pinned(!a.mini.get_pinned())));
    mini.on_flip(|| reshape(|a| a.mini.set_strip(!a.mini.get_strip())));
    mini.on_expand(|i| reshape(|a| a.open = if a.open == i { -1 } else { i }));
    // Draws the graphs at their new size.
    mini.on_resized(|| with(|a| if a.compact { a.show() }));
    main.global::<Read>().on_value(say);
    main.global::<Read>().on_ago(taken);
    mini.global::<Read>().on_value(say);
    mini.global::<Read>().on_ago(taken);
    main.on_open_location(|p| {
        std::thread::spawn(move || {
            if !sys::show_in_folder(&p) {
                let _ = slint::invoke_from_event_loop(move || with(|a| a.main.set_message(slint::format!("{p} could not be found."))));
            }
        });
    });
    main.on_copy_location(|p| with(|a| a.main.set_message(if sys::copy_text(&p) { "Location copied." } else { "The clipboard is busy. Try again." }.into())));
    let weak = mini.as_weak();
    mini.on_move(move |dx, dy| {
        if let Some(w) = weak.upgrade() {
            let (k, at) = (w.window().scale_factor(), w.window().position());
            w.window().set_position(slint::PhysicalPosition::new(at.x + (dx * k) as i32, at.y + (dy * k) as i32));
        }
    });
    for w in [main.window(), mini.window()] {
        w.on_close_requested(|| {
            let _ = slint::invoke_from_event_loop(background::close);
            slint::CloseRequestResponse::KeepWindowShown
        });
    }

    // At sign-in only the icon appears.
    if args.iter().any(|a| a == "--tray") {
        background::HIDDEN.store(true, Relaxed);
    } else {
        main.show()?;
    }
    APP.set(Some(App {
        main, mini, tx, rows,
        gpus: Arc::default(), disks: Arc::default(), procs: Vec::new(), groups: HashMap::new(), totals: VecDeque::new(), series: HashMap::new(), icons: HashMap::new(),
        view: 0, sort: 2, down: true, query: String::new(), toggled: HashSet::new(), hold: false, ranks: HashMap::new(), dressed: 0, picked: None, confirm: false, speed: 1, paused: false, compact: false, open: -1, sizes: [None; 2], squeezed: 0, page: 0, net: NetPage::new(net_rows), lists: Lists::new(list_rows), keep: background::keeps_in_tray(), resource: 0, machine: sys::machine(),
    }));
    let reader = std::thread::spawn(move || read_loop(rx));
    if let Some(p) = background::page_argument(&args) {
        with(|a| a.go(p));
    }
    background::start();
    // Before the first reading arrives, so the native title bar is not seen.
    slint::Timer::single_shot(Duration::ZERO, || with(App::dress));
    slint::run_event_loop_until_quit()?;
    crate::tray::stop();
    APP.set(None);
    // Lets it stop the network trace, which would outlive this program.
    let _ = reader.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(pid: u32, ppid: u32, create: i64, exe: &str) -> Proc {
        let info = sys::ExeInfo { path: format!("C:\\Apps\\{exe}"), title: exe.into(), in_windows: false, icon: None };
        Proc { pid, ppid, create, exe: exe.into(), name: exe.into(), info: Some(Arc::new(info)), kind: Kind::Background, critical: false, suspended: false, threads: 1, cpu: 1.0, mem: MIB, io: 0.0, net: None, net_total: 0.0, split: None, gpu: 0.0, vram: 0.0, gpu_idx: 0 }
    }

    #[test]
    fn reads_graphs_aloud() {
        assert_eq!(say(Unit::Percent as i32, 42.4, 0.0, false), "42%");
        assert_eq!(say(Unit::Mebibytes as i32, 300.0, 0.0, false), mem(300.0 * MIB));
        assert_eq!(say(Unit::Disk as i32, 0.0, 20.0 * MIB as f32, true), "Read 0, write 20 MB/s");
        assert_eq!([0, 1, 59, 60, 95].map(seconds_ago), ["now", "1 s ago", "59 s ago", "1 min ago", "1 min 35 s ago"]);
        let now = Instant::now();
        CLOCKS.with_borrow_mut(|c| c[0] = (0..3).map(|i| now + Duration::from_secs(i * 5)).collect());
        assert_eq!([taken(0, 0), taken(0, 2), taken(0, 3)], ["now", "10 s ago", ""]);
    }

    #[test]
    fn compact_window_stays_on_screen() {
        assert_eq!(fit(100, 300, 0, 1000), (100, 300));
        assert_eq!(fit(800, 300, 0, 1000), (700, 300));
        assert_eq!(fit(800, 1300, 40, 1000), (40, 960));
    }

    #[test]
    fn finds_the_busiest_drive() {
        assert_eq!([top_drive(&[]), top_drive(&[0.0, 0.0]), top_drive(&[1.0, 5.0, 2.0])], [None, Some((0, 0.0)), Some((1, 5.0))]);
        let named = |letters: &str| drive_letters(&Disk { index: 3, letters: letters.into(), media: "", model: String::new(), total: 0.0, free: 0.0 });
        assert_eq!([named("C:"), named("C: D: E:"), named("")], ["C:/", "C:/ +2", "Disk 3"]);
    }

    #[test]
    fn headings_sort() {
        assert_eq!([next_sort(2, true, 4), next_sort(4, true, 4), next_sort(4, false, 5), next_sort(5, true, 5), next_sort(5, false, 4)], [(4, true), (4, false), (5, true), (5, false), (4, true)]);
        assert_eq!([next_sort(5, true, 3), next_sort(3, true, 3), next_sort(3, true, 0)], [(3, true), (3, false), (0, false)]);
    }

    #[test]
    fn renews_lists_in_place() {
        let a = renew(ModelRc::default(), vec![1, 2]);
        let b = renew(a.clone(), vec![1, 3, 4]);
        assert!(a == b && b.iter().eq([1, 3, 4]));
    }

    #[test]
    fn formats_figures() {
        assert_eq!(mem(512.0 * MIB), "512 MB");
        assert_eq!(mem(2048.0 * MIB), "2.0 GB");
        assert_eq!(pct(0.01), "0");
        assert_eq!(pct(43.6), "44%");
        assert_eq!(bits(1_250_000.0), "10 Mbps");
        assert_eq!(gpu_text(50.0, 2048.0 * MIB), "50% / 2.0 GB");
        assert_eq!(gpu_text(3.0, 9.0 * MIB), "3.0%");
    }

    #[test]
    fn groups_programs_and_hosted_web_views() {
        let ps = [proc(1, 0, 1, "host.exe"), proc(2, 1, 2, "msedgewebview2.exe"), proc(3, 2, 3, "msedgewebview2.exe"), proc(4, 0, 1, "svchost.exe"), proc(5, 0, 1, "svchost.exe")];
        let g = group(&ps);
        assert_eq!(g[&(3, 3)], g[&(1, 1)]);
        assert_ne!(g[&(4, 1)], g[&(5, 1)]);
    }

    #[test]
    fn keys_round_trip() {
        for p in [Pick::Group("c:\\a b.exe".into()), Pick::One((12, 99))] {
            assert!(Pick::parse(&p.key()) == Some(p));
        }
    }
}
