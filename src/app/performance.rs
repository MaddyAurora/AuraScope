//! The Performance page: one resource at a time, in full.
use super::*;

/// Order of the resources, the same as `meters()`.
const CPU: i32 = 0;
const MEMORY: i32 = 1;
const GPU: i32 = 2;
const VRAM: i32 = 3;
const DISK: i32 = 4;

/// The Processes column that shows each resource.
pub(super) fn column(resource: i32) -> i32 {
    [2, 3, 4, 5, 6, 7][resource.clamp(0, 5) as usize]
}

/// How many graphs of at least `least` wide fit side by side, at most `most`. Full rows are
/// preferred when that costs no more than half the columns.
fn fit(width: f32, least: f32, most: usize, count: usize) -> usize {
    let n = (((width + 10.0) / (least + 10.0)) as usize).clamp(1, most.max(1));
    (n.div_ceil(2)..=n).rev().find(|c| count.is_multiple_of(*c)).unwrap_or(n)
}

fn up_time(ms: u64) -> String {
    let m = ms / 60_000;
    match (m / 1440, m / 60 % 24, m % 60) {
        (0, 0, m) => format!("{m} min"),
        (0, h, m) => format!("{h} h {m} min"),
        (d, h, _) => format!("{d} d {h} h"),
    }
}

/// Drive sizes the way Explorer writes them.
fn room(v: f64) -> String {
    let gb = v / MIB / 1024.0;
    if gb >= 1000.0 { format!("{:.2} TB", gb / 1024.0) } else { format!("{gb:.0} GB") }
}

impl App {
    fn drive_name(&self, d: &Disk) -> SharedString {
        if d.letters.is_empty() { slint::format!("Disk {}", d.index) } else { slint::format!("Disk {} ({})", d.index, d.letters) }
    }

