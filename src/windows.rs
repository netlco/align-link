//! ALIGN LINK ON WINDOWS. The buyer double-clicks `Align Link.exe`; it opens no window (the
//! release build is a Windows-subsystem app, main.rs), installs itself for this user and starts at every login.
//!
//! ```kv
//! double-click (no arguments)  copies itself to %LOCALAPPDATA%\Programs\Align Link\Align Link.exe (no admin), clears
//!                              its downloaded-file mark there (the buyer already chose Run anyway), names that copy
//!                              under HKCU ...\CurrentVersion\Run as "Align Link", starts it and quits
//! the installed copy           opened by a double-click itself: names itself in Run and serves
//! --from-login                 Windows' own start at login: serves, waiting for port 47800 if another copy holds it
//! --uninstall                  removes the login start (the folder can then be deleted)
//! any other argument           serves in front as the bare binary does (--port, --allow-origin, --foreground)
//! the copy fails               serves from where it is until sign-out, Run left as it was (never a path outside the
//!                              install folder), so the buyer is never left with nothing
//! an older copy is running     ended first by its exe path (the installed one, or one moved aside earlier), and the
//!                              port given 5 s to free, so the new copy serves now, not after sign-out; a moved-aside
//!                              copy left behind is removed at the next start
//! from the Store's MSIX        serves, whatever the arguments (`--uninstall` does nothing): Windows installs it and
//!                              starts it at login (the manifest's StartupTask, windows/msix/), so none of the above runs
//! ```
//!
//! The Store's package is the only way it ships; the zip's self-install stays for testing.
//! Packaged or not is read from GetCurrentPackageFullName (`is_packaged`).
//!
//! Why the Run key and not a shortcut in the Startup folder: both start a program every time this user logs on, with
//! no admin (HKEY_CURRENT_USER\...\Run, Microsoft Learn, learn.microsoft.com/windows/win32/setupapi/
//! run-and-runonce-registry-keys, read 24 Nov 2026 7:45 AM: a command line of 260 characters at most, and a program
//! started from the key must not write to it, so the login copy never does); a .lnk needs the COM IShellLink
//! interface, while the Run value is one registry call.
//!
//! The log: when Windows gives the app no stderr (a double-click), it goes to %LOCALAPPDATA%\Align Link\Align Link.log,
//! started afresh past 1 MB; a terminal or a parent with a pipe keeps its own.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const FROM_LOGIN: &str = "--from-login";
pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub const RUN_VALUE: &str = "Align Link";
const EXE_NAME: &str = "Align Link.exe";
const ASIDE_NAME: &str = "Align Link.old.exe";
const LOG_MAX: u64 = 1 << 20;

/// What `main` does next: serve here, or stop because another copy (or nothing) has it.
pub enum Next {
    Serve,
    Done,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Install,
    Uninstall,
    Serve,
    /// `--uninstall` in the Store's package: Windows removes the app (Settings, Apps) and its startup task with it, so
    /// there is nothing of ours to remove and no Run value to touch.
    Leave,
}

/// A double-click passes no argument; anything else is a terminal, a test or the login start. From the Store's package
/// (`packaged`) Windows has installed it and starts it at login (the manifest's StartupTask), so it only serves: no copy
/// to %LOCALAPPDATA%\Programs, no Run value, no older copy ended, and `--uninstall` leaves everything to Windows.
pub fn action(args: &[String], packaged: bool) -> Action {
    let uninstall = args.iter().any(|a| a == "--uninstall");
    match (packaged, uninstall) {
        (true, true) => Action::Leave,
        (true, false) => Action::Serve,
        (false, true) => Action::Uninstall,
        (false, false) if args.is_empty() => Action::Install,
        (false, false) => Action::Serve,
    }
}

const ERROR_SUCCESS: i32 = 0;
const ERROR_INSUFFICIENT_BUFFER: i32 = 122;

