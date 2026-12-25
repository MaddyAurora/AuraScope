//! Apps that open when the user signs in: where Windows keeps them, and switching them off and on
//! the way Task Manager does, by marking them rather than deleting them.
use std::path::Path;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND};
use windows_sys::Win32::Storage::Packaging::Appx::{GetPackagePathByFullName, GetPackagesByPackageFamily};
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::UI::Shell::SHLoadIndirectString;

use crate::sys::{from_wide, read_exe, version_text, wide};

const RUN: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN32: &str = "Software\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\Run";
const APPROVED: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved";
const PACKAGED: &str = "Software\\Classes\\Local Settings\\Software\\Microsoft\\Windows\\CurrentVersion\\AppModel\\SystemAppData";

/// Where the on/off mark of an item lives.
#[derive(Clone, Debug, PartialEq)]
enum Mark {
    /// For everyone on this PC or not, which list, and the item's name in it.
    Approved(bool, &'static str, String),
    /// A Store app's key, which only the user it belongs to has.
    Packaged(String),
}

#[derive(Clone)]
pub struct Item {
    pub name: String,
    pub maker: String,
    /// The program it starts. Empty if that is one of Windows' own launchers.
    pub path: String,
    pub missing: bool,
    pub on: bool,
    /// Set by the PC's administrator through a policy.
    pub fixed: bool,
    pub icon: Option<Vec<u8>>,
    mark: Mark,
}

impl Item {
    pub fn key(&self) -> String {
        format!("{:?}", self.mark)
    }
    /// The name it was registered under, which can differ from the program's own.
    pub fn registered(&self) -> &str {
        match &self.mark {
            Mark::Approved(_, _, n) | Mark::Packaged(n) => n.rsplit('\\').next().unwrap_or(n),
        }
    }
    /// It starts for every user, so changing it takes administrator rights.
    pub fn for_everyone(&self) -> bool {
        matches!(self.mark, Mark::Approved(true, ..))
    }
}

struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        unsafe { RegCloseKey(self.0) };
    }
}

impl Key {
    fn open(root: HKEY, path: &str) -> Option<Key> {
        let mut k = null_mut();
        (unsafe { RegOpenKeyExW(root, wide(path).as_ptr(), 0, KEY_READ, &mut k) } == 0).then_some(Key(k))
    }

    fn create(root: HKEY, path: &str) -> Result<Key, u32> {
        let mut k = null_mut();
        match unsafe { RegCreateKeyExW(root, wide(path).as_ptr(), 0, null(), 0, KEY_SET_VALUE | KEY_QUERY_VALUE, null(), &mut k, null_mut()) } {
            0 => Ok(Key(k)),
            e => Err(e),
        }
    }

    fn values(&self) -> Vec<(String, u32, Vec<u8>)> {
        let (mut name, mut data) = (vec![0u16; 16384], vec![0u8; 65536]);
        (0..)
            .map_while(|i| {
                let (mut n, mut size, mut kind) = (name.len() as u32, data.len() as u32, 0);
                let got = unsafe { RegEnumValueW(self.0, i, name.as_mut_ptr(), &mut n, null(), &mut kind, data.as_mut_ptr(), &mut size) };
                (got == 0).then(|| (String::from_utf16_lossy(&name[..n as usize]), kind, data[..size as usize].to_vec()))
            })
            .collect()
    }

    fn keys(&self) -> Vec<String> {
        let mut name = [0u16; 256];
        (0..)
            .map_while(|i| {
                let mut n = 256;
                let got = unsafe { RegEnumKeyExW(self.0, i, name.as_mut_ptr(), &mut n, null(), null_mut(), null_mut(), null_mut()) };
                (got == 0).then(|| String::from_utf16_lossy(&name[..n as usize]))
            })
            .collect()
    }

    fn get(&self, name: &str) -> Option<Vec<u8>> {
        let mut data = [0u8; 64];
        let mut size = 64;
        let got = unsafe { RegQueryValueExW(self.0, wide(name).as_ptr(), null(), null_mut(), data.as_mut_ptr(), &mut size) };
        (got == 0).then(|| data[..size as usize].to_vec())
    }

