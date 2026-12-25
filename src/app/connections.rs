//! The Connections page: which apps are online, how fast, and with whom.
use std::net::IpAddr;

use super::*;
use crate::net::{is_public, Conn, State};
use crate::sys::Conns;

/// Bytes per second that count as doing something. Below it are only keep-alives.
const BUSY: f64 = 1024.0;
/// How long without traffic before an app is called quiet.
const QUIET: Duration = Duration::from_secs(5);
const SERVERS_SHOWN: usize = 40;

/// What an app has been doing on the network since AuraScope opened.
#[derive(Default)]
struct Activity {
    on: bool,
    last: Option<Instant>,
    burst: f64,
    log: VecDeque<(String, String)>,
}

pub(super) struct NetPage {
    conns: Vec<Conn>,
    names: Arc<HashMap<IpAddr, String>>,
    ready: bool,
    error: Option<u32>,
    activity: HashMap<String, Activity>,
    seen: Option<Instant>,
    pub picked: Option<String>,
    pub scope: i32,
    pub sort: i32,
    pub down: bool,
    rows: Rc<VecModel<NetRow>>,
    blank: Plot,
}

struct Online<'a> {
    key: String,
    ps: Vec<&'a Proc>,
    conns: Vec<&'a Conn>,
    s: Sums,
    internet: bool,
}

fn port_name(udp: bool, port: u16) -> String {
    let what = match (udp, port) {
        (false, 443) => "HTTPS",
        (true, 443) => "HTTP/3",
        (false, 80) => "HTTP",
        (_, 53) => "DNS",
        (true, 123) => "Clock sync",
        (false, 22) => "SSH",
        (false, 5228) => "Google notifications",
        (true, 3478) => "Calls",
        (false, 25 | 465 | 587 | 993 | 995 | 143) => "Mail",
        _ => return format!("{} port {port}", if udp { "UDP" } else { "TCP" }),
    };
    format!("{what}, port {port}")
}

fn size(v: f64) -> SharedString {
    if v < 1.0 {
        "0".into()
    } else if v < 1000.0 * 1024.0 {
        slint::format!("{:.0} KB", (v / 1024.0).max(1.0))
    } else if v < 10.0 * MIB {
        slint::format!("{:.1} MB", v / MIB)
    } else {
        mem(v)
    }
}

fn ago(s: u64) -> String {
    match s {
        0..=59 => format!("{s} s ago"),
        60..=3599 => format!("{} min ago", s / 60),
        _ => format!("{} h ago", s / 3600),
    }
}

/// A sentence and a color for what is happening right now.
fn doing(net: Option<f64>, split: Option<(f64, f64)>) -> Option<(&'static str, i32)> {
    if let Some((d, u)) = split {
        return if d + u < BUSY {
            None
        } else if d.max(u) < 3.0 * d.min(u) {
            Some(("Sending and receiving", 1))
        } else if d >= u {
            Some(("Downloading", 1))
        } else {
            Some(("Uploading", 2))
        };
    }
    net.filter(|n| *n >= BUSY).map(|_| ("Using the network", 1))
}

fn matches(q: &str, o: &Online, names: &HashMap<IpAddr, String>) -> bool {
    if q.is_empty() {
        return true;
    }
    if let Some(p) = q.strip_prefix(':') {
        return o.conns.iter().any(|c| c.port.to_string().starts_with(p) || c.remote.is_some_and(|r| r.1.to_string().starts_with(p)));
    }
    o.ps.iter().any(|p| p.name.to_lowercase().contains(q) || p.exe.to_lowercase().contains(q) || p.pid.to_string() == q)
        || o.conns.iter().filter_map(|c| c.remote).any(|(ip, _)| ip.to_string().starts_with(q) || names.get(&ip).is_some_and(|n| n.to_lowercase().contains(q)))
}