/// Whether GetCurrentPackageFullName's answer, asked with an empty buffer, says this process runs from a package: a
/// packaged process has a name the empty buffer cannot hold (ERROR_INSUFFICIENT_BUFFER), an unpackaged one gets
/// APPMODEL_ERROR_NO_PACKAGE (15700). Any other answer keeps the zip's behaviour.
/// learn.microsoft.com/windows/win32/api/appmodel/nf-appmodel-getcurrentpackagefullname, read 24 Nov 2026.
pub fn packaged_from(rc: i32) -> bool {
    rc == ERROR_SUCCESS || rc == ERROR_INSUFFICIENT_BUFFER
}

/// Whether a start removes the copy an earlier install moved aside: only the zip's copy, never the package.
pub fn tidies_leftover(packaged: bool) -> bool {
    !packaged
}

/// Whether this process runs from an MSIX package (the Store's), by its package full name.
pub fn is_packaged() -> bool {
    let mut len = 0u32;
    // SAFETY: an empty buffer, as the API allows: it writes only the length.
    let rc = unsafe { GetCurrentPackageFullName(&mut len, std::ptr::null_mut()) };
    packaged_from(rc)
}

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentPackageFullName(len: *mut u32, name: *mut u16) -> i32;
}

/// The per-user install place, %LOCALAPPDATA%\Programs, where Windows keeps per-user programs.
pub fn install_path(local_app_data: &Path) -> PathBuf {
    local_app_data.join("Programs").join("Align Link").join(EXE_NAME)
}

/// The copy a running one is moved aside to, as a running .exe can be renamed but not replaced.
pub fn aside_path(target: &Path) -> PathBuf {
    target.with_file_name(ASIDE_NAME)
}

/// The Run value: the quoted path, then the login flag.
pub fn run_command(exe: &Path) -> String {
    format!("\"{}\" {FROM_LOGIN}", exe.display())
}

/// Windows paths compare without case.
pub fn same_path(a: &Path, b: &Path) -> bool {
    a.as_os_str().to_string_lossy().to_lowercase() == b.as_os_str().to_string_lossy().to_lowercase()
}

/// A running program the installer ends: the installed copy, or one moved aside by an earlier install in this login.
pub fn is_installed_copy(image: &Path, target: &Path) -> bool {
    same_path(image, target) || same_path(image, &aside_path(target))
}

/// What the login start names once the copy is made: the installed copy, or nothing, never a path outside the
/// install folder (code review, 24 Nov 2026: a failed copy pointed Run at the Downloads copy).
pub fn login_start_after(copied: bool, target: &Path) -> Option<&Path> {
    copied.then_some(target)
}

/// Whether nothing listens on 127.0.0.1:`port`.
pub fn port_free(port: u16) -> bool {
    let at = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    std::net::TcpStream::connect_timeout(&at, std::time::Duration::from_millis(500)).is_err()
}

/// Waits up to `for_ms` for the port to free, as the ended copy's socket closes with it.
fn wait_port_free(port: u16, for_ms: u64) {
    let until = std::time::Instant::now() + std::time::Duration::from_millis(for_ms);
    while !port_free(port) && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Ends every running copy at the install place or moved aside from it (never this process), waiting for each to
/// go; says how many it ended. By the exe's own path, so no page and no other program can ask a copy to quit, and a
/// process of another user cannot be opened to end without admin.
pub fn end_installed_copies(target: &Path) -> usize {
    let names = [EXE_NAME.to_lowercase(), ASIDE_NAME.to_lowercase()];
    let me = std::process::id();
    let mut ended = 0;
    for (pid, name) in processes() {
        if pid == me || !names.contains(&name.to_lowercase()) {
            continue;
        }
        // SAFETY: plain Win32 calls; the handle is closed on every path.
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid);
            if h.is_null() {
                continue;
            }
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            if QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0 {
                let image = PathBuf::from(String::from_utf16_lossy(&buf[..len as usize]));
                if is_installed_copy(&image, target) && TerminateProcess(h, 0) != 0 {
                    WaitForSingleObject(h, 5000);
                    ended += 1;
                }
            }
            CloseHandle(h);
        }
    }
    ended
}