    fn number(&self, name: &str) -> Option<u32> {
        Some(u32::from_le_bytes(self.get(name)?.try_into().ok()?))
    }

    fn remove(&self, name: &str) -> Result<(), u32> {
        match unsafe { RegDeleteValueW(self.0, wide(name).as_ptr()) } {
            0 | ERROR_FILE_NOT_FOUND => Ok(()),
            e => Err(e),
        }
    }

    fn set(&self, name: &str, kind: u32, data: &[u8]) -> Result<(), u32> {
        match unsafe { RegSetValueExW(self.0, wide(name).as_ptr(), 0, kind, data.as_ptr(), data.len() as u32) } {
            0 => Ok(()),
            e => Err(e),
        }
    }
}

fn text(data: &[u8]) -> String {
    let w: Vec<u16> = data.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|c| *c != 0).collect();
    String::from_utf16_lossy(&w)
}

/// Fills in names like %ProgramFiles%.
fn expand(s: &str) -> String {
    let mut parts = s.split('%');
    let mut out = parts.next().unwrap_or("").to_string();
    let mut inside = true;
    for p in parts {
        match std::env::var(p) {
            Ok(v) if inside && !p.is_empty() => {
                out += &v;
                inside = false;
            }
            _ => {
                if inside {
                    out.push('%');
                }
                out += p;
                inside = true;
            }
        }
    }
    out
}

/// Splits a command into its program and the rest. Paths with spaces are often not quoted.
fn program(cmd: &str, exists: &dyn Fn(&str) -> bool) -> (String, String) {
    let cmd = cmd.trim();
    if let Some((exe, rest)) = cmd.strip_prefix('"').and_then(|c| c.split_once('"')) {
        return (exe.to_string(), rest.trim().to_string());
    }
    let ends = cmd.match_indices([' ', ',']).map(|m| m.0).chain([cmd.len()]);
    for end in ends {
        for exe in [cmd[..end].to_string(), format!("{}.exe", &cmd[..end])] {
            if exists(&exe) {
                return (exe, cmd[end..].trim_start_matches([' ', ',']).to_string());
            }
        }
    }
    // The file is gone. It most likely ended in .exe.
    let end = cmd.to_ascii_lowercase().find(".exe").map(|i| i + 4).or(cmd.find(' ')).unwrap_or(cmd.len());
    (cmd[..end].to_string(), cmd[end..].trim().to_string())
}

fn is_file(p: &str) -> bool {
    Path::new(p).is_file()
}

/// Programs that only start something else, so their own name says nothing.
fn is_launcher(path: &str) -> bool {
    let file = path.rsplit('\\').next().unwrap_or(path).to_ascii_lowercase();
    matches!(file.trim_end_matches(".exe"), "rundll32" | "cmd" | "powershell" | "pwsh" | "wscript" | "cscript" | "mshta" | "explorer" | "msiexec" | "regsvr32" | "conhost")
}

/// Many apps start through an updater, which is told which program to open. This finds the
/// newest version of that program.
fn behind_updater(path: &str, args: &str) -> Option<String> {
    let exe = args.split_once("--processStart")?.1.trim_start_matches([' ', '=']).split([' ', '"']).find(|s| !s.is_empty())?;
    let version = |n: &str| n.strip_prefix("app-").map(|v| v.split('.').map(|x| x.parse().unwrap_or(0)).collect::<Vec<u32>>());
    std::fs::read_dir(Path::new(path).parent()?)
        .ok()?
        .flatten()
        .filter_map(|d| Some((version(&d.file_name().to_string_lossy())?, d.path().join(exe))))
        .filter(|d| d.1.is_file())
        .max()
        .map(|d| d.1.to_string_lossy().to_string())
}

