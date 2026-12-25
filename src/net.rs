//! Who is connected to what, and how fast. No UI code here.
use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ptr::null;
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::Instant;

use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::NetworkManagement::IpHelper::{GetExtendedTcpTable, GetExtendedUdpTable};
use windows_sys::Win32::System::Diagnostics::Etw::*;

use crate::sys::wide;

#[link(name = "ntdll")]
extern "system" {
    fn NtQueryInformationProcess(h: HANDLE, class: i32, buf: *mut c_void, len: u32, ret: *mut u32) -> i32;
}
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum State {
    Listening,
    Open,
    Closing,
}

#[derive(Clone, Debug)]
pub struct Conn {
    pub pid: u32,
    pub udp: bool,
    pub state: State,
    pub local: IpAddr,
    pub port: u16,
    /// Windows does not record who a UDP socket talks to; only the trace can tell.
    pub remote: Option<(IpAddr, u16)>,
    /// Bytes per second. Zero unless traced.
    pub down: f64,
    pub up: f64,
}

/// True for addresses out on the internet, as opposed to this PC or the home network.
pub fn is_public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(a) => {
            let o = a.octets();
            let shared = o[0] == 100 && (64..128).contains(&o[1]);
            !(a.is_loopback() || a.is_private() || a.is_link_local() || a.is_unspecified() || a.is_multicast() || a.is_broadcast() || shared)
        }
        IpAddr::V6(a) => !(a.is_loopback() || a.is_unspecified() || a.is_multicast() || a.segments()[0] & 0xfe00 == 0xfc00 || a.segments()[0] & 0xffc0 == 0xfe80),
    }
}

/// Every byte a process has sent and received over the network since it started. Traffic inside
/// this PC is not counted. Needs no special rights beyond being able to open the process.
pub unsafe fn bytes_so_far(process: HANDLE) -> Option<u64> {
    let (mut v, mut n) = ([0u64; 64], 0u32);
    // ProcessEnergyValues, which begins with 8 cycle counts and 3 energy figures.
    let st = NtQueryInformationProcess(process, 76, v.as_mut_ptr().cast(), 432, &mut n);
    (st >= 0 && n >= 104).then_some(v[11])
}

fn table(read: impl Fn(*mut c_void, *mut u32) -> u32) -> Vec<u32> {
    let mut size = 32 * 1024u32;
    for _ in 0..6 {
        let mut buf = vec![0u32; size as usize / 4 + 1024];
        size = (buf.len() * 4) as u32;
        match read(buf.as_mut_ptr().cast(), &mut size) {
            0 => return buf,
            122 => continue,
            _ => break,
        }
    }
    vec![0]
}

fn v4(w: u32) -> IpAddr {
    IpAddr::V4(Ipv4Addr::from(w.to_ne_bytes()))
}

fn v6(w: &[u32]) -> IpAddr {
    let mut b = [0u8; 16];
    b.chunks_mut(4).zip(w).for_each(|(b, w)| b.copy_from_slice(&w.to_ne_bytes()));
    IpAddr::V6(Ipv6Addr::from(b)).to_canonical()
}

fn port(w: u32) -> u16 {
    u16::from_be(w as u16)
}

fn tcp(pid: u32, state: u32, local: (IpAddr, u16), remote: (IpAddr, u16)) -> Conn {
    let state = match state {
        2 => State::Listening,
        3..=5 => State::Open,
        _ => State::Closing,
    };
    Conn { pid, udp: false, state, local: local.0, port: local.1, remote: (state != State::Listening).then_some(remote), down: 0.0, up: 0.0 }
}

