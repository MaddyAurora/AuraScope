//! Checks the parts of the Connections page that need administrator rights: download and upload
//! apart, speed per server, and server names. Downloads about 14 MB at a fixed 1 MB/s with curl,
//! then writes what was measured to the file given as the first argument.
#[allow(dead_code)]
#[path = "../src/net.rs"]
mod net;
#[allow(dead_code)]
#[path = "../src/sys.rs"]
mod sys;
use std::fmt::Write;
use std::time::Duration;

fn main() {
    let mut out = format!("administrator: {}\n", sys::is_admin());
    let mut c = sys::Collector::new();
    c.snapshot(true, true); // start listening before curl looks up its server
    std::thread::sleep(Duration::from_millis(500));
    let mut child = std::process::Command::new("curl")
        .args(["-s", "--limit-rate", "1M", "-m", "15", "-o", "NUL", "https://static.rust-lang.org/dist/rust-1.80.0-x86_64-pc-windows-msvc.msi"])
        .spawn()
        .expect("curl comes with Windows");
    for i in 0..14 {
        std::thread::sleep(Duration::from_secs(1));
        let s = c.snapshot(true, true);
        let conns = s.conns.unwrap();
        let procs = s.procs.unwrap();
        let (d, u) = procs.iter().filter_map(|p| p.split).fold((0.0, 0.0), |a, s| (a.0 + s.0, a.1 + s.1));
        let _ = writeln!(out, "   all processes down {d:.0} up {u:.0}");
        let p = procs.into_iter().find(|p| p.pid == child.id());
        let _ = writeln!(out, "{i}: trace error {:?}, names known {}, curl {:?}, all adapters down {:.0} up {:.0}", conns.error, conns.names.len(), p.map(|p| (p.net, p.split, p.net_total)), s.totals.down, s.totals.up);
        for c in conns.list.iter().filter(|c| c.pid == child.id()) {
            let _ = writeln!(out, "   {:?} {:?} down {:.0} up {:.0} name {:?}", c.remote, c.state, c.down, c.up, c.remote.and_then(|r| conns.names.get(&r.0)));
        }
    }
    let _ = child.wait();
    let started = std::time::Instant::now();
    let _ = writeln!(out, "earlier lookups: {:?} in {:?}", net::earlier_lookups().map(|l| l.len()), started.elapsed());
    let _ = writeln!(out, "starting a trace directly: {:?}", net::Trace::start().err());
    match std::env::args().nth(1) {
        Some(f) => std::fs::write(f, out).unwrap(),
        None => print!("{out}"),
    }
}