/// Every running process's id and exe file name (Tool Help's snapshot).
fn processes() -> Vec<(u32, String)> {
    let mut out = Vec::new();
    // SAFETY: the snapshot handle is closed below; the entry's size is set before the first call, as the API asks.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap as isize == -1 {
            return out;
        }
        let mut e: ProcessEntry32W = std::mem::zeroed();
        e.size = std::mem::size_of::<ProcessEntry32W>() as u32;
        let mut more = Process32FirstW(snap, &mut e) != 0;
        while more {
            let end = e.exe_file.iter().position(|&c| c == 0).unwrap_or(e.exe_file.len());
            out.push((e.process_id, String::from_utf16_lossy(&e.exe_file[..end])));
            more = Process32NextW(snap, &mut e) != 0;
        }
        CloseHandle(snap);
    }
    out
}

/// Removes the copy an earlier install moved aside, unless it is this process.
pub fn remove_leftover(exe: &Path, target: &Path) {
    let aside = aside_path(target);
    if !same_path(exe, &aside) {
        let _ = std::fs::remove_file(aside);
    }
}

#[repr(C)]
struct ProcessEntry32W {
    size: u32,
    usage: u32,
    process_id: u32,
    default_heap_id: usize,
    module_id: u32,
    threads: u32,
    parent_process_id: u32,
    pri_class_base: i32,
    flags: u32,
    exe_file: [u16; 260],
}

const TH32CS_SNAPPROCESS: u32 = 0x2;
const PROCESS_TERMINATE: u32 = 0x0001;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const SYNCHRONIZE: u32 = 0x0010_0000;

#[link(name = "kernel32")]
extern "system" {
    fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> *mut c_void;
    fn Process32FirstW(snap: *mut c_void, entry: *mut ProcessEntry32W) -> i32;
    fn Process32NextW(snap: *mut c_void, entry: *mut ProcessEntry32W) -> i32;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
    fn QueryFullProcessImageNameW(h: *mut c_void, flags: u32, name: *mut u16, len: *mut u32) -> i32;
    fn TerminateProcess(h: *mut c_void, code: u32) -> i32;
    fn WaitForSingleObject(h: *mut c_void, ms: u32) -> u32;
    fn CloseHandle(h: *mut c_void) -> i32;
}

pub fn start(args: &[String]) -> Next {
    log_to_file_without_a_console();
    let packaged = is_packaged();
    // A copy an earlier install moved aside, still running then, goes at the next start of the installed one.
    if tidies_leftover(packaged) {
        if let (Ok(exe), Some(lad)) = (std::env::current_exe(), std::env::var_os("LOCALAPPDATA")) {
            remove_leftover(&exe, &install_path(Path::new(&lad)));
        }
    }
    match action(args, packaged) {
        Action::Serve => Next::Serve,
        Action::Leave => {
            eprintln!("align-helper: installed from the Microsoft Store; remove it in Settings, Apps (its login start goes with it)");
            Next::Done
        }
        Action::Uninstall => {
            uninstall();
            Next::Done
        }
        Action::Install => install(),
    }
}

fn install() -> Next {
    let Ok(exe) = std::env::current_exe() else {
        return Next::Serve;
    };
    let Some(lad) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) else {
        return Next::Serve;
    };
    let target = install_path(&lad);
    if same_path(&exe, &target) {
        set_login_start(&target);
        return Next::Serve;
    }
    // An older copy still serving would keep the port, and the new one would wait for it until sign-out (code review,
    // 24 Nov 2026): it is ended first, by its path, and its port given time to free.
    let ended = end_installed_copies(&target);
    if ended > 0 {
        eprintln!("align-helper: ended {ended} older running copy or copies");
        wait_port_free(47800, 5000);
    }
    let copied = copy_into_place(&exe, &target);
    if let Some(run) = login_start_after(copied.is_ok(), &target) {
        set_login_start(run);
    }
    match copied {
        Ok(()) => {
            // CREATE_NO_WINDOW | DETACHED_PROCESS, so the copy outlives this one with no console.
            use std::os::windows::process::CommandExt;
            match Command::new(&target).arg(FROM_LOGIN).creation_flags(0x0800_0000 | 0x0000_0008).spawn() {
                Ok(_) => {
                    eprintln!("align-helper: installed at {} and started; it starts at every login", target.display());
                    Next::Done
                }
                Err(e) => {
                    eprintln!("align-helper: could not start {} ({e}); serving from here", target.display());
                    Next::Serve
                }
            }
        }
        // The login start is left as it was, never pointed at this copy outside the install folder; this copy serves
        // for this session only.
        Err(e) => {
            eprintln!("align-helper: could not install to {} ({e}); serving from {} until sign-out", target.display(), exe.display());
            Next::Serve
        }
    }
}

