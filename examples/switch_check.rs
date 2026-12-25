//! Checks the parts of the Startup and Services pages that need administrator rights, using only
//! things it makes itself: two services that do nothing, and one startup entry. It removes them
//! again and writes what happened to the file given as the first argument.
#[allow(dead_code)]
#[path = "../src/net.rs"]
mod net;
#[allow(dead_code)]
#[path = "../src/services.rs"]
mod services;
#[allow(dead_code)]
#[path = "../src/startup.rs"]
mod startup;
#[allow(dead_code)]
#[path = "../src/sys.rs"]
mod sys;

use std::collections::HashMap;
use std::process::Command;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicPtr, Ordering::Relaxed};
use windows_sys::Win32::System::Services::*;

const A: &str = "AuraScopeTestA";
const B: &str = "AuraScopeTestB";
const ENTRY: &str = "AuraScope test";
const RUN: &str = r"HKLM\Software\Microsoft\Windows\CurrentVersion\Run";
const APPROVED: &str = r"HKLM\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

static STATUS: AtomicPtr<std::ffi::c_void> = AtomicPtr::new(null_mut());

fn tell(state: u32) {
    let s = SERVICE_STATUS { dwServiceType: SERVICE_WIN32_OWN_PROCESS, dwCurrentState: state, dwControlsAccepted: SERVICE_ACCEPT_STOP, dwWin32ExitCode: 0, dwServiceSpecificExitCode: 0, dwCheckPoint: 0, dwWaitHint: 0 };
    unsafe { SetServiceStatus(STATUS.load(Relaxed) as _, &s) };
}

unsafe extern "system" fn control(c: u32) {
    if c == SERVICE_CONTROL_STOP {
        tell(SERVICE_STOPPED);
    }
}

unsafe extern "system" fn service(_: u32, _: *mut windows_sys::core::PWSTR) {
    STATUS.store(RegisterServiceCtrlHandlerW(sys::wide("").as_ptr(), Some(control)) as _, Relaxed);
    tell(SERVICE_RUNNING);
}

fn run(program: &str, args: &[&str]) -> bool {
    Command::new(program).args(args).output().is_ok_and(|o| o.status.success())
}

fn state(name: &str) -> u32 {
    services::list(&HashMap::new()).iter().find(|s| &*s.name == name).map_or(0, |s| s.state)
}

fn check() -> Vec<String> {
    let mut out = Vec::new();
    let mut say = |what: &str, ok: bool| out.push(format!("{} {what}", if ok { "ok    " } else { "FAILED" }));
    let exe = std::env::current_exe().unwrap().to_string_lossy().to_string();
    let path = format!("\"{exe}\" --service");
    say("make two services", run("sc", &["create", A, "binPath=", &path, "start=", "demand"]) && run("sc", &["create", B, "binPath=", &path, "start=", "demand", "depend=", A]));
    let r = services::switch(B, true, &[]);
    say(&format!("start B, which brings A along: {r:?}"), r.is_ok() && state(A) == 4 && state(B) == 4);
    let needs = services::dependents(A);
    say(&format!("A is needed by {needs:?}"), needs.len() == 1 && needs[0].0 == B);
    let r = services::switch(A, false, &[]);
    say(&format!("stopping A without naming B refuses: {r:?}"), r.is_err() && state(A) == 4 && state(B) == 4);
    let r = services::switch(A, false, &[B.to_string()]);
    say(&format!("stop both: {r:?}"), r.is_ok() && state(A) == 1 && state(B) == 1);
    run("sc", &["config", A, "start=", "disabled"]);
    let r = services::switch(A, true, &[]);
    say(&format!("a disabled one does not start: {r:?}"), r.is_err());

    say("make a startup entry for all users", run("reg", &["add", RUN, "/v", ENTRY, "/d", r"C:\Windows\System32\notepad.exe", "/f"]));
    let find = || startup::list().into_iter().find(|i| i.registered() == ENTRY);
    for on in [false, true] {
        let r = find().map(|i| startup::switch(&i, on));
        say(&format!("switch it {}: {r:?}", if on { "on" } else { "off" }), matches!(r, Some(Ok(()))) && find().is_some_and(|i| i.on == on && i.for_everyone()));
    }
    out
}

fn main() {
    let arg = std::env::args().nth(1).unwrap_or_default();
    if arg == "--service" {
        let mut name = sys::wide("");
        let table = [SERVICE_TABLE_ENTRYW { lpServiceName: name.as_mut_ptr(), lpServiceProc: Some(service) }, SERVICE_TABLE_ENTRYW { lpServiceName: null_mut(), lpServiceProc: None }];
        unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
        return;
    }
    let mut out = if state(A) + state(B) > 0 || !sys::is_admin() { vec!["FAILED it needs administrator rights, and no leftovers".into()] } else { std::panic::catch_unwind(check).unwrap_or(vec!["FAILED it crashed".into()]) };
    for s in [B, A] {
        run("sc", &["stop", s]);
        run("sc", &["delete", s]);
    }
    run("reg", &["delete", RUN, "/v", ENTRY, "/f"]);
    run("reg", &["delete", APPROVED, "/v", ENTRY, "/f"]);
    std::thread::sleep(std::time::Duration::from_millis(500));
    let gone = state(A) + state(B) == 0 && !startup::list().iter().any(|i| i.registered() == ENTRY);
    out.push(format!("{} everything removed again", if gone { "ok    " } else { "FAILED" }));
    let _ = std::fs::write(arg, out.join("\n"));
}
