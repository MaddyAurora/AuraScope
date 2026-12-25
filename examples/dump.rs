//! Prints one reading as text, to compare with other tools.
#[allow(dead_code)]
#[path = "../src/sys.rs"]
mod sys;
#[allow(dead_code)]
#[path = "../src/net.rs"]
mod net;
use std::time::{Duration, Instant};
fn main() {
    let mut c = sys::Collector::new();
    for _ in 0..8 { std::thread::sleep(Duration::from_millis(250)); c.snapshot(true, true); }
    std::thread::sleep(Duration::from_secs(1));
    let t0 = Instant::now();
    let s = c.snapshot(true, true);
    let full = t0.elapsed();
    std::thread::sleep(Duration::from_secs(1));
    let t0 = Instant::now(); c.snapshot(false, false); let light = t0.elapsed();
    let mb = 1048576.0;
    let t = &s.totals;
    println!("time full {full:?} compact {light:?} pending {}", c.pending);
    println!("cpu {:.1}% threads {}", t.cpu.iter().sum::<f32>() / t.cpu.len() as f32, t.cpu.len());
    println!("mem {:.0}/{:.0} MB cached {:.0} commit {:.0}/{:.0}", t.mem_used / mb, t.mem_total / mb, t.cached / mb, t.committed / mb, t.commit_limit / mb);
    for (g, u) in c.gpus.iter().zip(&t.gpu) { println!("gpu {} {:.1}% {:.0}/{:.0} MB", g.name, u.0, u.1 / mb, g.vram / mb); }
    for (d, v) in c.disks.iter().zip(&t.disk) { println!("disk {} [{}] {} {:.2} MB/s", d.index, d.letters, d.media, v / mb); }
    println!("net down {:.1} up {:.1} KB/s", t.down / 1024.0, t.up / 1024.0);
    let mut p = s.procs.unwrap();
    println!("processes {} no-path {} icons {}", p.len(), p.iter().filter(|p| p.info.is_none()).count(), p.iter().filter(|p| p.info.as_ref().is_some_and(|i| i.icon.is_some())).count());
    for x in p.iter().filter(|p| p.info.is_none()) { print!("{} ", x.exe); } println!();
    println!("critical: {:?}", p.iter().filter(|p| p.critical).map(|p| &*p.exe).collect::<Vec<_>>());
    p.sort_by(|a, b| b.mem.total_cmp(&a.mem));
    for x in p.iter().take(25) { println!("{:>6} {:<28.28} {:<22.22} {:?} cpu {:.1} mem {:.0} gpu {:.1} vram {:.0} on {} io {:.0}K crit {} thr {}", x.pid, x.name, x.exe, x.kind, x.cpu, x.mem / mb, x.gpu, x.vram / mb, x.gpu_idx, x.io / 1024.0, x.critical, x.threads); }
}