fn item(name: String, cmd: &str, titled: bool, on: bool, mark: Mark) -> Item {
    let (mut path, rest) = program(&expand(cmd), &is_file);
    if !path.contains('\\') {
        let root = std::env::var("SystemRoot").unwrap_or_default();
        path = format!("{root}\\System32\\{path}");
        if !is_file(&path) && is_file(&format!("{path}.exe")) {
            path += ".exe";
        }
    }
    let missing = !is_file(&path);
    if is_launcher(&path) {
        let maker = version_text(&wide(&program(&rest, &is_file).0), "CompanyName").unwrap_or_default();
        return Item { name, maker, path: String::new(), missing, on, fixed: false, icon: None, mark };
    }
    let shown = behind_updater(&path, &rest).unwrap_or_else(|| path.clone());
    let maker = version_text(&wide(&shown), "CompanyName").unwrap_or_default();
    // Updaters that start the real app are named after what they do.
    let known = version_text(&wide(&shown), "FileDescription").filter(|d| !titled && !d.is_empty() && !d.to_lowercase().contains("update"));
    let icon = read_exe(shown, false).icon;
    Item { name: known.unwrap_or(name), maker, path, missing, on, fixed: false, icon, mark }
}

fn marked_on(root: HKEY, list: &str, name: &str) -> bool {
    // Items without a mark start. An odd first byte means off.
    Key::open(root, &format!("{APPROVED}\\{list}")).and_then(|k| k.get(name)).and_then(|v| v.first().copied()).is_none_or(|b| b & 1 == 0)
}

fn shortcut(path: &str) -> Option<String> {
    use windows::core::{Interface, HSTRING};
    use windows::Win32::System::Com::{CoCreateInstance, IPersistFile, CLSCTX_INPROC_SERVER, STGM_READ};
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        link.cast::<IPersistFile>().ok()?.Load(&HSTRING::from(path), STGM_READ).ok()?;
        let (mut to, mut args) = ([0u16; 1024], [0u16; 1024]);
        link.GetPath(&mut to, null_mut(), 0).ok()?;
        let _ = link.GetArguments(&mut args);
        let to = from_wide(to.as_ptr());
        (!to.is_empty()).then(|| format!("\"{to}\" {}", from_wide(args.as_ptr())))
    }
}

/// The value of an attribute in an XML tag.
fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let at = tag.find(&format!(" {name}=\""))? + name.len() + 3;
    tag[at..].split('"').next()
}

/// A startup task in an app's manifest: the name it goes by, and its program.
fn manifest_task<'a>(xml: &'a str, id: &str) -> Option<(&'a str, &'a str)> {
    let at = xml.match_indices("StartupTask ").map(|m| m.0).find(|at| attribute(xml[*at..].split('>').next().unwrap_or(""), "TaskId") == Some(id))?;
    let last = |tag: &str| xml[..at].rfind(tag).and_then(|i| xml[i..].split('>').next());
    let exe = last("Extension Category=").and_then(|t| attribute(t, "Executable")).or_else(|| last("<Application ").and_then(|t| attribute(t, "Executable")));
    Some((attribute(xml[at..].split('>').next()?, "DisplayName").unwrap_or(""), exe.unwrap_or("")))
}

/// Looks up a name that an app keeps in its translations.
fn resource(s: &str, full: &str) -> Option<String> {
    let Some(id) = s.strip_prefix("ms-resource:") else { return (!s.is_empty()).then(|| s.replace("&amp;", "&")) };
    let package = full.split('_').next().unwrap_or(full);
    let id = if id.starts_with("//") { format!("ms-resource:{id}") } else { format!("ms-resource://{package}/resources/{}", id.trim_start_matches('/')) };
    let mut out = [0u16; 256];
    let got = unsafe { SHLoadIndirectString(wide(&format!("@{{{full}?{id}}}")).as_ptr(), out.as_mut_ptr(), 256, null()) };
    (got == 0).then(|| unsafe { from_wide(out.as_ptr()) }).filter(|s| !s.is_empty())
}

/// The full name and folder of an installed app, from its family name.
fn package(family: &str) -> Option<(String, String)> {
    unsafe {
        let family = wide(family);
        let (mut count, mut len) = (0, 0);
        GetPackagesByPackageFamily(family.as_ptr(), &mut count, null_mut(), &mut len, null_mut());
        if count == 0 {
            return None;
        }
        let (mut names, mut buf) = (vec![null_mut(); count as usize], vec![0u16; len as usize]);
        if GetPackagesByPackageFamily(family.as_ptr(), &mut count, names.as_mut_ptr(), &mut len, buf.as_mut_ptr()) != 0 {
            return None;
        }
        let (mut path, mut n) = ([0u16; 1024], 1024);
        (GetPackagePathByFullName(names[0], &mut n, path.as_mut_ptr()) == 0).then(|| (from_wide(names[0]), from_wide(path.as_ptr())))
    }
}