pub fn connections() -> Vec<Conn> {
    const V4: u32 = 2;
    const V6: u32 = 23;
    let tcp_table = |family| table(|b, n| unsafe { GetExtendedTcpTable(b, n, 0, family, 5, 0) });
    let udp_table = |family| table(|b, n| unsafe { GetExtendedUdpTable(b, n, 0, family, 1, 0) });
    let rows = |t: Vec<u32>, width: usize| -> Vec<Vec<u32>> { t[1..].chunks(width).take(t[0] as usize).map(|r| r.to_vec()).collect() };
    let udp = |pid, local, port| Conn { pid, udp: true, state: State::Listening, local, port, remote: None, down: 0.0, up: 0.0 };
    let mut out = Vec::new();
    out.extend(rows(tcp_table(V4), 6).iter().map(|r| tcp(r[5], r[0], (v4(r[1]), port(r[2])), (v4(r[3]), port(r[4])))));
    out.extend(rows(tcp_table(V6), 14).iter().map(|r| tcp(r[13], r[12], (v6(&r[0..4]), port(r[5])), (v6(&r[6..10]), port(r[11])))));
    out.extend(rows(udp_table(V4), 3).iter().map(|r| udp(r[2], v4(r[0]), port(r[1]))));
    out.extend(rows(udp_table(V6), 7).iter().map(|r| udp(r[6], v6(&r[0..4]), port(r[5]))));
    // A closed connection waiting out its timer no longer belongs to any process.
    out.retain(|c| c.pid != 0);
    out
}

/// One side of a conversation as the trace reports it. Which end is local is worked out later.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Flow {
    pid: u32,
    udp: bool,
    dest: (IpAddr, u16),
    source: (IpAddr, u16),
}

static FLOWS: Mutex<Option<Flows>> = Mutex::new(None);

/// Reads one event: who, how many bytes, and whether they were received.
fn parse(id: u16, d: &[u8]) -> Option<(Flow, u64, bool)> {
    let (udp, six, received) = match id {
        10 => (false, false, false),
        11 => (false, false, true),
        26 => (false, true, false),
        27 => (false, true, true),
        42 => (true, false, false),
        43 => (true, false, true),
        58 => (true, true, false),
        59 => (true, true, true),
        _ => return None,
    };
    let n = if six { 16 } else { 4 };
    let d = d.get(..8 + 2 * n + 4)?;
    let word = |i: usize| u32::from_le_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]]);
    let ip = |i: usize| match six {
        true => IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(&d[i..i + 16]).unwrap())).to_canonical(),
        false => IpAddr::V4(Ipv4Addr::new(d[i], d[i + 1], d[i + 2], d[i + 3])),
    };
    let port = |i: usize| u16::from_be_bytes([d[i], d[i + 1]]);
    let at = 8 + 2 * n;
    Some((Flow { pid: word(0), udp, dest: (ip(8), port(at)), source: (ip(8 + n), port(at + 2)) }, word(4) as u64, received))
}

#[derive(Clone, Copy, PartialEq)]
enum When {
    Now,
    Before,
}

/// Names looked up while we listen, waiting to be collected by `Names`.
static LOOKUPS: Mutex<Vec<(IpAddr, String, When)>> = Mutex::new(Vec::new());

/// Reads a finished name lookup: the name, 16 bytes of other fields, then the answers as text,
/// such as "type:  5 a.example;::ffff:1.2.3.4;".
fn parse_lookup(id: u16, d: &[u8]) -> Option<(String, Vec<IpAddr>)> {
    if !matches!(id, 3008 | 3018 | 3020) {
        return None;
    }
    let text = |d: &[u8]| -> (String, usize) {
        let w: Vec<u16> = d.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|c| *c != 0).collect();
        (String::from_utf16_lossy(&w), (w.len() + 1) * 2)
    };
    let (name, used) = text(d);
    let (answers, _) = text(d.get(used + 16..)?);
    let ips: Vec<IpAddr> = answers.split(';').filter_map(|a| a.trim().parse::<IpAddr>().ok()).map(|a| a.to_canonical()).collect();
    (!name.is_empty() && !ips.is_empty()).then(|| (name.trim_end_matches('.').to_string(), ips))
}

