//! Reads live process and hardware figures from Windows. No UI code here.
use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::net::IpAddr;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::net::{self, Conn, Names, Trace};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::NetworkManagement::IpHelper::{FreeMibTable, GetIfTable2, MIB_IF_TABLE2};
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Performance::*;
use windows_sys::Win32::System::ProcessStatus::{GetPerformanceInfo, PERFORMANCE_INFORMATION};
use windows_sys::Win32::System::Services::*;
use windows_sys::Win32::System::SystemInformation::{GetSystemFirmwareTable, GetTickCount64, GetWindowsDirectoryW, GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// Missing from windows-sys: allow readings above 100%.
const PDH_FMT_NOCAP100: u32 = 0x8000;

#[link(name = "ntdll")]
extern "system" {
    fn NtQuerySystemInformation(class: i32, buf: *mut c_void, len: u32, ret: *mut u32) -> i32;
    fn NtSuspendProcess(h: HANDLE) -> i32;
    fn NtResumeProcess(h: HANDLE) -> i32;
}

/// SYSTEM_PROCESS_INFORMATION, with the fields the public headers leave as "Reserved".
#[repr(C)]
struct ProcInfo {
    next: u32,
    threads: u32,
    ws_private: i64,
    hard_faults: u32,
    threads_peak: u32,
    cycles: u64,
    create: i64,
    user: i64,
    kernel: i64,
    name_len: u16,
    name_max: u16,
    name: *const u16,
    priority: i32,
    pid: usize,
    ppid: usize,
    handles: u32,
    session: u32,
    key: usize,
    sizes_a: [usize; 2],
    page_faults: u32,
    sizes_b: [usize; 9],
    ops: [i64; 3],
    read: i64,
    write: i64,
    other: i64,
}

#[repr(C)]
struct ThreadInfo {
    times: [i64; 3],
    wait: u32,
    start: usize,
    id: [usize; 2],
    priority: [i32; 2],
    switches: u32,
    state: u32,
    reason: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CpuTimes {
    idle: i64,
    kernel: i64, // includes idle
    user: i64,
    dpc: i64,
    interrupt: i64,
    count: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    App,
    Background,
    Windows,
}

/// What we know about an executable file. Read once per path.
pub struct ExeInfo {
    pub path: String,
    pub title: String,
    pub in_windows: bool,
    /// 32x32 RGBA.
    pub icon: Option<Vec<u8>>,
}

#[derive(Clone)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    pub create: i64,
    pub exe: Arc<str>,
    pub name: Arc<str>,
    pub info: Option<Arc<ExeInfo>>,
    pub kind: Kind,
    pub critical: bool,
    pub suspended: bool,
    pub threads: u32,
    pub cpu: f32,
    pub mem: f64,
    pub io: f64,
    /// Bytes per second over the network. None if Windows will not tell us.
    pub net: Option<f64>,
    /// Network bytes since the process started.
    pub net_total: f64,
    /// `net` as down and up, while traced.
    pub split: Option<(f64, f64)>,
    pub gpu: f32,
    pub vram: f64,
    pub gpu_idx: usize,
}

#[derive(Clone, Copy, Default)]
pub struct DiskUse {
    pub read: f64,
    pub write: f64,
    /// Share of the time the drive was working, in percent.
    pub busy: f64,
}

#[derive(Clone, Default)]
pub struct Totals {
    pub cpu: Vec<f32>,
    pub mem_used: f64,
    pub mem_total: f64,
    pub cached: f64,
    pub committed: f64,
    pub commit_limit: f64,
    /// Load % and dedicated bytes, one per card.
    pub gpu: Vec<(f32, f64)>,
    /// Bytes per second, one per drive.
    pub disk: Vec<f64>,
    pub disk_use: Vec<DiskUse>,
    /// Processor clock in GHz, or 0 if unknown.
    pub speed: f64,
    pub processes: u32,
    pub threads: u32,
    /// The busiest network adapter and its link speed.
    pub adapter: Arc<str>,
    pub down: f64,
    pub up: f64,
}

pub struct Gpu {
    pub name: String,
    pub vram: f64,
    luid: (u32, u32),
}

pub struct Disk {
    pub index: u32,
    pub letters: String,
    pub media: &'static str,
    pub model: String,
    /// Bytes on the volumes that have a letter.
    pub total: f64,
    pub free: f64,
}

/// What the PC is made of. Read once.
pub struct Machine {
    pub cpu: String,
    pub memory: String,
}

pub struct Conns {
    pub list: Vec<Conn>,
    pub names: Arc<HashMap<IpAddr, String>>,
    /// Set when we have the rights to trace but Windows refused.
    pub error: Option<u32>,
}

/// Empty when `procs` was not asked for (compact mode does not need it).
pub struct Snapshot {
    pub totals: Totals,
    pub procs: Option<Vec<Proc>>,
    pub conns: Option<Conns>,
}

struct Known {
    create: i64,
    exe: Arc<str>,
    info: Option<Arc<ExeInfo>>,
    looked_up: bool,
    critical: bool,
    cpu_time: i64,
    io: i64,
    net: Option<u64>,
    net_rate: f64,
    net_moved: Option<Instant>,
}

pub struct Collector {
    pub gpus: Arc<Vec<Gpu>>,
    pub disks: Arc<Vec<Disk>>,
    /// ("\\device\\harddiskvolume3", "C:")
    drives: Vec<(String, String)>,
    buf: Vec<u64>,
    known: HashMap<u32, Known>,
    exes: HashMap<String, Arc<ExeInfo>>,
    services: HashMap<u32, Arc<str>>,
    services_age: u32,
    windir: String,
    last_procs: Option<Instant>,
    cpu_prev: Vec<CpuTimes>,
    net_prev: Option<(Instant, u64, u64)>,
    pdh: Pdh,
    admin: bool,
    trace: Option<Trace>,
    trace_error: Option<u32>,
    names: Names,
    base_ghz: f64,
    space_read: Option<Instant>,
    adapter: Arc<str>,
    names_out: Arc<HashMap<IpAddr, String>>,
    pub pending: bool,
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

pub unsafe fn from_wide(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut n = 0;
    while *p.add(n) != 0 {
        n += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
}

impl Collector {
    pub fn new() -> Self {
        let mut dir = [0u16; 260];
        let n = unsafe { GetWindowsDirectoryW(dir.as_mut_ptr(), 260) } as usize;
        let mut c = Collector {
            gpus: Arc::new(list_gpus()),
            disks: Arc::default(),
            drives: list_drives(),
            buf: vec![0; 64 * 1024],
            known: HashMap::new(),
            exes: HashMap::new(),
            services: HashMap::new(),
            services_age: u32::MAX,
            windir: String::from_utf16_lossy(&dir[..n]).to_lowercase() + "\\",
            last_procs: None,
            cpu_prev: Vec::new(),
            net_prev: None,
            pdh: Pdh::new(),
            admin: is_admin(),
            trace: None,
            trace_error: None,
            names: Names::default(),
            base_ghz: registry_number(CPU_KEY, "~MHz").unwrap_or(0) as f64 / 1000.0,
            space_read: None,
            adapter: "".into(),
            names_out: Arc::default(),
            pending: true,
        };
        c.pdh.collect();
        c.cpu();
        c.net();
        c
    }

    /// `want_conns` also turns the network trace on, if we have the rights for it.
    pub fn snapshot(&mut self, want_procs: bool, want_conns: bool) -> Snapshot {
        self.pdh.collect();
        let mut t = Totals { cpu: self.cpu(), ..Default::default() };
        memory(&mut t);
        (t.down, t.up) = self.net();
        t.adapter = self.adapter.clone();
        self.pdh.each(self.pdh.speed, |_, v| t.speed = self.base_ghz * v / 100.0);

        let mut drives: Vec<(u32, String, DiskUse)> = Vec::new();
        for (counter, set) in [
            (self.pdh.disk_read, (|d, v| d.read = v) as fn(&mut DiskUse, f64)),
            (self.pdh.disk_write, |d, v| d.write = v),
            (self.pdh.disk_idle, |d, v| d.busy = (100.0 - v).clamp(0.0, 100.0)),
        ] {
            self.pdh.each(counter, |name, v| {
                let Some(i) = disk_index(name) else { return };
                let at = drives.iter().position(|d| d.0 == i).unwrap_or_else(|| {
                    drives.push((i, name.split_once(' ').map_or("", |x| x.1).to_string(), DiskUse::default()));
                    drives.len() - 1
                });
                set(&mut drives[at].2, v);
            });
        }
        drives.sort_by_key(|d| d.0);
        let same = drives.iter().map(|d| (d.0, &d.1)).eq(self.disks.iter().map(|d| (d.index, &d.letters)));
        if !drives.is_empty() && (!same || self.space_read.is_none_or(|t| t.elapsed().as_secs() >= 60)) {
            self.space_read = Some(Instant::now());
            self.disks = Arc::new(
                drives
                    .iter()
                    .map(|(index, letters, _)| {
                        let (total, free) = space(letters);
                        let (media, model) = match self.disks.iter().find(|d| same && d.index == *index) {
                            Some(d) => (d.media, d.model.clone()),
                            None => disk_media(*index),
                        };
                        Disk { index: *index, letters: letters.clone(), media, model, total, free }
                    })
                    .collect(),
            );
        }
        t.disk = drives.iter().map(|d| d.2.read + d.2.write).collect();
        t.disk_use = drives.iter().map(|d| d.2).collect();

        // Each card is as busy as its busiest engine, which is how Task Manager reports it.
        let (gpus, pdh) = (&self.gpus, &mut self.pdh);
        let card = |l: (u32, u32)| gpus.iter().position(|g| g.luid == l);
        let mut engines: HashMap<(usize, u32), f64> = HashMap::new();
        let mut by_proc: HashMap<(u32, usize, u32), f64> = HashMap::new();
        pdh.each(pdh.engine, |name, v| {
            if v > 0.0 {
                if let Some((pid, luid, eng)) = parse_gpu(name) {
                    if let Some(g) = card(luid) {
                        *engines.entry((g, eng)).or_default() += v;
                        *by_proc.entry((pid, g, eng)).or_default() += v;
                    }
                }
            }
        });
        t.gpu = vec![(0.0, 0.0); gpus.len()];
        for ((g, _), v) in &engines {
            t.gpu[*g].0 = t.gpu[*g].0.max(v.min(100.0) as f32);
        }
        pdh.each(pdh.adapter_mem, |name, v| {
            if let Some(g) = parse_luid(name).and_then(card) {
                t.gpu[g].1 += v;
            }
        });

        // pid -> (load, bytes, card that holds most of it)
        let mut use_: HashMap<u32, (f32, f64, usize)> = HashMap::new();
        if want_procs {
            let mut most: HashMap<u32, f64> = HashMap::new();
            pdh.each(pdh.proc_mem, |name, v| {
                if v > 0.0 {
                    if let (Some(pid), Some(g)) = (parse_pid(name), parse_luid(name).and_then(card)) {
                        let u = use_.entry(pid).or_default();
                        u.1 += v;
                        let m = most.entry(pid).or_default();
                        if v > *m {
                            *m = v;
                            u.2 = g;
                        }
                    }
                }
            });
            for ((pid, g, _), v) in &by_proc {
                let u = use_.entry(*pid).or_insert((0.0, 0.0, *g));
                u.0 = u.0.max(v.min(100.0) as f32);
            }
        }
        if want_conns != self.trace.is_some() && self.admin {
            self.trace = None;
            if want_conns && self.trace_error.is_none() {
                match Trace::start() {
                    Ok(t) => self.trace = Some(t),
                    Err(e) => self.trace_error = Some(e),
                }
            }
        }
        let mut split = None;
        let conns = want_conns.then(|| {
            let mut list = net::connections();
            split = self.trace.as_mut().map(|t| t.apply(&mut list));
            if self.admin && self.names.refresh() {
                self.names_out = Arc::new(self.names.by_ip.clone());
            }
            Conns { list, names: self.names_out.clone(), error: self.trace_error }
        });
        let procs = want_procs.then(|| self.procs(&use_, split));
        Snapshot { totals: t, procs, conns }
    }

    /// Returns the bytes written, or 0. `exact` is for classes that reject an oversized buffer.
    fn query(&mut self, class: i32, exact: Option<usize>) -> usize {
        for _ in 0..8 {
            let mut need = 0u32;
            let len = exact.unwrap_or(self.buf.len() * 8) as u32;
            let st = unsafe { NtQuerySystemInformation(class, self.buf.as_mut_ptr().cast(), len, &mut need) };
            if st as u32 == 0xC000_0004 && exact.is_none() {
                let more = (need as usize / 8).max(self.buf.len()) + 16 * 1024;
                self.buf.resize(more, 0);
            } else {
                return if st >= 0 { need as usize } else { 0 };
            }
        }
        0
    }

    fn cpu(&mut self) -> Vec<f32> {
        let threads = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) }.min(1024) as usize;
        let n = self.query(8, Some(threads * size_of::<CpuTimes>())) / size_of::<CpuTimes>();
        let now: Vec<CpuTimes> = unsafe { std::slice::from_raw_parts(self.buf.as_ptr().cast::<CpuTimes>(), n) }.to_vec();
        let out = now
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let Some(p) = self.cpu_prev.get(i) else { return 0.0 };
                let all = (t.kernel - p.kernel) + (t.user - p.user);
                if all <= 0 { 0.0 } else { (100.0 * (1.0 - (t.idle - p.idle) as f32 / all as f32)).clamp(0.0, 100.0) }
            })
            .collect();
        self.cpu_prev = now;
        out
    }

    /// Bytes per second over physical adapters only, so a VPN is not counted twice.
    fn net(&mut self) -> (f64, f64) {
        let (mut rx, mut tx, mut most, mut adapter) = (0u64, 0u64, 0u64, None);
        unsafe {
            let mut table: *mut MIB_IF_TABLE2 = null_mut();
            if GetIfTable2(&mut table) == 0 {
                let rows = std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize);
                for r in rows {
                    let flags = r.InterfaceAndOperStatusFlags._bitfield;
                    if flags & 1 != 0 && flags & 2 == 0 && r.OperStatus == 1 {
                        rx += r.InOctets;
                        tx += r.OutOctets;
                        if r.InOctets + r.OutOctets >= most {
                            most = r.InOctets + r.OutOctets;
                            adapter = Some((from_wide(r.Description.as_ptr()), r.TransmitLinkSpeed));
                        }
                    }
                }
                FreeMibTable(table.cast());
            }
        }
        let text = adapter.map_or("Not connected".into(), |(name, speed): (String, u64)| {
            let speed = if speed >= 1_000_000_000 { format!("{} Gbps", speed as f64 / 1e9) } else { format!("{:.0} Mbps", speed as f64 / 1e6) };
            format!("{name}, {speed}")
        });
        if text != *self.adapter {
            self.adapter = text.into();
        }
        let now = Instant::now();
        let out = match self.net_prev {
            Some((t, a, b)) => {
                let s = (now - t).as_secs_f64().max(0.001);
                (rx.saturating_sub(a) as f64 / s, tx.saturating_sub(b) as f64 / s)
            }
            None => (0.0, 0.0),
        };
        self.net_prev = Some((now, rx, tx));
        out
    }

    fn procs(&mut self, gpu: &HashMap<u32, (f32, f64, usize)>, split: Option<HashMap<u32, (f64, f64)>>) -> Vec<Proc> {
        let windows = pids_with_windows();
        self.services_age = self.services_age.saturating_add(1);
        if self.services_age > 15 {
            self.services = list_services();
            self.services_age = 0;
        }
        if self.query(5, None) == 0 {
            return Vec::new();
        }
        let now = Instant::now();
        let elapsed = self.last_procs.map(|t| (now - t).as_secs_f64().max(0.001));
        self.last_procs = Some(now);
        let cores = self.cpu_prev.len().max(1) as f64;
        // Reading names and icons is slow the first time, so it is spread over several passes.
        let budget = Instant::now();
        self.pending = false;

        let mut out = Vec::with_capacity(self.known.len() + 16);
        let mut at = 0usize;
        let base = self.buf.as_ptr().cast::<u8>();
        loop {
            // SAFETY: the kernel filled `buf` with a chain of these records; `next` is 0 on the last.
            let p = unsafe { &*base.add(at).cast::<ProcInfo>() };
            let pid = p.pid as u32;
            if pid != 0 {
                let ts = unsafe { std::slice::from_raw_parts((p as *const ProcInfo).add(1).cast::<ThreadInfo>(), p.threads as usize) };
                let suspended = !ts.is_empty() && ts.iter().all(|t| t.state == 5 && t.reason == 5);
                let (cpu_time, io) = (p.user + p.kernel, p.read + p.write);
                if self.known.get(&pid).is_some_and(|k| k.create != p.create) {
                    self.known.remove(&pid);
                }
                let fresh = !self.known.contains_key(&pid);
                let k = self.known.entry(pid).or_insert_with(|| {
                    let raw = if p.name.is_null() { &[][..] } else { unsafe { std::slice::from_raw_parts(p.name, p.name_len as usize / 2) } };
                    Known { create: p.create, exe: String::from_utf16_lossy(raw).into(), info: None, looked_up: false, critical: false, cpu_time, io, net: None, net_rate: 0.0, net_moved: None }
                });
                if !k.looked_up {
                    if budget.elapsed().as_millis() < 60 {
                        k.looked_up = true;
                        let (path, critical) = inspect(pid, &self.drives);
                        k.critical = critical || is_core(&k.exe);
                        if let Some(path) = path {
                            let windir = &self.windir;
                            k.info = Some(self.exes.entry(path.to_lowercase()).or_insert_with_key(|low| Arc::new(read_exe(path, low.starts_with(windir.as_str())))).clone());
                        }
                    } else {
                        self.pending = true;
                    }
                }
                let (cpu, io_rate) = match elapsed {
                    Some(s) if !fresh => (((cpu_time - k.cpu_time).max(0) as f64 / 1e7 / s / cores * 100.0).min(100.0) as f32, (io - k.io).max(0) as f64 / s),
                    _ => (0.0, 0.0),
                };
                (k.cpu_time, k.io) = (cpu_time, io);
                let sent = net_bytes(pid);
                let split = split.as_ref().map(|s| s.get(&pid).copied().unwrap_or_default());
                if let (Some(n), Some(before), Some(s)) = (sent, k.net, elapsed) {
                    let still = k.net_moved.map_or(f64::MAX, |t| (now - t).as_secs_f64());
                    k.net_rate = net_rate(n.saturating_sub(before), s, still, k.net_rate);
                    if n != before {
                        k.net_moved = Some(now);
                    }
                }
                let net = split.map(|(d, u)| d + u).or(sent.map(|_| k.net_rate));
                k.net = sent;
                let in_windows = k.info.as_ref().map_or(k.critical, |i| i.in_windows);
                let kind = if windows.contains(&pid) && !k.critical { Kind::App } else if in_windows || k.critical { Kind::Windows } else { Kind::Background };
                let name: Arc<str> = match (self.services.get(&pid), &k.info) {
                    (Some(s), _) if k.exe.eq_ignore_ascii_case("svchost.exe") => s.clone(),
                    (_, Some(i)) => i.title.as_str().into(),
                    _ => k.exe.trim_end_matches(".exe").into(),
                };
                let g = gpu.get(&pid).copied().unwrap_or_default();
                out.push(Proc {
                    pid, ppid: p.ppid as u32, create: p.create, exe: k.exe.clone(), name, info: k.info.clone(), kind,
                    critical: k.critical, suspended, threads: p.threads, cpu, mem: p.ws_private as f64, io: io_rate, net, net_total: sent.unwrap_or(0) as f64, split, gpu: g.0, vram: g.1, gpu_idx: g.2,
                });
            }
            if p.next == 0 {
                break;
            }
            at += p.next as usize;
        }
        if self.known.len() > out.len() {
            let alive: std::collections::HashSet<u32> = out.iter().map(|p| p.pid).collect();
            self.known.retain(|pid, _| alive.contains(pid));
        }
        out
    }
}