fn packaged() -> Vec<Item> {
    let Some(root) = Key::open(HKEY_CURRENT_USER, PACKAGED) else { return Vec::new() };
    let mut out = Vec::new();
    for family in root.keys() {
        let tasks: Vec<(String, u32)> = Key::open(root.0, &family)
            .map(|k| k.keys().into_iter().filter_map(|id| Some((id.clone(), Key::open(k.0, &id)?.number("State")?))).collect())
            .unwrap_or_default();
        if tasks.is_empty() {
            continue;
        }
        let Some((full, dir)) = package(&family) else { continue };
        let Ok(xml) = std::fs::read_to_string(format!("{dir}\\AppxManifest.xml")) else { continue };
        let inner = |tag: &str| xml.split_once(&format!("<{tag}>")).and_then(|x| x.1.split('<').next()).unwrap_or("");
        for (id, state) in tasks {
            let Some((title, exe)) = manifest_task(&xml, &id) else { continue };
            let path = format!("{dir}\\{}", exe.replace('/', "\\"));
            let info = read_exe(path.clone(), false);
            out.push(Item {
                name: resource(title, &full).or_else(|| resource(inner("DisplayName"), &full)).unwrap_or(info.title),
                maker: resource(inner("PublisherDisplayName"), &full).unwrap_or_default(),
                missing: !is_file(&path),
                path,
                on: matches!(state, 2 | 4),
                fixed: state > 2,
                icon: info.icon,
                mark: Mark::Packaged(format!("{PACKAGED}\\{family}\\{id}")),
            });
        }
    }
    out
}

/// Takes a moment, as it opens every program. Call it from a thread of its own.
pub fn list() -> Vec<Item> {
    let _ = unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED) };
    let mut out = packaged();
    for (all, path, approved) in [(false, RUN, "Run"), (true, RUN, "Run"), (true, RUN32, "Run32")] {
        let root = if all { HKEY_LOCAL_MACHINE } else { HKEY_CURRENT_USER };
        for (name, kind, data) in Key::open(root, path).map(|k| k.values()).unwrap_or_default() {
            let cmd = text(&data);
            if !matches!(kind, REG_SZ | REG_EXPAND_SZ) || cmd.trim().is_empty() || name.is_empty() {
                continue;
            }
            let on = marked_on(root, approved, &name);
            out.push(item(name.clone(), &cmd, false, on, Mark::Approved(all, approved, name)));
        }
    }
    for (all, var) in [(false, "APPDATA"), (true, "ProgramData")] {
        let root = if all { HKEY_LOCAL_MACHINE } else { HKEY_CURRENT_USER };
        let dir = format!("{}\\Microsoft\\Windows\\Start Menu\\Programs\\Startup", std::env::var(var).unwrap_or_default());
        for f in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let (file, path) = (f.file_name().to_string_lossy().to_string(), f.path().to_string_lossy().to_string());
            if file.eq_ignore_ascii_case("desktop.ini") || !is_file(&path) {
                continue;
            }
            let stem = file.rsplit_once('.').map_or(file.as_str(), |x| x.0).to_string();
            let cmd = if file.to_lowercase().ends_with(".lnk") { shortcut(&path) } else { None }.unwrap_or(format!("\"{path}\""));
            let on = marked_on(root, "StartupFolder", &file);
            out.push(item(stem, &cmd, true, on, Mark::Approved(all, "StartupFolder", file)));
        }
    }
    out.sort_by_cached_key(|i| (i.name.to_lowercase(), i.key()));
    out
}

const OWN: &str = "AuraScope";
const SETTINGS: &str = "Software\\AuraScope";