unsafe extern "system" fn on_event(e: *mut EVENT_RECORD) {
    let e = &*e;
    if e.UserData.is_null() {
        return;
    }
    let data = std::slice::from_raw_parts(e.UserData.cast::<u8>(), e.UserDataLength as usize);
    if e.EventHeader.ProviderId.data1 == LOOKUP.data1 {
        if let (Some((name, ips)), Ok(mut l)) = (parse_lookup(e.EventHeader.EventDescriptor.Id, data), LOOKUPS.lock()) {
            l.extend(ips.into_iter().map(|ip| (ip, name.clone(), When::Now)));
        }
        return;
    }
    if let Some((flow, size, received)) = parse(e.EventHeader.EventDescriptor.Id, data) {
        if let Ok(mut f) = FLOWS.lock() {
            let n = f.get_or_insert_with(HashMap::new).entry(flow).or_default();
            if received { n.0 += size } else { n.1 += size }
        }
    }
}

const NETWORK: GUID = GUID::from_u128(0x7dd42a49_5329_4832_8dfd_43d979153a88);
const LOOKUP: GUID = GUID::from_u128(0x1c95126e_7eea_49a9_a3fe_a378b03ddb4d);
const SESSION: &str = "AuraScope network";

#[repr(C)]
struct Props {
    p: EVENT_TRACE_PROPERTIES,
    name: [u16; 64],
}

fn props() -> Props {
    let mut p: Props = unsafe { zeroed() };
    p.p.Wnode.BufferSize = size_of::<Props>() as u32;
    p.p.Wnode.Flags = 0x0002_0000; // WNODE_FLAG_TRACED_GUID
    p.p.BufferSize = 64;
    p.p.MinimumBuffers = 4;
    p.p.MaximumBuffers = 32;
    p.p.LogFileMode = 0x100; // live, no file
    p.p.FlushTimer = 1;
    p.p.LoggerNameOffset = std::mem::offset_of!(Props, name) as u32;
    p
}

type Flows = HashMap<Flow, (u64, u64)>;

/// Windows hands events over in lumps, which may cover two of our readings and leave the next
/// one empty. So a lump counts for the time it covers, and stands until the next arrives.
#[derive(Default)]
struct Lump {
    flows: Flows,
    secs: f64,
    waited: f64,
}

impl Lump {
    /// `gap` is the time since the last reading.
    fn add(&mut self, new: Flows, gap: f64) {
        self.waited += gap;
        if !new.is_empty() {
            (self.flows, self.secs, self.waited) = (new, self.waited.max(0.05), 0.0);
        } else if self.waited > 2.5 {
            // Nothing for this long is real silence.
            self.flows.clear();
            self.waited = 0.0;
        }
    }
}

/// Listens to Windows' own network events. Needs administrator rights.
pub struct Trace {
    reader: Option<JoinHandle<()>>,
    read: Instant,
    lump: Lump,
}

impl Trace {
    pub fn start() -> Result<Trace, u32> {
        Self::stop(); // one left behind by a crash would block ours
        let name = wide(SESSION);
        unsafe {
            let (mut p, mut session) = (props(), zeroed());
            let e = StartTraceW(&mut session, name.as_ptr(), &mut p.p);
            if e != 0 {
                return Err(e);
            }
            let e = EnableTraceEx2(session, &NETWORK, 1, 4, 0x30, 0, 0, null());
            if e != 0 {
                Self::stop();
                return Err(e);
            }
            // Only adds server names, so carrying on without it is fine.
            EnableTraceEx2(session, &LOOKUP, 1, 4, 0, 0, 0, null());
        }
        *FLOWS.lock().unwrap() = None;
        let reader = std::thread::spawn(|| unsafe {
            let mut name = wide(SESSION);
            let mut log: EVENT_TRACE_LOGFILEW = zeroed();
            log.LoggerName = name.as_mut_ptr();
            log.Anonymous1.ProcessTraceMode = 0x1000_0100; // live, as event records
            log.Anonymous2.EventRecordCallback = Some(on_event);
            let h = OpenTraceW(&mut log);
            ProcessTrace(&h, 1, null(), null());
            CloseTrace(h);
        });
        Ok(Trace { reader: Some(reader), read: Instant::now(), lump: Lump::default() })
    }