/// Windows moves a process's network counter about once a second. Read more often than that, it
/// would show nothing and then double, so a step is spread over its second.
fn net_rate(step: u64, secs: f64, since_last_step: f64, last: f64) -> f64 {
    if step > 0 {
        step as f64 / secs.max(1.0)
    } else if since_last_step < 0.95 {
        last
    } else {
        0.0
    }
}

pub fn is_admin() -> bool {
    unsafe { windows_sys::Win32::UI::Shell::IsUserAnAdmin() != 0 }
}

fn net_bytes(pid: u32) -> Option<u64> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let n = net::bytes_so_far(h);
        CloseHandle(h);
        n
    }
}

/// Starts this program again with administrator rights. Windows asks the user first, and this
/// waits for the answer. False if they said no.
pub fn start_as_admin(args: &str) -> bool {
    use windows_sys::Win32::UI::Shell::*;
    let Ok(exe) = std::env::current_exe() else { return false };
    let (verb, file, args) = (wide("runas"), wide(&exe.to_string_lossy()), wide(args));
    unsafe {
        let mut i: SHELLEXECUTEINFOW = zeroed();
        i.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        i.fMask = 0x100; // wait until it has started
        (i.lpVerb, i.lpFile, i.lpParameters, i.nShow) = (verb.as_ptr(), file.as_ptr(), args.as_ptr(), SW_SHOWNORMAL as i32);
        ShellExecuteExW(&mut i) != 0
    }
}