/// One line per server, busiest first, then what the app is waiting for.
fn servers(conns: &[&Conn], names: &HashMap<IpAddr, String>, split: bool) -> (Vec<NetServer>, usize) {
    struct Server {
        ips: Vec<IpAddr>,
        ports: Vec<(bool, u16)>,
        count: usize,
        closing: usize,
        down: f64,
        up: f64,
        public: bool,
    }
    let mut by: HashMap<String, Server> = HashMap::new();
    let (mut inside, mut open_tcp, mut own_tcp, mut udp) = (0, Vec::new(), Vec::new(), Vec::new());
    for c in conns {
        match c.remote {
            Some((ip, _)) if ip.is_loopback() => inside += 1,
            Some((ip, port)) => {
                let host = names.get(&ip).cloned().unwrap_or_else(|| ip.to_string());
                let s = by.entry(host).or_insert(Server { ips: Vec::new(), ports: Vec::new(), count: 0, closing: 0, down: 0.0, up: 0.0, public: is_public(ip) });
                if !s.ips.contains(&ip) {
                    s.ips.push(ip);
                }
                if !s.ports.contains(&(c.udp, port)) {
                    s.ports.push((c.udp, port));
                }
                s.count += 1;
                s.closing += (c.state == State::Closing) as usize;
                s.down += c.down;
                s.up += c.up;
            }
            None if c.udp => udp.push(c.port),
            None if c.local.is_loopback() => own_tcp.push(c.port),
            None => open_tcp.push(c.port),
        }
    }
    let mut list: Vec<(String, Server)> = by.into_iter().collect();
    list.sort_by(|(an, a), (bn, b)| b.public.cmp(&a.public).then((b.down + b.up).total_cmp(&(a.down + a.up))).then(b.count.cmp(&a.count)).then(an.cmp(bn)));
    let hidden = list.len().saturating_sub(SERVERS_SHOWN);
    let mut out: Vec<NetServer> = list
        .into_iter()
        .take(SERVERS_SHOWN)
        .map(|(host, s)| {
            let mut about: Vec<String> = Vec::new();
            if s.ips[0].to_string() != host {
                about.push(if s.ips.len() > 1 { format!("{} addresses", s.ips.len()) } else { s.ips[0].to_string() });
            }
            about.extend(s.ports.iter().take(3).map(|(u, p)| port_name(*u, *p)));
            if !s.public {
                about.push("home network".into());
            }
            if s.count > 1 {
                about.push(format!("{} connections", s.count));
            }
            if s.closing == s.count {
                about.push("closing".into());
            }
            let speed = |v| if split { bits(v) } else { "".into() };
            NetServer { host: host.into(), about: about.join(" · ").into(), down: speed(s.down), up: speed(s.up) }
        })
        .collect();
    let mut waiting = |ports: &mut Vec<u16>, host: &str, about: &str| {
        ports.sort_unstable();
        ports.dedup();
        if !ports.is_empty() {
            let shown: Vec<String> = ports.iter().take(8).map(u16::to_string).collect();
            let more = if ports.len() > 8 { format!(" and {} more", ports.len() - 8) } else { String::new() };
            let word = if ports.len() == 1 { "Port" } else { "Ports" };
            out.push(NetServer { host: host.into(), about: slint::format!("{word} {}{more}. {about}", shown.join(", ")), ..Default::default() });
        }
    };
    waiting(&mut open_tcp, "Accepts incoming connections", "Other devices can reach this if your firewall lets them.");
    waiting(&mut own_tcp, "Accepts connections from this PC", "Only apps on this PC can reach it.");
    waiting(&mut udp, "Open UDP ports", if split { "Servers appear above when there is traffic." } else { "Windows does not record who these talk to." });
    if inside > 0 {
        out.push(NetServer { host: "Other apps on this PC".into(), about: if inside == 1 { "1 connection".into() } else { slint::format!("{inside} connections") }, ..Default::default() });
    }
    (out, hidden)
}

impl NetPage {
    pub fn new(rows: Rc<VecModel<NetRow>>) -> Self {
        NetPage {
            conns: Vec::new(), names: Arc::default(), ready: false, error: None, activity: HashMap::new(), seen: None,
            picked: None, scope: 0, sort: 1, down: true, rows, blank: Plot::default(),
        }
    }

    pub fn take(&mut self, c: Conns) {
        (self.conns, self.names, self.error, self.ready) = (c.list, c.names, c.error, true);
    }

    /// Keeps the "Recent activity" list of every app.
    pub fn note(&mut self, procs: &[Proc], groups: &HashMap<Id, String>) {
        let now = Instant::now();
        let secs = self.seen.map_or(0.0, |t| (now - t).as_secs_f64());
        self.seen = Some(now);
        let mut sums: HashMap<&str, f64> = HashMap::new();
        for p in procs {
            if let (Some(n), Some(g)) = (p.net.filter(|n| *n > 0.0), groups.get(&(p.pid, p.create))) {
                *sums.entry(g).or_default() += n;
            }
        }
        for (g, n) in &sums {
            if *n >= BUSY && !self.activity.contains_key(*g) {
                self.activity.insert(g.to_string(), Activity::default());
            }
        }
        for (g, a) in &mut self.activity {
            let n = sums.get(g.as_str()).copied().unwrap_or(0.0);
            a.burst += n * secs;
            if n >= BUSY {
                a.last = Some(now);
                if !a.on {
                    a.on = true;
                    a.log.push_front(("Became active".into(), sys::clock()));
                }
            } else if a.on && a.last.is_some_and(|t| now - t >= QUIET) {
                a.on = false;
                a.log.push_front((format!("Went quiet after {}", size(a.burst)), sys::clock()));
                a.burst = 0.0;
            } else if !a.on {
                a.burst = 0.0;
            }
            a.log.truncate(8);
        }
    }
}