fn copy_into_place(exe: &Path, target: &Path) -> Result<(), String> {
    if let Some(dir) = target.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    if target.exists() && std::fs::remove_file(target).is_err() {
        // The installed copy is running: move it aside (a running .exe may be renamed), so the new one takes its name.
        let aside = aside_path(target);
        let _ = std::fs::remove_file(&aside);
        std::fs::rename(target, &aside).map_err(|e| format!("move the running copy aside: {e}"))?;
    }
    std::fs::copy(exe, target).map_err(|e| e.to_string())?;
    // CopyFile keeps the downloaded-file mark (the Zone.Identifier stream); the buyer already chose Run anyway.
    let mut zone = target.as_os_str().to_os_string();
    zone.push(":Zone.Identifier");
    let _ = std::fs::remove_file(PathBuf::from(zone));
    Ok(())
}

fn uninstall() {
    match delete_run_value() {
        Ok(()) => eprintln!("align-helper: no longer starts at login"),
        Err(e) => eprintln!("align-helper: could not remove the login start: {e}"),
    }
    if std::net::TcpStream::connect(("127.0.0.1", 47800)).is_ok() {
        eprintln!("align-helper: a copy is still running on port 47800 until you sign out (or end it in Task Manager)");
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

type Hkey = *mut c_void;
const HKEY_CURRENT_USER: Hkey = 0x8000_0001u32 as usize as Hkey;
const REG_SZ: u32 = 1;

#[link(name = "advapi32")]
extern "system" {
    fn RegSetKeyValueW(key: Hkey, sub: *const u16, name: *const u16, kind: u32, data: *const c_void, len: u32) -> i32;
    fn RegDeleteKeyValueW(key: Hkey, sub: *const u16, name: *const u16) -> i32;
}

fn set_login_start(exe: &Path) {
    let (sub, name, data) = (wide(RUN_KEY), wide(RUN_VALUE), wide(&run_command(exe)));
    // SAFETY: NUL-terminated UTF-16 strings that outlive the call; the length counts the terminator, as REG_SZ wants.
    let rc = unsafe {
        RegSetKeyValueW(HKEY_CURRENT_USER, sub.as_ptr(), name.as_ptr(), REG_SZ, data.as_ptr().cast(), (data.len() * 2) as u32)
    };
    if rc != 0 {
        eprintln!("align-helper: could not set the login start (error {rc})");
    }
}

fn delete_run_value() -> Result<(), String> {
    let (sub, name) = (wide(RUN_KEY), wide(RUN_VALUE));
    // SAFETY: as above.
    let rc = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, sub.as_ptr(), name.as_ptr()) };
    // ERROR_FILE_NOT_FOUND: there was none, which is the state asked for.
    if rc == 0 || rc == 2 {
        Ok(())
    } else {
        Err(format!("error {rc}"))
    }
}

const STD_ERROR_HANDLE: u32 = -12i32 as u32;
const ATTACH_PARENT_PROCESS: u32 = u32::MAX;

#[link(name = "kernel32")]
extern "system" {
    fn GetStdHandle(which: u32) -> *mut c_void;
    fn SetStdHandle(which: u32, handle: *mut c_void) -> i32;
    fn AttachConsole(pid: u32) -> i32;
}