    fn control(what: u32) {
        let (name, mut p) = (wide(SESSION), props());
        unsafe { ControlTraceW(zeroed(), name.as_ptr(), &mut p.p, what) };
    }

    fn stop() {
        Self::control(1);
    }

    /// Fills in the speed of each connection, adds the ones only the trace can see, and returns
    /// down and up per process.
    pub fn apply(&mut self, conns: &mut Vec<Conn>) -> HashMap<u32, (f64, f64)> {
        Self::control(3); // hand over what is still buffered
        let new = FLOWS.lock().unwrap().take().unwrap_or_default();
        let gap = self.read.elapsed().as_secs_f64();
        self.read = Instant::now();
        self.lump.add(new, gap);
        assign(&self.lump.flows, self.lump.secs, conns)
    }
}

impl Drop for Trace {
    fn drop(&mut self) {
        Self::stop();
        if let Some(r) = self.reader.take() {
            let _ = r.join();
        }
    }
}

fn assign(flows: &Flows, secs: f64, conns: &mut Vec<Conn>) -> HashMap<u32, (f64, f64)> {
    let mut by: HashMap<(u32, bool, u16, Option<(IpAddr, u16)>), usize> = conns.iter().enumerate().map(|(i, c)| ((c.pid, c.udp, c.port, c.remote), i)).collect();
    let mut out: HashMap<u32, (f64, f64)> = HashMap::new();
    for (f, &(down, up)) in flows {
        let known = |remote: (IpAddr, u16), port: u16| by.contains_key(&(f.pid, f.udp, port, Some(remote))) || (f.udp && by.contains_key(&(f.pid, true, port, None)));
        let (remote, local) = if !known(f.dest, f.source.1) && known(f.source, f.dest.1) { (f.source, f.dest) } else { (f.dest, f.source) };
        if remote.0.is_loopback() || remote.0 == local.0 {
            continue;
        }
        let (down, up) = (down as f64 / secs, up as f64 / secs);
        let sum = out.entry(f.pid).or_default();
        (sum.0, sum.1) = (sum.0 + down, sum.1 + up);
        let i = *by.entry((f.pid, f.udp, local.1, Some(remote))).or_insert_with(|| {
            conns.push(Conn { pid: f.pid, udp: f.udp, state: if f.udp { State::Open } else { State::Closing }, local: local.0, port: local.1, remote: Some(remote), down: 0.0, up: 0.0 });
            conns.len() - 1
        });
        conns[i].down += down;
        conns[i].up += up;
    }
    out
}

/// Server names, from lookups this PC made itself. Nothing is ever asked of the network: a lookup
/// by address would tell outside servers what this PC is connected to.
#[derive(Default)]
pub struct Names {
    pub by_ip: HashMap<IpAddr, String>,
    asked: bool,
}

impl Names {
    /// Collects new names, and returns true if there were any. Needs administrator rights.
    pub fn refresh(&mut self) -> bool {
        if !self.asked {
            self.asked = true;
            // Takes a moment, so it does not hold up the readings.
            std::thread::spawn(|| {
                if let (Ok(old), Ok(mut l)) = (earlier_lookups(), LOOKUPS.lock()) {
                    l.extend(old.into_iter().map(|(ip, name)| (ip, name, When::Before)));
                }
            });
        }
        let Ok(mut new) = LOOKUPS.lock() else { return false };
        let any = !new.is_empty();
        for (ip, name, when) in new.drain(..) {
            if when == When::Now {
                self.by_ip.insert(ip, name);
            } else {
                self.by_ip.entry(ip).or_insert(name);
            }
        }
        any
    }
}