pub fn setting(name: &str) -> Option<u32> {
    Key::open(HKEY_CURRENT_USER, SETTINGS)?.number(name)
}

pub fn set_setting(name: &str, value: u32) {
    let _ = Key::create(HKEY_CURRENT_USER, SETTINGS).and_then(|k| k.set(name, REG_DWORD, &value.to_le_bytes()));
}

fn this_program() -> String {
    std::env::current_exe().map(|p| p.to_string_lossy().to_string()).unwrap_or_default()
}

fn own_entry(run: &str, approved: &str) -> bool {
    let here = Key::open(HKEY_CURRENT_USER, run).and_then(|k| k.values().into_iter().find(|v| v.0 == OWN)).is_some_and(|v| program(&text(&v.2), &is_file).0.eq_ignore_ascii_case(&this_program()));
    here && Key::open(HKEY_CURRENT_USER, approved).and_then(|k| k.get(OWN)).and_then(|v| v.first().copied()).is_none_or(|b| b & 1 == 0)
}

fn set_own_entry(run: &str, approved: &str, on: bool) -> Result<(), u32> {
    let k = Key::create(HKEY_CURRENT_USER, run)?;
    if on {
        let cmd: Vec<u8> = wide(&format!("\"{}\" --tray", this_program())).iter().flat_map(|c| c.to_le_bytes()).collect();
        k.set(OWN, REG_SZ, &cmd)?;
    } else {
        k.remove(OWN)?;
    }
    // An old mark could keep it switched off.
    Key::create(HKEY_CURRENT_USER, approved)?.remove(OWN)
}

/// Whether this copy of AuraScope opens when the user signs in.
pub fn opens_at_sign_in() -> bool {
    own_entry(RUN, &format!("{APPROVED}\\Run"))
}