/// The time of day, as 14:03:22.
pub fn clock() -> String {
    unsafe {
        let mut t: SYSTEMTIME = zeroed();
        windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t);
        format!("{:02}:{:02}:{:02}", t.wHour, t.wMinute, t.wSecond)
    }
}

/// Opens a file's folder with the file selected. Waits for Explorer, so not for the UI thread.
pub fn show_in_folder(path: &str) -> bool {
    use windows_sys::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows_sys::Win32::UI::Shell::{ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems};
    unsafe {
        let com = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        let item = ILCreateFromPathW(wide(path).as_ptr());
        let ok = !item.is_null() && SHOpenFolderAndSelectItems(item, 0, null(), 0) >= 0;
        if !item.is_null() {
            ILFree(item);
        }
        if com >= 0 {
            CoUninitialize();
        }
        ok
    }
}

pub fn copy_text(text: &str) -> bool {
    use windows_sys::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
    use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    let w = wide(text);
    unsafe {
        // Another program may hold the clipboard for a moment.
        if !(0..10).any(|_| OpenClipboard(null_mut()) != 0 || { std::thread::sleep(std::time::Duration::from_millis(10)); false }) {
            return false;
        }
        EmptyClipboard();
        let m = GlobalAlloc(GMEM_MOVEABLE, w.len() * 2);
        let to = GlobalLock(m);
        let ok = !to.is_null() && {
            std::ptr::copy_nonoverlapping(w.as_ptr(), to.cast(), w.len());
            GlobalUnlock(m);
            // Unicode text. The clipboard owns the memory from here on.
            !SetClipboardData(13, m).is_null()
        };
        CloseClipboard();
        ok
    }
}

