//! Windows services: listing, starting and stopping them.
use std::collections::HashMap;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::Services::*;

use crate::sys::{from_wide, wide};

/// What rarely changes about a service, so it is read once per visit to the page.
pub struct Config {
    pub about: String,
    pub starts: &'static str,
    pub disabled: bool,
    /// Whether this user may start or stop it.
    pub may_start: bool,
    pub may_stop: bool,
}

#[derive(Clone)]
pub struct Service {
    pub name: Arc<str>,
    pub title: String,
    pub state: u32,
    /// It listens to requests to stop.
    pub stoppable: bool,
    pub config: Arc<Config>,
}

struct Handle(SC_HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseServiceHandle(self.0) };
    }
}

fn manager() -> Option<Handle> {
    let h = unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT | SC_MANAGER_ENUMERATE_SERVICE) };
    (!h.is_null()).then_some(Handle(h))
}

fn open(m: &Handle, name: &str, access: u32) -> Result<Handle, u32> {
    let h = unsafe { OpenServiceW(m.0, wide(name).as_ptr(), access) };
    if h.is_null() { Err(unsafe { GetLastError() }) } else { Ok(Handle(h)) }
}

fn config(m: &Handle, name: &str) -> Config {
    let mut c = Config { about: String::new(), starts: "Unknown", disabled: false, may_start: open(m, name, SERVICE_START).is_ok(), may_stop: open(m, name, SERVICE_STOP).is_ok() };
    let Ok(s) = open(m, name, SERVICE_QUERY_CONFIG) else { return c };
    // Windows never needs more than 8 KB here.
    let mut buf = [0u64; 1024];
    let mut need = 0;
    unsafe {
        let mut late: SERVICE_DELAYED_AUTO_START_INFO = zeroed();
        QueryServiceConfig2W(s.0, SERVICE_CONFIG_DELAYED_AUTO_START_INFO, (&mut late as *mut SERVICE_DELAYED_AUTO_START_INFO).cast(), size_of::<SERVICE_DELAYED_AUTO_START_INFO>() as u32, &mut need);
        if QueryServiceConfigW(s.0, buf.as_mut_ptr().cast(), 8192, &mut need) != 0 {
            c.starts = match (*buf.as_ptr().cast::<QUERY_SERVICE_CONFIGW>()).dwStartType {
                SERVICE_AUTO_START if late.fDelayedAutostart != 0 => "Automatic, later",
                SERVICE_AUTO_START => "Automatic",
                SERVICE_DEMAND_START => "Manual",
                SERVICE_DISABLED => "Disabled",
                _ => "With Windows",
            };
            c.disabled = c.starts == "Disabled";
        }
        if QueryServiceConfig2W(s.0, SERVICE_CONFIG_DESCRIPTION, buf.as_mut_ptr().cast(), 8192, &mut need) != 0 {
            let about = from_wide((*buf.as_ptr().cast::<SERVICE_DESCRIPTIONW>()).lpDescription);
            // One that starts with @ could not be translated.
            c.about = if about.starts_with('@') { String::new() } else { about.split_whitespace().collect::<Vec<_>>().join(" ") };
        }
    }
    c
}

/// `known` saves asking again about services seen before.
pub fn list(known: &HashMap<Arc<str>, Arc<Config>>) -> Vec<Service> {
    let Some(m) = manager() else { return Vec::new() };
    let mut out = Vec::new();
    unsafe {
        let (mut need, mut n, mut resume) = (0u32, 0u32, 0u32);
        EnumServicesStatusExW(m.0, SC_ENUM_PROCESS_INFO, SERVICE_WIN32, SERVICE_STATE_ALL, null_mut(), 0, &mut need, &mut n, &mut resume, null());
        let mut buf = vec![0u64; need as usize / 8 + 1024];
        resume = 0;
        if EnumServicesStatusExW(m.0, SC_ENUM_PROCESS_INFO, SERVICE_WIN32, SERVICE_STATE_ALL, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut need, &mut n, &mut resume, null()) != 0 {
            for s in std::slice::from_raw_parts(buf.as_ptr().cast::<ENUM_SERVICE_STATUS_PROCESSW>(), n as usize) {
                let name: Arc<str> = from_wide(s.lpServiceName).into();
                let st = &s.ServiceStatusProcess;
                let config = known.get(&name).cloned().unwrap_or_else(|| Arc::new(config(&m, &name)));
                out.push(Service { title: from_wide(s.lpDisplayName), state: st.dwCurrentState, stoppable: st.dwControlsAccepted & SERVICE_ACCEPT_STOP != 0, name, config });
            }
        }
    }
    out.sort_by_cached_key(|s| s.title.to_lowercase());
    out
}

/// Running services that need this one, in the order they must stop: internal and shown names.
pub fn dependents(name: &str) -> Vec<(String, String)> {
    let Some(s) = manager().and_then(|m| open(&m, name, SERVICE_ENUMERATE_DEPENDENTS).ok()) else { return Vec::new() };
    let (mut need, mut n) = (0, 0);
    unsafe {
        EnumDependentServicesW(s.0, SERVICE_ACTIVE, null_mut(), 0, &mut need, &mut n);
        let mut buf = vec![0u64; need as usize / 8 + 1];
        if need == 0 || EnumDependentServicesW(s.0, SERVICE_ACTIVE, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut need, &mut n) == 0 {
            return Vec::new();
        }
        std::slice::from_raw_parts(buf.as_ptr().cast::<ENUM_SERVICE_STATUSW>(), n as usize).iter().map(|d| (from_wide(d.lpServiceName), from_wide(d.lpDisplayName))).collect()
    }
}