pub fn open_at_sign_in(on: bool) -> Result<(), String> {
    set_own_entry(RUN, &format!("{APPROVED}\\Run"), on).map_err(|e| std::io::Error::from_raw_os_error(e as i32).to_string())
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Twelve bytes: the mark, and when it was switched off.
fn marked(old: Option<u8>, on: bool, unix: u64) -> [u8; 12] {
    let mut v = [0u8; 12];
    v[0] = if on { old.unwrap_or(2) & !1 } else { old.unwrap_or(2) | 1 };
    if !on {
        v[4..].copy_from_slice(&((unix + 11_644_473_600) * 10_000_000).to_le_bytes());
    }
    v
}

fn write(root: HKEY, path: &str, name: &str, on: bool) -> Result<(), u32> {
    let k = Key::create(root, path)?;
    k.set(name, REG_BINARY, &marked(k.get(name).and_then(|v| v.first().copied()), on, now()))
}

pub fn switch(i: &Item, on: bool) -> Result<(), String> {
    match &i.mark {
        Mark::Approved(all, list, name) => write(if *all { HKEY_LOCAL_MACHINE } else { HKEY_CURRENT_USER }, &format!("{APPROVED}\\{list}"), name, on),
        Mark::Packaged(path) => Key::create(HKEY_CURRENT_USER, path).and_then(|k| {
            k.set("State", REG_DWORD, &(if on { 2u32 } else { 1 }).to_le_bytes())?;
            if on { k.set("UserEnabledStartupOnce", REG_DWORD, &1u32.to_le_bytes()) } else { k.set("LastDisabledTime", REG_DWORD, &(now() as u32).to_le_bytes()) }
        }),
    }
    .map_err(|e| if e == ERROR_ACCESS_DENIED { "This takes administrator rights.".into() } else { std::io::Error::from_raw_os_error(e as i32).to_string() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_commands() {
        let there = |p: &str| p == "C:\\Program Files\\A B\\c.exe" || p == "C:\\x.dll";
        assert_eq!(program("\"C:\\q r\\s.exe\" -a", &there), ("C:\\q r\\s.exe".into(), "-a".into()));
        assert_eq!(program("C:\\Program Files\\A B\\c.exe -a b", &there), ("C:\\Program Files\\A B\\c.exe".into(), "-a b".into()));
        assert_eq!(program("C:\\Program Files\\A B\\c", &there).0, "C:\\Program Files\\A B\\c.exe");
        assert_eq!(program("C:\\x.dll,Run", &there), ("C:\\x.dll".into(), "Run".into()));
        assert_eq!(program("C:\\gone app\\x.exe /b", &there), ("C:\\gone app\\x.exe".into(), "/b".into()));
        assert!(is_launcher("C:\\Windows\\System32\\RunDll32.exe") && !is_launcher("C:\\a\\steam.exe"));
        assert_eq!(expand("100% %nope_x% %SystemRoot%\\a"), format!("100% %nope_x% {}\\a", std::env::var("SystemRoot").unwrap()));
    }

    #[test]
    fn reads_manifests() {
        let xml = r#"<Application Id="App" Executable="a.exe"><x:Extension Category="windows.startupTask"><x:StartupTask TaskId="T1" Enabled="true" DisplayName="Name"/></x:Extension></Application><Application Id="B" Executable="b.exe"><x:Extension Category="windows.startupTask" Executable="c/d.exe"><x:StartupTask TaskId="T2"/>"#;
        assert_eq!(manifest_task(xml, "T1"), Some(("Name", "a.exe")));
        assert_eq!(manifest_task(xml, "T2"), Some(("", "c/d.exe")));
        assert_eq!(manifest_task(xml, "T3"), None);
    }

    #[test]
    fn marks_like_task_manager() {
        assert_eq!(marked(None, true, 0), [2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(marked(Some(6), false, 0)[0], 7);
        assert_eq!(marked(Some(7), true, 5)[0], 6);
        // 2021-01-01 as Windows writes it.
        assert_eq!(marked(Some(2), false, 1_609_459_200)[4..], 132_539_328_000_000_000u64.to_le_bytes());
    }

    /// Uses a key of its own, never the real startup list.
    #[test]
    fn switches_a_throwaway_item() {
        let path = format!("Software\\AuraScope test {}", std::process::id());
        let on = || Key::open(HKEY_CURRENT_USER, &path).unwrap().get("x").unwrap()[0] & 1 == 0;
        write(HKEY_CURRENT_USER, &path, "x", false).unwrap();
        let off = !on();
        write(HKEY_CURRENT_USER, &path, "x", true).unwrap();
        let back = on();
        unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, wide(&path).as_ptr()) };
        assert!(off && back && Key::open(HKEY_CURRENT_USER, &path).is_none());
    }

    /// Uses keys of its own, never the real startup list.
    #[test]
    fn opens_itself_at_sign_in() {
        let base = format!("Software\\AuraScope test own {}", std::process::id());
        let (run, marks) = (format!("{base}\\Run"), format!("{base}\\Marks"));
        let mut seen = vec![own_entry(&run, &marks)];
        set_own_entry(&run, &marks, true).unwrap();
        seen.push(own_entry(&run, &marks));
        let cmd = text(&Key::open(HKEY_CURRENT_USER, &run).unwrap().values()[0].2);
        // Switched off in Task Manager, then on again here.
        write(HKEY_CURRENT_USER, &marks, OWN, false).unwrap();
        seen.push(own_entry(&run, &marks));
        set_own_entry(&run, &marks, true).unwrap();
        seen.push(own_entry(&run, &marks));
        set_own_entry(&run, &marks, false).unwrap();
        seen.push(own_entry(&run, &marks));
        let left = Key::open(HKEY_CURRENT_USER, &run).unwrap().values().len();
        for k in [&run, &marks, &base] {
            unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, wide(k).as_ptr()) };
        }
        assert_eq!(seen, [false, true, false, true, false]);
        assert!(cmd.starts_with('"') && cmd.ends_with("\" --tray") && left == 0);
    }

    #[test]
    #[ignore = "prints this PC's list"]
    fn print_list() {
        let t = std::time::Instant::now();
        let l = list();
        eprintln!("{} in {:?}", l.len(), t.elapsed());
        for i in l {
            eprintln!("{:3} | {} | {} | {} | icon {} missing {} all {}", if i.on { "on" } else { "off" }, i.name, i.maker, i.path, i.icon.is_some(), i.missing, i.for_everyone());
        }
    }
}