/// Windows bug-checks or signs out without these, even where it does not flag them itself.
fn is_core(exe: &str) -> bool {
    ["System", "Secure System", "Registry", "Memory Compression", "smss.exe", "csrss.exe", "wininit.exe", "winlogon.exe", "services.exe", "lsass.exe", "LsaIso.exe", "dwm.exe", "fontdrvhost.exe"]
        .iter()
        .any(|c| c.eq_ignore_ascii_case(exe))
}

fn list_drives() -> Vec<(String, String)> {
    (b'A'..=b'Z')
        .filter_map(|c| {
            let drive = format!("{}:", c as char);
            let mut buf = [0u16; 512];
            let n = unsafe { QueryDosDeviceW(wide(&drive).as_ptr(), buf.as_mut_ptr(), 512) };
            (n > 0).then(|| (unsafe { from_wide(buf.as_ptr()) }.to_lowercase(), drive))
        })
        .collect()
}

/// Works for protected processes too, without administrator rights.
fn image_path(pid: u32, drives: &[(String, String)]) -> Option<String> {
    #[repr(C)]
    struct Ask {
        pid: usize,
        len: u16,
        max: u16,
        buf: *mut u16,
    }
    let mut buf = [0u16; 1024];
    let mut q = Ask { pid: pid as usize, len: 0, max: 2046, buf: buf.as_mut_ptr() };
    let st = unsafe { NtQuerySystemInformation(88, (&mut q as *mut Ask).cast(), size_of::<Ask>() as u32, null_mut()) };
    if st < 0 {
        return None;
    }
    let nt = String::from_utf16_lossy(&buf[..q.len as usize / 2]);
    let low = nt.to_lowercase();
    drives.iter().find(|(dev, _)| low.strip_prefix(dev.as_str()).is_some_and(|r| r.starts_with('\\'))).map(|(dev, d)| format!("{d}{}", &nt[dev.len()..]))
}