/// A Windows-subsystem app started by a double-click has no stderr. Then: the terminal it was started from, if any
/// (so `--uninstall` answers there), else the log file. Rust's stderr asks Windows for the handle on every write, so
/// setting it here reaches every eprintln.
fn log_to_file_without_a_console() {
    use std::os::windows::io::IntoRawHandle;
    // SAFETY: plain Win32 calls on this process's own standard handles.
    unsafe {
        let h = GetStdHandle(STD_ERROR_HANDLE);
        if !h.is_null() && h as isize != -1 {
            return;
        }
        if AttachConsole(ATTACH_PARENT_PROCESS) != 0 {
            if let Ok(f) = std::fs::OpenOptions::new().write(true).open("CONOUT$") {
                SetStdHandle(STD_ERROR_HANDLE, f.into_raw_handle());
                return;
            }
        }
        let Some(dir) = std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("Align Link")) else {
            return;
        };
        let _ = std::fs::create_dir_all(&dir);
        let log = dir.join("Align Link.log");
        let fresh = std::fs::metadata(&log).map(|m| m.len() > LOG_MAX).unwrap_or(false);
        let file = std::fs::OpenOptions::new().create(true).append(!fresh).write(true).truncate(fresh).open(&log);
        if let Ok(f) = file {
            SetStdHandle(STD_ERROR_HANDLE, f.into_raw_handle());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_double_click_installs_and_anything_else_serves() {
        assert_eq!(action(&[], false), Action::Install);
        assert_eq!(action(&[FROM_LOGIN.to_string()], false), Action::Serve);
        assert_eq!(action(&["--uninstall".to_string()], false), Action::Uninstall);
        assert_eq!(action(&["--port".to_string(), "47801".to_string()], false), Action::Serve, "the check's own start");
        assert_eq!(action(&["--foreground".to_string()], false), Action::Serve);
    }

    // Windows ships only through the Store. Its package installs and starts the app (the
    // manifest's StartupTask, which starts it with no argument, like a double-click), so the app never installs itself.
    #[test]
    fn from_the_stores_package_it_never_installs_itself_and_only_serves() {
        assert_eq!(action(&[], true), Action::Serve, "the Start menu and the startup task pass no argument");
        assert_eq!(action(&[FROM_LOGIN.to_string()], true), Action::Serve);
        assert_eq!(action(&["--port".to_string(), "47801".to_string()], true), Action::Serve);
        assert_eq!(action(&["--uninstall".to_string()], true), Action::Leave, "no Run value of ours to remove");
        assert!(!tidies_leftover(true), "nothing of the zip's install folder is touched from the package");
        assert!(tidies_leftover(false), "the zip's copy still removes what an earlier install moved aside");
    }

    // learn.microsoft.com/windows/win32/api/appmodel/nf-appmodel-getcurrentpackagefullname, read 24 Nov 2026: with an
    // empty buffer a packaged process gets ERROR_INSUFFICIENT_BUFFER, an unpackaged one APPMODEL_ERROR_NO_PACKAGE.
    #[test]
    fn the_package_is_read_from_get_current_package_full_name() {
        assert!(packaged_from(122), "ERROR_INSUFFICIENT_BUFFER: there is a name, the buffer was empty");
        assert!(packaged_from(0), "ERROR_SUCCESS");
        assert!(!packaged_from(15700), "APPMODEL_ERROR_NO_PACKAGE: the zip's exe");
        assert!(!packaged_from(87), "any other error keeps the zip's behaviour");
    }

    /// This test binary runs unpackaged, so the real call must say so.
    #[test]
    fn a_test_run_is_not_packaged() {
        assert!(!is_packaged());
    }

    #[test]
    fn it_installs_per_user_with_no_admin() {
        let lad = Path::new(r"C:\Users\r\AppData\Local");
        assert_eq!(install_path(lad), PathBuf::from(r"C:\Users\r\AppData\Local\Programs\Align Link\Align Link.exe"));
        assert_eq!(
            aside_path(&install_path(lad)),
            PathBuf::from(r"C:\Users\r\AppData\Local\Programs\Align Link\Align Link.old.exe")
        );
    }

    #[test]
    fn the_run_value_quotes_the_path_and_says_it_is_the_login_start() {
        let exe = Path::new(r"C:\Users\r s\AppData\Local\Programs\Align Link\Align Link.exe");
        assert_eq!(run_command(exe), r#""C:\Users\r s\AppData\Local\Programs\Align Link\Align Link.exe" --from-login"#);
        assert_eq!(RUN_KEY, r"Software\Microsoft\Windows\CurrentVersion\Run");
    }

    // Code review, 24 Nov 2026: a re-install left the older copy serving until sign-out.
    #[test]
    fn it_ends_only_the_installed_copy_and_the_one_moved_aside() {
        let target = install_path(Path::new(r"C:\Users\r\AppData\Local"));
        assert!(is_installed_copy(Path::new(r"c:\users\r\appdata\local\programs\align link\align link.exe"), &target));
        assert!(is_installed_copy(&aside_path(&target), &target), "a second upgrade in one login");
        assert!(!is_installed_copy(Path::new(r"C:\Users\r\Downloads\Align Link.exe"), &target), "the copy installing");
        assert!(!is_installed_copy(Path::new(r"C:\Users\r\AppData\Local\Programs\Other\Align Link.exe"), &target));
    }

    #[test]
    fn the_login_start_never_names_a_path_outside_the_install_folder() {
        let target = install_path(Path::new(r"C:\Users\r\AppData\Local"));
        assert_eq!(login_start_after(true, &target), Some(target.as_path()));
        assert_eq!(login_start_after(false, &target), None, "a failed copy leaves Run as it was");
    }

    #[test]
    fn a_port_reads_free_only_once_nothing_listens() {
        let l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        assert!(!port_free(port));
        drop(l);
        assert!(port_free(port));
    }

    /// Real processes: copies of Windows' own ping.exe under the install names, and one elsewhere.
    #[test]
    fn running_copies_at_the_install_place_are_ended_and_others_left() {
        use std::process::Stdio;
        let root = std::env::temp_dir().join(format!("align-link-end-{}", std::process::id()));
        let target = install_path(&root);
        let other = root.join("Downloads").join(EXE_NAME);
        for p in [&target, &other] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        }
        let ping = Path::new(r"C:\Windows\System32\PING.EXE");
        for p in [&target, &aside_path(&target), &other] {
            std::fs::copy(ping, p).unwrap();
        }
        let run = |p: &Path| Command::new(p).args(["-n", "60", "127.0.0.1"]).stdout(Stdio::null()).spawn().unwrap();
        let (mut a, mut b, mut c) = (run(&target), run(&aside_path(&target)), run(&other));
        let ended = end_installed_copies(&target);
        let a_gone = a.try_wait().unwrap().is_some();
        let b_gone = b.try_wait().unwrap().is_some();
        let c_left = c.try_wait().unwrap().is_none();
        for p in [&mut a, &mut b, &mut c] {
            let _ = p.kill();
            let _ = p.wait();
        }
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(ended, 2);
        assert!(a_gone, "the installed copy");
        assert!(b_gone, "the copy moved aside");
        assert!(c_left, "a copy elsewhere is not the installer's to end");
    }

    #[test]
    fn a_leftover_moved_aside_copy_goes_at_the_next_start() {
        let root = std::env::temp_dir().join(format!("align-link-left-{}", std::process::id()));
        let target = install_path(&root);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(aside_path(&target), b"old").unwrap();
        remove_leftover(&aside_path(&target), &target);
        let kept = aside_path(&target).exists();
        remove_leftover(&target, &target);
        let gone = !aside_path(&target).exists();
        let _ = std::fs::remove_dir_all(&root);
        assert!(kept, "never itself");
        assert!(gone);
    }

    #[test]
    fn paths_match_whatever_their_case() {
        assert!(same_path(Path::new(r"C:\Users\R\AppData\Local\Programs\Align Link\Align Link.exe"), Path::new(r"c:\users\r\appdata\local\programs\align link\align link.exe")));
        assert!(!same_path(Path::new(r"C:\Users\r\Downloads\Align Link.exe"), Path::new(r"C:\Users\r\AppData\Local\Programs\Align Link\Align Link.exe")));
    }
}