fn explain(e: u32) -> String {
    match e {
        ERROR_ACCESS_DENIED => "This takes administrator rights, or Windows protects it.".into(),
        ERROR_SERVICE_DISABLED => "It is disabled in Windows.".into(),
        ERROR_DEPENDENT_SERVICES_RUNNING => "Other running services need it.".into(),
        ERROR_SERVICE_REQUEST_TIMEOUT => "It did not answer.".into(),
        e => std::io::Error::from_raw_os_error(e as i32).to_string(),
    }
}

/// Waits up to 30 seconds for a state. A service that stops while starting ends the wait too.
fn wait(s: &Handle, want: u32) -> Result<(), String> {
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        let mut st: SERVICE_STATUS_PROCESS = unsafe { zeroed() };
        let mut need = 0;
        if unsafe { QueryServiceStatusEx(s.0, SC_STATUS_PROCESS_INFO, (&mut st as *mut SERVICE_STATUS_PROCESS).cast(), size_of::<SERVICE_STATUS_PROCESS>() as u32, &mut need) } == 0 {
            return Err(explain(unsafe { GetLastError() }));
        }
        if st.dwCurrentState == want {
            return Ok(());
        }
        if want == SERVICE_RUNNING && st.dwCurrentState == SERVICE_STOPPED {
            return Err(if st.dwWin32ExitCode == 0 { "It had nothing to do and stopped again.".into() } else { explain(st.dwWin32ExitCode) });
        }
        if Instant::now() > end {
            return Err("It is taking longer than 30 seconds.".into());
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

fn stop(m: &Handle, name: &str) -> Result<(), String> {
    let s = open(m, name, SERVICE_STOP | SERVICE_QUERY_STATUS).map_err(explain)?;
    let mut st: SERVICE_STATUS = unsafe { zeroed() };
    if unsafe { ControlService(s.0, SERVICE_CONTROL_STOP, &mut st) } == 0 {
        match unsafe { GetLastError() } {
            ERROR_SERVICE_NOT_ACTIVE => return Ok(()),
            // Already on its way.
            ERROR_SERVICE_CANNOT_ACCEPT_CTRL if st.dwCurrentState == SERVICE_STOP_PENDING => {}
            e => return Err(explain(e)),
        }
    }
    wait(&s, SERVICE_STOPPED)
}

/// Starts a service, or stops it and `also`, the services that need it. This waits, so it does
/// not belong on the UI thread. Anything that needs it and is not in `also` makes it refuse.
pub fn switch(name: &str, run: bool, also: &[String]) -> Result<(), String> {
    let m = manager().ok_or("Windows' service list is not available.")?;
    if run {
        let s = open(&m, name, SERVICE_START | SERVICE_QUERY_STATUS).map_err(explain)?;
        if unsafe { StartServiceW(s.0, 0, null()) } == 0 {
            match unsafe { GetLastError() } {
                ERROR_SERVICE_ALREADY_RUNNING => return Ok(()),
                e => return Err(explain(e)),
            }
        }
        return wait(&s, SERVICE_RUNNING);
    }
    let needs = dependents(name);
    if let Some((_, title)) = needs.iter().find(|d| !also.contains(&d.0)) {
        return Err(format!("{title} started needing it. Try again."));
    }
    for (d, title) in needs {
        stop(&m, &d).map_err(|e| format!("{title} needs it and did not stop. {e}"))?;
    }
    stop(&m, name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads only. No test starts or stops a real service.
    #[test]
    fn lists_services() {
        let all = list(&HashMap::new());
        let rpc = all.iter().find(|s| &*s.name == "RpcSs").expect("every Windows has this one");
        assert_eq!((rpc.state, rpc.stoppable, rpc.config.starts), (SERVICE_RUNNING, false, "Automatic"));
        assert!(!rpc.config.about.is_empty());
        // Some services hide this from ordinary users, but never all of them.
        assert!(all.iter().any(|s| !dependents(&s.name).is_empty()));
        assert!(!open(&manager().unwrap(), "no such service", SERVICE_START).is_ok_and(|_| true));
        let t = Instant::now();
        let known = all.iter().map(|s| (s.name.clone(), s.config.clone())).collect();
        assert_eq!(list(&known).len(), all.len());
        eprintln!("{} services, again in {:?}", all.len(), t.elapsed());
    }

    #[test]
    #[ignore = "prints this PC's list"]
    fn print_list() {
        for s in list(&HashMap::new()) {
            eprintln!("SVC|{}|{}|{}|{}", s.name, s.title, s.state, s.config.starts);
        }
    }

    #[test]
    fn explains_a_missing_service() {
        assert!(switch("AuraScope no such service", true, &[]).unwrap_err().len() > 10);
        assert!(switch("AuraScope no such service", false, &[]).is_err());
    }
}