fn inspect(pid: u32, drives: &[(String, String)]) -> (Option<String>, bool) {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return (image_path(pid, drives), false);
        }
        let mut buf = [0u16; 1024];
        let mut n = 1024u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut n) != 0;
        let mut crit = 0;
        IsProcessCritical(h, &mut crit);
        CloseHandle(h);
        let path = ok.then(|| String::from_utf16_lossy(&buf[..n as usize])).filter(|p| p.contains('\\'));
        (path.or_else(|| image_path(pid, drives)), crit != 0)
    }
}

pub fn read_exe(path: String, in_windows: bool) -> ExeInfo {
    let w = wide(&path);
    let file = path.rsplit('\\').next().unwrap_or(&path);
    let stem = file.strip_suffix(".exe").unwrap_or(file).to_string();
    let title = version_text(&w, "FileDescription").filter(|d| !d.is_empty()).unwrap_or(stem);
    ExeInfo { title, in_windows, icon: icon(&w), path }
}

/// A line from a program's own description of itself, such as its name or maker.
pub fn version_text(path: &[u16], field: &str) -> Option<String> {
    unsafe {
        let n = GetFileVersionInfoSizeW(path.as_ptr(), null_mut());
        if n == 0 {
            return None;
        }
        let mut data = vec![0u8; n as usize];
        if GetFileVersionInfoW(path.as_ptr(), 0, n, data.as_mut_ptr().cast()) == 0 {
            return None;
        }
        let (mut p, mut len) = (null_mut::<c_void>(), 0u32);
        let mut langs = vec![(0x0409u16, 0x04B0u16), (0x0409, 0x04E4)];
        if VerQueryValueW(data.as_ptr().cast(), wide("\\VarFileInfo\\Translation").as_ptr(), &mut p, &mut len) != 0 && len >= 4 {
            let t = std::slice::from_raw_parts(p.cast::<u16>(), 2);
            langs.insert(0, (t[0], t[1]));
        }
        for (l, c) in langs {
            let key = wide(&format!("\\StringFileInfo\\{l:04x}{c:04x}\\{field}"));
            if VerQueryValueW(data.as_ptr().cast(), key.as_ptr(), &mut p, &mut len) != 0 && len > 1 {
                let s = String::from_utf16_lossy(std::slice::from_raw_parts(p.cast::<u16>(), len as usize));
                return Some(s.split('\0').next().unwrap_or("").trim().to_string());
            }
        }
        None
    }
}

fn icon(path: &[u16]) -> Option<Vec<u8>> {
    const S: i32 = 32;
    unsafe {
        let mut file = [0u16; 260];
        if path.len() > 260 {
            return None;
        }
        file[..path.len()].copy_from_slice(path);
        let mut h: HICON = null_mut();
        let got = PrivateExtractIconsW(file.as_ptr(), 0, S, S, &mut h, null_mut(), 1, 0);
        if got == 0 || got == u32::MAX || h.is_null() {
            return None;
        }
        let mut ii: ICONINFO = zeroed();
        GetIconInfo(h, &mut ii);
        let mut bi: BITMAPINFO = zeroed();
        bi.bmiHeader = BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: S, biHeight: -S, biPlanes: 1, biBitCount: 32, ..zeroed() };
        let mut px = vec![0u8; (S * S * 4) as usize];
        let dc = GetDC(null_mut());
        let lines = if ii.hbmColor.is_null() { 0 } else { GetDIBits(dc, ii.hbmColor, 0, S as u32, px.as_mut_ptr().cast(), &mut bi, DIB_RGB_COLORS) };
        if lines != 0 && px.chunks(4).all(|p| p[3] == 0) {
            // Old icons carry a separate mask instead of an alpha channel.
            let mut mask = vec![0u8; px.len()];
            GetDIBits(dc, ii.hbmMask, 0, S as u32, mask.as_mut_ptr().cast(), &mut bi, DIB_RGB_COLORS);
            for (p, m) in px.chunks_mut(4).zip(mask.chunks(4)) {
                p[3] = if m[0] == 0 { 255 } else { 0 };
            }
        }
        ReleaseDC(null_mut(), dc);
        DeleteObject(ii.hbmColor);
        DeleteObject(ii.hbmMask);
        DestroyIcon(h);
        px.chunks_mut(4).for_each(|p| p.swap(0, 2));
        (lines != 0).then_some(px)
    }
}