/// The lookups Windows still remembers from before we started listening.
pub fn earlier_lookups() -> windows::core::Result<Vec<(IpAddr, String)>> {
    let rows = wmi("ROOT\\StandardCimv2", "SELECT Entry, Data FROM MSFT_DNSClientCache", ["Entry", "Data"])?;
    Ok(rows.into_iter().filter_map(|[name, ip]| Some((ip.parse::<IpAddr>().ok()?.to_canonical(), name))).collect())
}

/// Runs a WMI query and returns two text columns.
fn wmi(place: &str, query: &str, columns: [&str; 2]) -> windows::core::Result<Vec<[String; 2]>> {
    use windows::core::{BSTR, HSTRING, PCWSTR};
    use windows::Win32::System::Com::*;
    use windows::Win32::System::Rpc::{RPC_C_AUTHN_WINNT, RPC_C_AUTHZ_NONE};
    use windows::Win32::System::Variant::{VariantClear, VARIANT, VT_BSTR};
    use windows::Win32::System::Wmi::*;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let locator: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER)?;
        let none = BSTR::new();
        let services = locator.ConnectServer(&BSTR::from(place), &none, &none, &none, 0, &none, None)?;
        CoSetProxyBlanket(&services, RPC_C_AUTHN_WINNT, RPC_C_AUTHZ_NONE, PCWSTR::null(), RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE, None, EOAC_NONE)?;
        let list = services.ExecQuery(&BSTR::from("WQL"), &BSTR::from(query), WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY, None)?;
        let mut out = Vec::new();
        loop {
            let (mut row, mut n) = ([None], 0);
            list.Next(WBEM_INFINITE, &mut row, &mut n).ok()?;
            let Some(row) = row[0].take().filter(|_| n > 0) else { return Ok(out) };
            let text = |column: &str| {
                let mut v = VARIANT::default();
                row.Get(&HSTRING::from(column), 0, &mut v, None, None).ok()?;
                let inner = &v.Anonymous.Anonymous;
                let s = (inner.vt == VT_BSTR).then(|| String::from_utf16_lossy(&inner.Anonymous.bstrVal));
                let _ = VariantClear(&mut v);
                s
            };
            if let (Some(a), Some(b)) = (text(columns[0]), text(columns[1])) {
                out.push([a, b]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn knows_the_internet_from_home() {
        for a in ["8.8.8.8", "2606:4700::1111", "172.66.147.243"] {
            assert!(is_public(ip(a)), "{a}");
        }
        for a in ["127.0.0.1", "192.168.1.4", "10.2.3.4", "172.16.0.1", "100.100.1.1", "169.254.1.1", "0.0.0.0", "224.0.0.251", "::1", "fe80::1", "fd00::1", "ff02::fb", "::ffff:192.168.0.2"] {
            assert!(!is_public(ip(a)), "{a}");
        }
    }

    #[test]
    fn lists_a_connection_this_test_opens() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut a = TcpStream::connect(server.local_addr().unwrap()).unwrap();
        let (mut b, _) = server.accept().unwrap();
        a.write_all(b"x").unwrap();
        b.read_exact(&mut [0]).unwrap();
        let (me, port) = (std::process::id(), server.local_addr().unwrap().port());
        let all: Vec<Conn> = connections().into_iter().filter(|c| c.pid == me).collect();
        assert!(all.iter().any(|c| c.state == State::Listening && c.port == port && c.remote.is_none()));
        assert!(all.iter().any(|c| c.state == State::Open && c.remote == Some((ip("127.0.0.1"), port))));
    }

    fn event(pid: u32, size: u32, dest: ([u8; 4], u16), source: ([u8; 4], u16)) -> Vec<u8> {
        [&pid.to_le_bytes()[..], &size.to_le_bytes(), &dest.0, &source.0, &dest.1.to_be_bytes(), &source.1.to_be_bytes(), &[0; 12]].concat()
    }

    #[test]
    fn reads_trace_events() {
        let d = event(7, 1500, ([1, 2, 3, 4], 443), ([192, 168, 0, 2], 50000));
        let (f, size, received) = parse(11, &d).unwrap();
        assert_eq!((f.pid, f.udp, size, received), (7, false, 1500, true));
        assert_eq!((f.dest, f.source), ((ip("1.2.3.4"), 443), (ip("192.168.0.2"), 50000)));
        assert!(parse(11, &d[..15]).is_none(), "a short event is ignored");
        assert!(parse(12, &d).is_none(), "other events are ignored");
    }

    /// Bytes per reading as recorded from a steady 1 MB/s download.
    #[test]
    fn evens_out_lumps() {
        let f = Flow { pid: 7, udp: false, dest: (ip("1.2.3.4"), 443), source: (ip("192.168.0.2"), 50000) };
        let mut l = Lump::default();
        l.add(HashMap::from([(f, (1_000_000, 0))]), 1.0);
        for bytes in [0, 2_017_077, 0, 2_019_735, 1_010_657, 1_013_178, 0, 2_036_118, 0, 2_019_549, 1_010_396] {
            l.add(if bytes > 0 { HashMap::from([(f, (bytes, 0))]) } else { HashMap::new() }, 1.0);
            let speed = l.flows[&f].0 as f64 / l.secs;
            assert!((990_000.0..1_030_000.0).contains(&speed), "{speed}");
        }
        for _ in 0..3 {
            l.add(HashMap::new(), 1.0);
        }
        assert!(l.flows.is_empty(), "a finished download drops to zero");
    }

    #[test]
    fn asks_wmi() {
        let r = wmi("ROOT\\CIMV2", "SELECT Name, State FROM Win32_Service WHERE Name = 'Dnscache'", ["Name", "State"]).unwrap();
        assert_eq!(r, [["Dnscache".to_string(), "Running".to_string()]]);
    }

    #[test]
    fn reads_name_lookups() {
        let z = |s: &str| s.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect::<Vec<u8>>();
        let d = [z("www.a.example"), vec![0; 16], z("type:  5 b.example;::ffff:1.2.3.4;2606:4700::1;"), vec![0; 4]].concat();
        assert_eq!(parse_lookup(3008, &d), Some(("www.a.example".into(), vec![ip("1.2.3.4"), ip("2606:4700::1")])));
        assert_eq!(parse_lookup(3006, &d), None);
        assert_eq!(parse_lookup(3008, &d[..20]), None, "a short event is ignored");
    }

    #[test]
    fn gives_traffic_to_the_right_connection() {
        let (me, web, dns) = (ip("192.168.0.2"), (ip("1.2.3.4"), 443), (ip("9.9.9.9"), 53));
        let sock = |udp, port, remote| Conn { pid: 7, udp, state: State::Open, local: me, port, remote, down: 0.0, up: 0.0 };
        let mut conns = vec![sock(false, 50000, Some(web)), sock(true, 6000, None)];
        let flow = |udp, dest, source| Flow { pid: 7, udp, dest, source };
        let flows = HashMap::from([
            (flow(false, web, (me, 50000)), (0, 200)),
            // The same conversation with its ends swapped still belongs to one connection.
            (flow(false, (me, 50000), web), (4000, 0)),
            (flow(true, dns, (me, 6000)), (0, 60)),
            (flow(false, (ip("127.0.0.1"), 80), (ip("127.0.0.1"), 81)), (999, 999)),
        ]);
        let sums = assign(&flows, 2.0, &mut conns);
        assert_eq!(sums[&7], (2000.0, 130.0));
        assert_eq!((conns[0].down, conns[0].up), (2000.0, 100.0));
        assert_eq!(conns.len(), 3);
        assert_eq!((conns[2].remote, conns[2].up), (Some(dns), 30.0));
    }
}