impl App {
    fn online(&self) -> Vec<Online<'_>> {
        let by_pid: HashMap<u32, &Proc> = self.procs.iter().map(|p| (p.pid, p)).collect();
        let mut out: HashMap<&str, Online> = HashMap::new();
        for c in &self.net.conns {
            let Some(p) = by_pid.get(&c.pid) else { continue };
            let Some(key) = self.groups.get(&(p.pid, p.create)) else { continue };
            out.entry(key).or_insert_with(|| Online { key: key.clone(), ps: Vec::new(), conns: Vec::new(), s: sums(&[]), internet: false }).conns.push(c);
        }
        for p in &self.procs {
            if let Some(o) = self.groups.get(&(p.pid, p.create)).and_then(|k| out.get_mut(k.as_str())) {
                o.ps.push(p);
            }
        }
        let mut out: Vec<Online> = out.into_values().collect();
        for o in &mut out {
            o.s = sums(&o.ps);
            // An app that only uses UDP has no visible server, but its traffic still gives it away.
            let hidden = o.s.net_total > 0.0 && !o.conns.iter().any(|c| c.remote.is_some_and(|r| !r.0.is_loopback())) && self.net.activity.contains_key(&o.key);
            o.internet = hidden || o.conns.iter().any(|c| c.remote.is_some_and(|r| is_public(r.0)));
        }
        out
    }

    fn history(&self, ps: &[&Proc], f: fn(&Series) -> &VecDeque<f32>) -> Vec<f32> {
        let mut out = vec![0.0; POINTS];
        for s in ps.iter().filter_map(|p| self.series.get(&(p.pid, p.create))).map(f) {
            for (i, v) in s.iter().rev().enumerate() {
                out[POINTS - 1 - i] += v;
            }
        }
        let seen = self.totals.len().min(POINTS);
        out.split_off(POINTS - seen)
    }

    fn traffic(&self, ps: &[&Proc], split: bool, w: f32, h: f32) -> Plot {
        let draw = |lines: &[(&[f32], graph::Ink)], top| plot(lines, top, (w, h), self.scale(), Unit::Network, Clock::Processes);
        if split {
            let (d, u) = (self.history(ps, |s| &s.down), self.history(ps, |s| &s.up));
            if d.iter().chain(&u).all(|v| *v < 64.0) {
                return self.net.blank.clone();
            }
            let top = ceiling(&d, 4096.0).max(ceiling(&u, 4096.0));
            return draw(&[(&u, graph::SENDING), (&d, graph::ACCENT)], top);
        }
        let n = self.history(ps, |s| &s.net);
        if n.iter().all(|v| *v < 64.0) { self.net.blank.clone() } else { draw(&[(&n, graph::ACCENT)], ceiling(&n, 4096.0)) }
    }

    fn status(&self, o: &Online) -> (SharedString, i32) {
        if let Some((s, tone)) = doing(o.s.net, o.s.split) {
            return (s.into(), tone);
        }
        let last = self.net.activity.get(&o.key).and_then(|a| a.last);
        let text = match last {
            _ if o.s.net.is_none() => "Connected. Its speed needs administrator rights.".into(),
            Some(t) if t.elapsed() < QUIET => "Active just now".into(),
            Some(t) => format!("Quiet, last active {}", ago(t.elapsed().as_secs())),
            None if o.internet => "Connected, quiet".into(),
            None if o.conns.iter().any(|c| c.remote.is_some_and(|r| !r.0.is_loopback())) => "Home network only".into(),
            None => "Waiting for connections".into(),
        };
        (text.into(), 0)
    }

    pub(super) fn show_connections(&mut self) {
        let split = self.procs.iter().any(|p| p.split.is_some());
        self.main.set_net_split(split);
        self.main.set_net_trouble(self.net.error.map_or_else(Default::default, |e| slint::format!("Windows did not let AuraScope listen to network events (error {e}), so speeds are combined.")));
        let down: Vec<f32> = self.totals.iter().map(|t| t.down as f32).collect();
        let up: Vec<f32> = self.totals.iter().map(|t| t.up as f32).collect();
        let top = ceiling(&down, 125_000.0).max(ceiling(&up, 125_000.0));
        let w = self.main.get_net_plot_width().clamp(100.0, 4000.0);
        self.main.set_net_graph(plot(&[(&up, graph::SENDING), (&down, graph::ACCENT)], top, (w, 82.0), self.scale(), Unit::Network, Clock::Pc));
        self.main.set_net_top(bits(top as f64));
        if let Some(t) = self.totals.back() {
            self.main.set_net_down(bits(t.down));
            self.main.set_net_up(bits(t.up));
        }
        if !self.net.ready {
            return;
        }

        let all = self.online();
        let out: Vec<&Online> = all.iter().filter(|o| o.internet).collect();
        let busy = out.iter().filter(|o| self.net.activity.get(&o.key).is_some_and(|a| a.on)).count();
        let most = out.iter().filter(|o| o.s.net.unwrap_or(0.0) >= BUSY).max_by(|a, b| a.s.net.unwrap_or(0.0).total_cmp(&b.s.net.unwrap_or(0.0)));
        let mut say = format!("{busy} of {} connected apps {} active.", out.len(), if busy == 1 { "is" } else { "are" });
        if let Some(m) = most {
            say += &format!(" {}{}", lead(&m.ps).name, if busy > 1 { " the most." } else { "." });
        }
        let count = out.len() as i32;

        let q = self.query.trim().to_lowercase();
        // Sorted by recent average, so rows do not jump about with every packet.
        let recent = |ps: &[&Proc], f: fn(&Series) -> &VecDeque<f32>| self.history(ps, f).iter().rev().take(20).sum::<f32>() as f64;
        let mut shown: Vec<(usize, f64, String, Online)> = all
            .into_iter()
            .filter(|o| match self.net.scope {
                0 => o.internet,
                1 => !o.internet,
                _ => true,
            })
            .filter(|o| matches(&q, o, &self.net.names))
            .map(|o| {
                let v = match self.net.sort {
                    0 => 0.0,
                    1 if split => recent(&o.ps, |s| &s.down),
                    1 => recent(&o.ps, |s| &s.net),
                    2 => recent(&o.ps, |s| &s.up),
                    _ => o.s.net_total,
                };
                let rank = if self.hold { self.ranks.get(o.key.as_str()).copied().unwrap_or(usize::MAX) } else { 0 };
                (rank, v, lead(&o.ps).name.to_lowercase(), o)
            })
            .collect();
        let (by_name, down) = (self.net.sort == 0, self.net.down);
        shown.sort_by(|a, b| {
            let turn = |o: std::cmp::Ordering, yes: bool| if yes { o.reverse() } else { o };
            a.0.cmp(&b.0)
                .then_with(|| turn(a.1.total_cmp(&b.1), down))
                .then_with(|| if by_name { std::cmp::Ordering::Equal } else { b.3.s.net_total.total_cmp(&a.3.s.net_total) })
                .then_with(|| turn(a.2.cmp(&b.2), by_name && down))
                .then_with(|| a.3.key.cmp(&b.3.key))
        });

        let speed = |v: Option<f64>| v.map_or("–".into(), bits);
        let mut rows = Vec::new();
        let mut leads = Vec::new();
        for (.., o) in &shown {
            let first = lead(&o.ps);
            let (status, tone) = self.status(o);
            leads.push(first.clone());
            rows.push(NetRow {
                key: o.key.as_str().into(),
                name: first.name.as_ref().into(),
                letter: letter(&first.name),
                status,
                tone,
                down: speed(o.s.split.map(|s| s.0).or(o.s.net)),
                up: speed(o.s.split.map(|s| s.1)),
                total: if o.s.net.is_some() { size(o.s.net_total) } else { "–".into() },
                graph: self.traffic(&o.ps, split, 118.0, 28.0),
                selected: self.net.picked.as_ref() == Some(&o.key),
                ..Default::default()
            });
        }
        drop(shown);
        for (r, p) in rows.iter_mut().zip(&leads) {
            (r.icon, r.has_icon) = self.icon(p);
        }
        if !self.hold {
            self.ranks = rows.iter().enumerate().map(|(i, r)| (r.key.clone(), i)).collect();
        }
        sync(&self.net.rows, rows);
        self.main.set_net_say(say.into());
        self.main.set_net_count(count);
        self.show_connection_detail(split);
    }

    fn show_connection_detail(&mut self, split: bool) {
        let detail = self.net.picked.as_ref().and_then(|k| {
            let all = self.online();
            let o = all.iter().find(|o| o.key == *k)?;
            let first = lead(&o.ps).clone();
            let (status, tone) = self.status(o);
            let (servers, hidden) = servers(&o.conns, &self.net.names, split);
            let log: Vec<Fact> = self.net.activity.get(k).map(|a| a.log.iter().map(|(a, b)| Fact { key: a.into(), value: b.into() }).collect()).unwrap_or_default();
            let speed = |v: Option<f64>| v.map_or("–".into(), bits);
            let d = NetDetail {
                name: first.name.as_ref().into(),
                letter: letter(&first.name),
                status,
                tone,
                graph: self.traffic(&o.ps, split, 278.0, 70.0),
                down: speed(o.s.split.map(|s| s.0).or(o.s.net)),
                up: speed(o.s.split.map(|s| s.1)),
                total: if o.s.net.is_some() { size(o.s.net_total) } else { "–".into() },
                since: if o.s.net.is_some() { "The total counts from when the app opened.".into() } else { "".into() },
                servers: ModelRc::new(VecModel::from(servers)),
                more: if hidden > 0 { slint::format!("and {hidden} more") } else { "".into() },
                log: ModelRc::new(VecModel::from(log)),
                ..Default::default()
            };
            Some((d, first))
        });
        self.main.set_has_net_detail(detail.is_some());
        match detail {
            Some((mut d, first)) => {
                (d.icon, d.has_icon) = self.icon(&first);
                self.main.set_net_detail(d);
            }
            // The app closed its last connection.
            None => self.net.picked = None,
        }
    }

    /// The same app, as the Processes page refers to it.
    pub(super) fn picked_connection(&self) -> Option<Pick> {
        let k = self.net.picked.as_ref()?;
        let ps = self.members(&Pick::Group(k.clone()));
        Some(if ps.len() == 1 { Pick::One((ps[0].pid, ps[0].create)) } else { Pick::Group(k.clone()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn(udp: bool, port: u16, remote: Option<(&str, u16)>, local: &str) -> Conn {
        let state = if remote.is_some() { State::Open } else { State::Listening };
        Conn { pid: 1, udp, state, local: local.parse().unwrap(), port, remote: remote.map(|(a, p)| (a.parse().unwrap(), p)), down: 0.0, up: 0.0 }
    }

    #[test]
    fn says_what_is_happening() {
        assert_eq!(doing(Some(100.0), None), None);
        assert_eq!(doing(Some(5000.0), None).unwrap().0, "Using the network");
        assert_eq!(doing(None, Some((9000.0, 100.0))).unwrap().0, "Downloading");
        assert_eq!(doing(None, Some((100.0, 9000.0))).unwrap(), ("Uploading", 2));
        assert_eq!(doing(None, Some((5000.0, 4000.0))).unwrap().0, "Sending and receiving");
        assert_eq!(size(300.0), "1 KB");
        assert_eq!(ago(130), "2 min ago");
    }

    #[test]
    fn merges_connections_by_server() {
        let c = [
            conn(false, 5001, Some(("1.2.3.4", 443)), "10.0.0.2"),
            conn(false, 5002, Some(("1.2.3.5", 443)), "10.0.0.2"),
            conn(false, 5003, Some(("10.0.0.9", 445)), "10.0.0.2"),
            conn(false, 5004, Some(("127.0.0.1", 9)), "127.0.0.1"),
            conn(false, 80, None, "0.0.0.0"),
            conn(false, 81, None, "127.0.0.1"),
            conn(true, 5353, None, "0.0.0.0"),
        ];
        let names = HashMap::from([("1.2.3.4".parse().unwrap(), "a.example".to_string()), ("1.2.3.5".parse().unwrap(), "a.example".to_string())]);
        let (s, hidden) = servers(&c.iter().collect::<Vec<_>>(), &names, false);
        let hosts: Vec<&str> = s.iter().map(|s| s.host.as_str()).collect();
        assert_eq!(hosts, ["a.example", "10.0.0.9", "Accepts incoming connections", "Accepts connections from this PC", "Open UDP ports", "Other apps on this PC"]);
        assert_eq!(s[0].about, "2 addresses · HTTPS, port 443 · 2 connections");
        assert_eq!(s[1].about, "TCP port 445 · home network");
        assert_eq!(hidden, 0);
    }
}