/// Processes that own a window the user can see on the taskbar.
fn pids_with_windows() -> std::collections::HashSet<u32> {
    unsafe extern "system" fn each(w: HWND, out: LPARAM) -> i32 {
        let tool = GetWindowLongW(w, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW != 0;
        if IsWindowVisible(w) != 0 && GetWindow(w, GW_OWNER).is_null() && !tool && GetWindowTextLengthW(w) > 0 {
            let mut cloaked = 0u32;
            DwmGetWindowAttribute(w, DWMWA_CLOAKED as _, (&mut cloaked as *mut u32).cast(), 4);
            if cloaked == 0 {
                let mut pid = 0;
                GetWindowThreadProcessId(w, &mut pid);
                (*(out as *mut std::collections::HashSet<u32>)).insert(pid);
            }
        }
        1
    }
    let mut out = std::collections::HashSet::new();
    unsafe { EnumWindows(Some(each), &mut out as *mut _ as LPARAM) };
    out
}

fn list_services() -> HashMap<u32, Arc<str>> {
    let mut out: HashMap<u32, Vec<String>> = HashMap::new();
    unsafe {
        let scm = OpenSCManagerW(null(), null(), SC_MANAGER_ENUMERATE_SERVICE);
        if !scm.is_null() {
            let (mut need, mut n, mut resume) = (0u32, 0u32, 0u32);
            EnumServicesStatusExW(scm, SC_ENUM_PROCESS_INFO, SERVICE_WIN32, SERVICE_ACTIVE, null_mut(), 0, &mut need, &mut n, &mut resume, null());
            let mut buf = vec![0u64; need as usize / 8 + 1024];
            resume = 0;
            if EnumServicesStatusExW(scm, SC_ENUM_PROCESS_INFO, SERVICE_WIN32, SERVICE_ACTIVE, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut need, &mut n, &mut resume, null()) != 0 {
                for s in std::slice::from_raw_parts(buf.as_ptr().cast::<ENUM_SERVICE_STATUS_PROCESSW>(), n as usize) {
                    out.entry(s.ServiceStatusProcess.dwProcessId).or_default().push(from_wide(s.lpDisplayName));
                }
            }
            CloseServiceHandle(scm);
        }
    }
    out.into_iter()
        .map(|(pid, names)| (pid, if names.len() == 1 { names[0].as_str().into() } else { format!("{} and {} more", names[0], names.len() - 1).into() }))
        .collect()
}

fn memory(t: &mut Totals) {
    unsafe {
        let mut m = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..zeroed() };
        GlobalMemoryStatusEx(&mut m);
        t.mem_total = m.ullTotalPhys as f64;
        t.mem_used = (m.ullTotalPhys - m.ullAvailPhys) as f64;
        let mut p: PERFORMANCE_INFORMATION = zeroed();
        GetPerformanceInfo(&mut p, size_of::<PERFORMANCE_INFORMATION>() as u32);
        let page = p.PageSize as f64;
        (t.processes, t.threads) = (p.ProcessCount, p.ThreadCount);
        t.cached = p.SystemCache as f64 * page;
        t.committed = p.CommitTotal as f64 * page;
        t.commit_limit = p.CommitLimit as f64 * page;
    }
}

fn list_gpus() -> Vec<Gpu> {
    use windows::Win32::Graphics::Dxgi::*;
    let mut out = Vec::new();
    unsafe {
        if let Ok(f) = CreateDXGIFactory1::<IDXGIFactory1>() {
            let mut i = 0;
            while let Ok(a) = f.EnumAdapters1(i) {
                i += 1;
                if let Ok(d) = a.GetDesc1() {
                    if d.Flags & 2 == 0 {
                        let name = String::from_utf16_lossy(&d.Description);
                        let name = name.trim_end_matches('\0').replace("NVIDIA GeForce ", "").replace("AMD Radeon ", "");
                        out.push(Gpu { name, vram: d.DedicatedVideoMemory as f64, luid: (d.AdapterLuid.HighPart as u32, d.AdapterLuid.LowPart) });
                    }
                }
            }
        }
    }
    out
}

/// Total and free bytes over all letters in a name like "C: D:".
fn space(letters: &str) -> (f64, f64) {
    letters.split(' ').filter(|l| l.ends_with(':')).fold((0.0, 0.0), |sum, l| {
        let (mut total, mut free) = (0u64, 0u64);
        unsafe { GetDiskFreeSpaceExW(wide(&format!("{l}\\")).as_ptr(), null_mut(), &mut total, &mut free) };
        (sum.0 + total as f64, sum.1 + free as f64)
    })
}

const CPU_KEY: &str = "HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0";

fn registry(key: &str, name: &str, kind: u32, out: &mut [u16]) -> bool {
    use windows_sys::Win32::System::Registry::*;
    let mut size = (out.len() * 2) as u32;
    unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, wide(key).as_ptr(), wide(name).as_ptr(), kind, null_mut(), out.as_mut_ptr().cast(), &mut size) == 0 }
}

fn registry_number(key: &str, name: &str) -> Option<u32> {
    let mut v = [0u16; 2];
    registry(key, name, 0x10, &mut v).then(|| v[0] as u32 | (v[1] as u32) << 16)
}

/// Sticks of memory and their speed in MT/s, from the tables the PC's firmware provides.
fn memory_sticks(d: &[u8]) -> (usize, u32) {
    let (mut at, mut count, mut speed) = (8, 0, 0);
    while let Some(&[kind, len]) = d.get(at..at + 2) {
        let (len, word) = (len as usize, |o: usize| d.get(at + o..at + o + 2).map_or(0, |b| u16::from_le_bytes([b[0], b[1]]) as u32));
        if len < 4 {
            break;
        }
        if kind == 17 && len > 0x15 && word(0x0C) != 0 {
            count += 1;
            // The speed it runs at, or else the speed it is rated for.
            let s = if len > 0x21 && word(0x20) != 0 { word(0x20) } else if len > 0x16 { word(0x15) } else { 0 };
            speed = speed.max(s);
        }
        // Each table is followed by its texts, which end with two zero bytes.
        at += len;
        while d.get(at..at + 2).is_some_and(|b| b != [0, 0]) {
            at += 1;
        }
        at += 2;
    }
    (count, speed)
}