    /// The five apps using most of a resource.
    fn users(&self, resource: i32) -> Vec<PerfUser> {
        let mut by: HashMap<&str, Vec<&Proc>> = HashMap::new();
        for p in &self.procs {
            if let Some(g) = self.groups.get(&(p.pid, p.create)) {
                by.entry(g).or_default().push(p);
            }
        }
        let mut all: Vec<(f64, SharedString, Vec<&Proc>, &str)> = by
            .into_iter()
            .filter_map(|(key, ps)| {
                let s = sums(&ps);
                let (v, text, least) = match resource {
                    CPU => (s.cpu as f64, pct(s.cpu), 0.05),
                    MEMORY => (s.mem, mem(s.mem), MIB),
                    GPU => (s.gpu as f64, pct(s.gpu), 0.05),
                    VRAM => (s.vram, mem(s.vram), MIB),
                    DISK => (s.io, bytes(s.io), 512.0),
                    _ => (s.net.unwrap_or(0.0), bits(s.net.unwrap_or(0.0)), 62.5),
                };
                (v >= least).then_some((v, text, ps, key))
            })
            .collect();
        all.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.3.cmp(b.3)));
        all.into_iter()
            .take(5)
            .map(|(_, value, ps, key)| {
                let pick = if ps.len() > 1 { Pick::Group(key.into()) } else { Pick::One((ps[0].pid, ps[0].create)) };
                PerfUser { key: pick.key(), name: lead(&ps).name.as_ref().into(), value }
            })
            .collect()
    }

    pub(super) fn show_performance(&mut self) {
        let Some(t) = self.totals.back() else { return };
        let r = self.resource;
        let width = self.main.get_perf_plot_width().clamp(200.0, 4000.0);
        let hist = |f: &dyn Fn(&Totals) -> f64| self.totals.iter().map(|t| f(t) as f32).collect::<Vec<f32>>();
        let unit = match r {
            CPU | GPU => Unit::Percent,
            MEMORY | VRAM => Unit::Memory,
            DISK => Unit::Disk,
            _ => Unit::Network,
        };
        let big = |lines: &[(&[f32], graph::Ink)], top: f32| {
            plot(lines, top, (width - 2.0, 180.0), self.scale(), unit, Clock::Pc)
        };
        let parts_n = match r {
            CPU => t.cpu.len(),
            GPU | VRAM => self.gpus.len(),
            DISK => self.disks.len(),
            _ => 2,
        };
        let cols = if r == CPU { fit(width, 88.0, 8, parts_n) } else { fit(width, 170.0, parts_n.min(4), parts_n) };
        let part_w = (width - 10.0 * (cols as f32 - 1.0)) / cols as f32 - 2.0;
        let small = |v: &[f32], top: f32| self.graph(v, top, part_w, 50.0, unit);
        let part = |name: SharedString, value: SharedString, sub: SharedString, graph: Plot| PerfPart { name, value, sub, graph, note: "".into() };
        let fact = |k: &str, v: SharedString| Fact { key: k.into(), value: v };
        let span = |v: &[f32], f: &dyn Fn(f64) -> SharedString| vec![fact("Average", f(avg(v) as f64)), fact("Highest", f(v.iter().copied().fold(0.0, f32::max) as f64))];
        let percent = |v: f64| pct(v as f32);

        let mut p = Perf { cols: cols as i32, users_title: "Using it most".into(), ..Default::default() };
        let (facts, parts): (Vec<Fact>, Vec<PerfPart>) = match r {
            CPU => {
                let v = hist(&|t| avg(&t.cpu) as f64);
                (p.label, p.value, p.hardware) = ("CPU".into(), pct(avg(&t.cpu)), slint::format!("{}, {} threads", self.machine.cpu, t.cpu.len()));
                (p.graph, p.top, p.parts_title) = (big(&[(&v, graph::ACCENT)], 100.0), "100%".into(), "Each thread".into());
                let mut facts = span(&v, &percent);
                facts.push(fact("Speed", if t.speed > 0.0 { slint::format!("{:.2} GHz", t.speed) } else { "–".into() }));
                facts.push(fact("PC running for", up_time(sys::up_time_ms()).into()));
                facts.push(fact("Processes", slint::format!("{}", t.processes)));
                facts.push(fact("Threads", slint::format!("{}", t.threads)));
                let parts = (0..t.cpu.len()).map(|i| part(slint::format!("Thread {i}"), pct(t.cpu[i]), "".into(), small(&hist(&|t| t.cpu.get(i).copied().unwrap_or(0.0) as f64), 100.0))).collect();
                (facts, parts)
            }
            MEMORY => {
                let v = hist(&|t| t.mem_used);
                (p.label, p.value) = ("Memory".into(), slint::format!("{} of {}", mem(t.mem_used), mem(t.mem_total)));
                p.hardware = self.machine.memory.as_str().into();
                (p.graph, p.top, p.parts_title) = (big(&[(&v, graph::ACCENT)], t.mem_total as f32), mem(t.mem_total), "More detail".into());
                let mut facts = span(&v, &mem);
                facts.push(fact("Available", mem(t.mem_total - t.mem_used)));
                facts.push(fact("In use", pct((t.mem_used / t.mem_total * 100.0) as f32)));
                let parts = vec![
                    part("Cached files".into(), mem(t.cached), "Given back when needed".into(), small(&hist(&|t| t.cached), t.mem_total as f32)),
                    part("Committed".into(), mem(t.committed), slint::format!("Promised to programs, limit {}", mem(t.commit_limit)), small(&hist(&|t| t.committed), t.commit_limit as f32)),
                ];
                (facts, parts)
            }
            GPU | VRAM => {
                let load = |t: &Totals| t.gpu.iter().map(|g| g.0).fold(0.0, f32::max) as f64;
                let used = |t: &Totals| t.gpu.iter().map(|g| g.1).sum::<f64>();
                let all: f64 = self.gpus.iter().map(|g| g.vram).sum();
                let n = self.gpus.len();
                let at = |t: &Totals, i: usize| t.gpu.get(i).copied().unwrap_or((0.0, 0.0));
                p.parts_title = if n == 1 { "Graphics card".into() } else { "Each graphics card".into() };
                let v = if r == GPU { hist(&load) } else { hist(&used) };
                if r == GPU {
                    (p.label, p.value, p.top) = ("GPU".into(), pct(load(t) as f32), "100%".into());
                    p.hardware = if n == 1 { self.gpus[0].name.as_str().into() } else { slint::format!("Showing the busiest of {n} cards") };
                    p.graph = big(&[(&v, graph::ACCENT)], 100.0);
                } else {
                    (p.label, p.value, p.top) = ("VRAM".into(), mem(used(t)), mem(all));
                    p.hardware = if n == 1 { slint::format!("{} on {}", mem(all), self.gpus[0].name) } else { slint::format!("{} across {n} cards", mem(all)) };
                    p.graph = big(&[(&v, graph::ACCENT)], all as f32);
                    // Windows counts memory that apps share once for each, so these can exceed the total.
                    p.users_title = "Using it most, shared memory included".into();
                }
                let parts = self
                    .gpus
                    .iter()
                    .enumerate()
                    .map(|(i, g)| {
                        let now = at(t, i);
                        if r == GPU {
                            part(g.name.as_str().into(), pct(now.0), slint::format!("VRAM {} of {}", mem(now.1), mem(g.vram)), small(&hist(&|t| at(t, i).0 as f64), 100.0))
                        } else {
                            part(g.name.as_str().into(), mem(now.1), slint::format!("of {}, load {}", mem(g.vram), pct(now.0)), small(&hist(&|t| at(t, i).1), g.vram as f32))
                        }
                    })
                    .collect();
                (if r == GPU { span(&v, &percent) } else { span(&v, &mem) }, parts)
            }
            DISK => {
                let sum = |t: &Totals, f: fn(&sys::DiskUse) -> f64| t.disk_use.iter().map(f).sum::<f64>();
                let (read, write) = (hist(&|t| sum(t, |d| d.read)), hist(&|t| sum(t, |d| d.write)));
                let both = hist(&|t| sum(t, |d| d.read + d.write));
                let top = ceiling(&read, 5.0 * MIB as f32).max(ceiling(&write, 5.0 * MIB as f32));
                let n = self.disks.len();
                (p.label, p.value, p.hardware) = ("Disk".into(), bytes(t.disk.iter().sum()), if n == 1 { "1 drive".into() } else { slint::format!("{n} drives") });
                (p.graph, p.top, p.parts_title) = (big(&[(&write, graph::SENDING), (&read, graph::ACCENT)], top), bytes(top as f64), "Each drive".into());
                (p.first, p.second) = (slint::format!("Read {}", bytes(sum(t, |d| d.read))), slint::format!("Write {}", bytes(sum(t, |d| d.write))));
                p.users_title = "Reading and writing most, network included".into();
                let one = |t: &Totals, i: usize| t.disk_use.get(i).copied().unwrap_or_default();
                // One scale for all drives, so they can be compared.
                let peak = ceiling(&hist(&|t| t.disk_use.iter().map(|d| d.read.max(d.write)).fold(0.0, f64::max)), 5.0 * MIB as f32);
                let parts = self
                    .disks
                    .iter()
                    .enumerate()
                    .map(|(i, d)| {
                        let now = one(t, i);
                        let mut sub = format!("{} busy", if now.busy < 0.5 { "0%".into() } else { slint::format!("{:.0}%", now.busy) });
                        if d.total > 0.0 {
                            sub += &format!(", {} free", room(d.free));
                        }
                        let (read, write) = (hist(&|t| one(t, i).read), hist(&|t| one(t, i).write));
                        let graph = plot(&[(&write, graph::SENDING), (&read, graph::ACCENT)], peak, (part_w, 50.0), self.scale(), unit, Clock::Pc);
                        let mut p = part(self.drive_name(d), bytes(now.read + now.write), sub.into(), graph);
                        p.note = if d.model.is_empty() { d.media.into() } else { d.model.as_str().into() };
                        p
                    })
                    .collect();
                let mut facts = span(&both, &bytes);
                let (free, total) = self.disks.iter().fold((0.0, 0.0), |a, d| (a.0 + d.free, a.1 + d.total));
                facts.push(fact("Free space", room(free).into()));
                facts.push(fact("Total space", room(total).into()));
                (facts, parts)
            }
            _ => {
                let (down, up) = (hist(&|t| t.down), hist(&|t| t.up));
                let both = hist(&|t| t.down + t.up);
                let top = ceiling(&down, 125_000.0).max(ceiling(&up, 125_000.0));
                (p.label, p.value, p.hardware) = ("Network".into(), bits(t.down + t.up), t.adapter.as_ref().into());
                (p.graph, p.top, p.parts_title) = (big(&[(&up, graph::SENDING), (&down, graph::ACCENT)], top), bits(top as f64), "By direction".into());
                (p.first, p.second) = (slint::format!("Download {}", bits(t.down)), slint::format!("Upload {}", bits(t.up)));
                // Upload is usually far smaller, so each direction gets a scale of its own here.
                let (dt, ut) = (ceiling(&down, 12_500.0), ceiling(&up, 12_500.0));
                let parts = vec![
                    part("Download".into(), bits(t.down), slint::format!("Top of chart: {}", bits(dt as f64)), small(&down, dt)),
                    part("Upload".into(), bits(t.up), slint::format!("Top of chart: {}", bits(ut as f64)), plot(&[(&up, graph::SENDING)], ut, (part_w, 50.0), self.scale(), unit, Clock::Pc)),
                ];
                (span(&both, &bits), parts)
            }
        };
        p.has_sub = r != CPU;
        p.has_note = r == DISK;
        let old = self.main.get_perf();
        p.facts = renew(old.facts, facts);
        p.parts = renew(old.parts, parts);
        p.users = renew(old.users, self.users(r));
        self.main.set_perf(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lays_out_and_words_figures() {
        assert_eq!(fit(700.0, 88.0, 8, 16), 4, "16 threads in full rows");
        assert_eq!(fit(800.0, 170.0, 4, 7), 4, "no full rows possible");
        assert_eq!(fit(2000.0, 88.0, 8, 16), 8, "never more than asked for");
        assert_eq!(fit(50.0, 88.0, 8, 16), 1);
        assert_eq!(up_time(59 * 60_000), "59 min");
        assert_eq!(up_time(26 * 3_600_000), "1 d 2 h");
        assert_eq!(room(1_000_202_273_280.0), "932 GB");
        assert_eq!(room(2.0 * 1024.0 * 1024.0 * MIB), "2.00 TB");
    }
}