pub fn machine() -> Machine {
    let mut name = [0u16; 128];
    let cpu = if registry(CPU_KEY, "ProcessorNameString", 2, &mut name) { unsafe { from_wide(name.as_ptr()) } } else { "Processor".into() };
    // "AMD Ryzen 7 5700X 8-Core Processor" says the same without its last words.
    let cpu = cpu.split(" CPU @").next().unwrap_or("").replace("(R)", "").replace("(TM)", "");
    let cpu = cpu.split_whitespace().take_while(|w| !w.ends_with("-Core") && *w != "Processor").collect::<Vec<_>>().join(" ");
    let table = unsafe {
        let n = GetSystemFirmwareTable(0x5253_4D42, 0, null_mut(), 0);
        let mut b = vec![0u8; n as usize];
        GetSystemFirmwareTable(0x5253_4D42, 0, b.as_mut_ptr(), n);
        b
    };
    let memory = match memory_sticks(&table) {
        (0, _) => String::new(),
        (n, s) => format!("{n} {}{}", if n == 1 { "stick" } else { "sticks" }, if s > 0 { format!(" at {s} MT/s") } else { String::new() }),
    };
    Machine { cpu, memory }
}

pub fn up_time_ms() -> u64 {
    unsafe { GetTickCount64() }
}

/// What kind of drive it is, and its model.
fn disk_media(index: u32) -> (&'static str, String) {
    unsafe {
        let h = CreateFileW(wide(&format!("\\\\.\\PhysicalDrive{index}")).as_ptr(), 0, FILE_SHARE_READ | FILE_SHARE_WRITE, null(), OPEN_EXISTING, 0, null_mut());
        if h == INVALID_HANDLE_VALUE {
            return ("Drive", String::new());
        }
        // IOCTL_STORAGE_QUERY_PROPERTY: 0 = device descriptor, 7 = seek penalty.
        let ask = |prop: u32, out: &mut [u32; 256]| {
            let q = [prop, 0, 0];
            let mut n = 0;
            DeviceIoControl(h, 0x2D1400, q.as_ptr().cast(), 12, out.as_mut_ptr().cast(), 1024, &mut n, null_mut()) != 0
        };
        let (mut dev, mut seek) = ([0u32; 256], [0u32; 256]);
        let bus = if ask(0, &mut dev) { dev[7] } else { 0 };
        let raw = std::slice::from_raw_parts(dev.as_ptr().cast::<u8>(), 1024);
        let text = raw.get(dev[4] as usize..).filter(|_| dev[4] != 0).unwrap_or(&[]);
        let model = String::from_utf8_lossy(text.split(|b| *b == 0).next().unwrap_or(&[])).trim().to_string();
        let spins = ask(7, &mut seek) && seek[2] & 0xFF != 0;
        CloseHandle(h);
        let media = match (bus, spins) {
            (17, _) => "SSD (NVMe)",
            (7, _) => "USB",
            (11, true) => "HDD (SATA)",
            (11, false) => "SSD (SATA)",
            (_, true) => "HDD",
            _ => "Drive",
        };
        (media, model)
    }
}

/// "0 C:" -> 0. "_Total" -> None.
fn disk_index(name: &str) -> Option<u32> {
    name.split(' ').next()?.parse().ok()
}

fn parse_pid(name: &str) -> Option<u32> {
    name.strip_prefix("pid_")?.split('_').next()?.parse().ok()
}

fn parse_luid(name: &str) -> Option<(u32, u32)> {
    let mut p = name.split("luid_").nth(1)?.split('_');
    let hex = |s: &str| u32::from_str_radix(s.trim_start_matches("0x"), 16).ok();
    Some((hex(p.next()?)?, hex(p.next()?)?))
}

/// "pid_12_luid_0x00000000_0x0000AB12_phys_0_eng_3_engtype_3D" -> (12, luid, 3)
fn parse_gpu(name: &str) -> Option<(u32, (u32, u32), u32)> {
    let eng = name.split("_eng_").nth(1)?.split('_').next()?.parse().ok()?;
    Some((parse_pid(name)?, parse_luid(name)?, eng))
}

struct Pdh {
    query: PDH_HQUERY,
    engine: PDH_HCOUNTER,
    proc_mem: PDH_HCOUNTER,
    adapter_mem: PDH_HCOUNTER,
    disk_read: PDH_HCOUNTER,
    disk_write: PDH_HCOUNTER,
    disk_idle: PDH_HCOUNTER,
    speed: PDH_HCOUNTER,
    buf: Vec<u64>,
}

// PDH handles may be used from any one thread at a time, and Collector is not shared.
unsafe impl Send for Pdh {}

impl Pdh {
    fn new() -> Self {
        unsafe {
            let mut query: PDH_HQUERY = zeroed();
            PdhOpenQueryW(null(), 0, &mut query);
            let add = |path: &str| {
                let mut c: PDH_HCOUNTER = zeroed();
                PdhAddEnglishCounterW(query, wide(path).as_ptr(), 0, &mut c);
                c
            };
            Pdh {
                query,
                engine: add("\\GPU Engine(*)\\Utilization Percentage"),
                proc_mem: add("\\GPU Process Memory(*)\\Dedicated Usage"),
                adapter_mem: add("\\GPU Adapter Memory(*)\\Dedicated Usage"),
                disk_read: add("\\PhysicalDisk(*)\\Disk Read Bytes/sec"),
                disk_write: add("\\PhysicalDisk(*)\\Disk Write Bytes/sec"),
                disk_idle: add("\\PhysicalDisk(*)\\% Idle Time"),
                speed: add("\\Processor Information(_Total)\\% Processor Performance"),
                buf: Vec::new(),
            }
        }
    }

    fn collect(&mut self) {
        unsafe { PdhCollectQueryData(self.query) };
    }

    fn each(&mut self, counter: PDH_HCOUNTER, mut f: impl FnMut(&str, f64)) {
        unsafe {
            let fmt = PDH_FMT_DOUBLE | PDH_FMT_NOCAP100;
            let (mut size, mut n) = ((self.buf.len() * 8) as u32, 0u32);
            let mut st = PdhGetFormattedCounterArrayW(counter, fmt, &mut size, &mut n, self.buf.as_mut_ptr().cast());
            if st == PDH_MORE_DATA {
                self.buf.resize(size as usize / 8 + 512, 0);
                size = (self.buf.len() * 8) as u32;
                st = PdhGetFormattedCounterArrayW(counter, fmt, &mut size, &mut n, self.buf.as_mut_ptr().cast());
            }
            if st != 0 {
                return;
            }
            for it in std::slice::from_raw_parts(self.buf.as_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>(), n as usize) {
                let v = if it.FmtValue.CStatus <= 1 { it.FmtValue.Anonymous.doubleValue } else { 0.0 };
                f(&from_wide(it.szName), v);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Action {
    End,
    Suspend,
    Resume,
}

/// Acts on a process only if `create` still matches, so a reused PID is never hit by mistake.
pub fn act(pid: u32, create: i64, what: Action) -> Result<(), String> {
    unsafe {
        let rights = PROCESS_QUERY_LIMITED_INFORMATION | if what == Action::End { PROCESS_TERMINATE } else { PROCESS_SUSPEND_RESUME };
        let h = OpenProcess(rights, 0, pid);
        if h.is_null() {
            return Err(if GetLastError() == ERROR_ACCESS_DENIED { "Windows denied access. Run AuraScope as administrator." } else { "It has already closed." }.into());
        }
        let mut t: [FILETIME; 4] = zeroed();
        GetProcessTimes(h, &mut t[0], &mut t[1], &mut t[2], &mut t[3]);
        let started = ((t[0].dwHighDateTime as i64) << 32) | t[0].dwLowDateTime as i64;
        let ok = started == create
            && match what {
                Action::End => TerminateProcess(h, 1) != 0,
                Action::Suspend => NtSuspendProcess(h) >= 0,
                Action::Resume => NtResumeProcess(h) >= 0,
            };
        CloseHandle(h);
        if ok { Ok(()) } else if started != create { Err("It has already closed.".into()) } else { Err("Windows refused.".into()) }
    }
}

/// The process that shows the taskbar, or 0.
fn taskbar_owner() -> u32 {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(FindWindowW(wide("Shell_TrayWnd").as_ptr(), null()), &mut pid) };
    pid
}

/// Ends these Explorer processes and makes sure the taskbar comes back. Waits for it, so not for the interface thread.
pub fn restart_explorer(targets: &[(u32, i64)]) -> Result<(), String> {
    let shell = taskbar_owner();
    for (pid, create) in targets {
        match act(*pid, *create, Action::End) {
            Err(e) if *pid == shell || targets.len() == 1 => return Err(e),
            _ => {}
        }
    }
    let back = |seconds| {
        let end = Instant::now() + Duration::from_secs(seconds);
        loop {
            let pid = taskbar_owner();
            if pid != 0 && targets.iter().all(|t| t.0 != pid) {
                return true;
            }
            if Instant::now() > end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    // Windows often starts it again by itself. A second start would only open a folder window.
    if back(3) {
        return Ok(());
    }
    let windows = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
    std::process::Command::new(format!("{windows}\\explorer.exe")).current_dir(&windows).spawn().map_err(|e| e.to_string())?;
    if back(10) { Ok(()) } else { Err("The taskbar has not come back yet.".into()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn struct_sizes_match_windows() {
        assert_eq!(size_of::<ProcInfo>(), 256);
        assert_eq!(size_of::<ThreadInfo>(), 80);
        assert_eq!(size_of::<CpuTimes>(), 48);
    }

    #[test]
    fn parses_counter_names() {
        let n = "pid_12_luid_0x00000000_0x0000AB12_phys_0_eng_3_engtype_3D";
        assert_eq!(parse_gpu(n), Some((12, (0, 0xAB12), 3)));
        assert_eq!(parse_luid("luid_0x00000001_0x0000000F_phys_0"), Some((1, 15)));
        assert_eq!(disk_index("4 B:"), Some(4));
        assert_eq!(disk_index("_Total"), None);
    }

    #[test]
    fn spreads_network_steps_over_a_second() {
        // Read twice a second: the counter moves on every other reading.
        let first = net_rate(1000, 0.5, 1.0, 0.0);
        assert_eq!(first, 1000.0);
        assert_eq!(net_rate(0, 0.5, 0.5, first), 1000.0);
        assert_eq!(net_rate(0, 1.0, 1.0, first), 0.0, "a real pause shows as one");
        assert_eq!(net_rate(10_000, 5.0, 5.0, first), 2000.0);
    }

    #[test]
    fn counts_memory_sticks() {
        let stick = |size: u16, speed: u16| {
            let mut t = vec![0u8; 0x28];
            (t[0], t[1]) = (17, 0x28);
            t[0x0C..0x0E].copy_from_slice(&size.to_le_bytes());
            t[0x20..0x22].copy_from_slice(&speed.to_le_bytes());
            [t, b"DIMM 0\0Maker\0\0".to_vec()].concat()
        };
        let other = [1, 6, 0, 0, 0, 0, 0, 0];
        let d = [&[0u8; 8][..], &other, &stick(16384, 3200), &stick(0, 0), &stick(16384, 3200), &[127, 4, 0, 0, 0, 0]].concat();
        assert_eq!(memory_sticks(&d), (2, 3200), "an empty slot is not a stick");
        assert_eq!(memory_sticks(&d[..20]), (0, 0), "a cut-off table is harmless");
    }

    /// Only ever touches a process this test starts.
    #[test]
    fn suspends_resumes_and_ends_own_child() {
        let mut child = std::process::Command::new("ping").args(["-n", "60", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
        let mut c = Collector::new();
        let id = child.id();
        let find = |c: &mut Collector| c.snapshot(true, false).procs.unwrap().into_iter().find(|p| p.pid == id);
        let p = find(&mut c).expect("child is listed");
        assert_eq!(&*p.exe, "PING.EXE");
        assert!(act(p.pid, p.create + 1, Action::End).is_err(), "a reused PID must be refused");
        act(p.pid, p.create, Action::Suspend).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(find(&mut c).unwrap().suspended);
        act(p.pid, p.create, Action::Resume).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!find(&mut c).unwrap().suspended);
        act(p.pid, p.create, Action::End).unwrap();
        child.wait().unwrap();
        assert!(find(&mut c).is_none());
    }
}
