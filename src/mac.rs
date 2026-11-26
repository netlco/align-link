//! THE HELPER STARTS BY ITSELF ON A MAC, so customers need not start it
//! from Terminal. Opened as `Align Link.app` (by a double-click, or from
//! Align's Start button through an `align-helper://` link), the app does not serve: it hands itself to launchd as a
//! LaunchAgent in `~/Library/LaunchAgents`, which starts it now and at every login, hidden, with no Terminal window,
//! and restarts it if it crashes. launchd's own start passes `--from-launchd`, and that copy serves.
//!
//! Why a LaunchAgent plist and not `SMAppService`: both show in System Settings, General, Login Items, where the user
//! can switch it off, but the plist needs no Developer ID signature and no Objective-C bridge, and the helper ships
//! unsigned until Apple's signing is bought (Apple's "Manage login items and background tasks on Mac",
//! support.apple.com/guide/deployment/depdca572563, read 24 Nov 2026 12:07 AM). The agent names the app in
//! `AssociatedBundleIdentifiers`, so macOS's notice and Login Items can say Align Link, not the binary's name
//! (Apple's "Updating helper executables from earlier versions of macOS", read
//! 24 Nov 2026 1:52 AM). macOS's own notice is the only word on a first start: the app's own dialog never reached the
//! screen from an LSUIElement app, so it went.
//!
//! ```kv
//! bare binary (no .app)   runs in front, as before: the CI check and a Terminal copy
//! --foreground            runs in front even inside the .app
//! translocated            macOS ran the app from a random read-only copy (opened in Downloads, or moved by anything
//!                         but a Finder drag): it copies itself to /Applications (~/Applications when /Applications is
//!                         not writable) with no quarantine, opens that copy and quits, and removes the Downloads
//!                         copy; the copy then installs as usual (the LetsMove pattern)
//! the move fails          says to move it to Applications by hand, as before, so the user is never left with nothing
//! --uninstall             removes the login start and stops the running copy
//! launchd refuses         runs in front for this session, so the user is never left with nothing
//! ```

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const LABEL: &str = "com.netlco.align-helper";
pub const FROM_LAUNCHD: &str = "--from-launchd";
/// The app's CFBundleIdentifier (`mac/Info.plist`), which the LaunchAgent names so macOS shows Align Link.
pub const BUNDLE_ID: &str = "com.netlco.align-helper";
/// Passed to the moved copy, so a copy macOS still translocates says so once instead of moving again in a loop.
pub const RELAUNCHED: &str = "--relaunched";
const APP_NAME: &str = "Align Link.app";
const QUARANTINE: &str = "com.apple.quarantine";
const MOVE_BY_HAND: &str = "Move Align Link to your Applications folder, then open it from there. It then starts by \
                            itself each time this Mac starts.";

/// macOS runs a quarantined app that was not moved by a Finder drag from a random read-only mirror under
/// `/AppTranslocation/`, a path that changes every launch, so a login start cannot point at it.
pub fn is_translocated(path: &str) -> bool {
    path.contains("/AppTranslocation/")
}

pub fn should_move(path: &str, args: &[String]) -> bool {
    is_translocated(path) && !args.iter().any(|a| a == RELAUNCHED)
}

/// The `.app` around the running binary.
pub fn bundle_of(exe: &Path) -> Option<PathBuf> {
    exe.ancestors().find(|p| p.extension().is_some_and(|e| e == "app")).map(Path::to_path_buf)
}

/// Where the app goes: where it already is when that is an Applications folder (moved there by Terminal or a script,
/// so only its quarantine needs clearing), else /Applications, else ~/Applications for a user who cannot write there.
pub fn move_target(original: &Path, home: &Path, apps_writable: bool) -> PathBuf {
    let home_apps = home.join("Applications");
    let parent = original.parent();
    if parent == Some(Path::new("/Applications")) || parent == Some(home_apps.as_path()) {
        return original.to_path_buf();
    }
    if apps_writable {
        Path::new("/Applications").join(APP_NAME)
    } else {
        home_apps.join(APP_NAME)
    }
}

/// The copy is made here first and renamed into place, so a failed copy never leaves half an app or removes a
/// working one.
pub fn staging_of(target: &Path) -> PathBuf {
    let name = target.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    target.with_file_name(format!(".{name}.partial"))
}

/// The original goes only once a copy exists somewhere else, and only when it is an app bundle.
pub fn removable_original(original: &Path, target: &Path) -> bool {
    original != target && original.extension().is_some_and(|e| e == "app")
}

/// What `main` does next: serve here, or stop because launchd (or a message to the user) has it.
pub enum Next {
    Serve,
    Done,
}

pub fn start(args: &[String]) -> Next {
    let has = |a: &str| args.iter().any(|x| x == a);
    if has(FROM_LAUNCHD) || has("--foreground") {
        return Next::Serve;
    }
    if has("--uninstall") {
        uninstall();
        return Next::Done;
    }
    // Canonical, as launchd needs an absolute path with no symlink or ./ in it (code review, 24 Nov 2026).
    let Some(exe) = std::env::current_exe().ok().and_then(|e| std::fs::canonicalize(e).ok()) else {
        return Next::Serve;
    };
    let path = exe.to_string_lossy().to_string();
    if !path.contains(".app/Contents/MacOS/") {
        return Next::Serve;
    }
    if is_translocated(&path) {
        if should_move(&path, args) {
            match move_to_applications(&exe) {
                Ok(target) => {
                    eprintln!("align-helper: moved to {} and opened it there", target.display());
                    return Next::Done;
                }
                Err(e) => eprintln!("align-helper: could not move to Applications ({e})"),
            }
        }
        tell(MOVE_BY_HAND);
        return Next::Done;
    }
    match hand_to_launchd(&exe) {
        Ok(first) => {
            if first {
                // No dialog: macOS's own Background Activity notice says it.
                eprintln!("align-helper: on; it now starts at every login, with no window");
            }
            Next::Done
        }
        Err(e) => {
            eprintln!("align-helper: could not start at login ({e}); serving in this session only");
            Next::Serve
        }
    }
}

/// The LetsMove pattern (potionfactory/LetsMove PFMoveApplication.m, read 24 Nov 2026 1:51 AM): copy the app to an
/// Applications folder, clear its quarantine (the buyer already chose Open Anyway), open the copy, then remove the
/// original. A failed copy returns an error before anything is removed (the copy is staged and renamed into place),
/// the original goes only after the copy is open, and the caller then says to move it by hand. An app already there is
/// simply replaced, just before the rename: the copy the user just opened is the one they want, and the agent's build
/// string makes a different build take over from a running one.
fn move_to_applications(exe: &Path) -> Result<PathBuf, String> {
    let here = bundle_of(exe).ok_or("not inside an .app")?;
    // Where the user's copy really is; unknown when macOS refuses the call, and then the mirror is copied and nothing
    // is removed.
    let original = original_path(&here);
    let home = home().ok_or("no home folder")?;
    let apps_writable = writable(Path::new("/Applications"));
    let target = move_target(original.as_deref().unwrap_or(&here), &home, apps_writable);
    if original.as_deref() != Some(target.as_path()) {
        if let Some(dir) = target.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let staging = staging_of(&target);
        let _ = std::fs::remove_dir_all(&staging);
        // From the original first; from the translocated mirror (what LetsMove copies, the same
        // files read-only) when that is refused, for one a privacy prompt on Downloads was answered No.
        let copied = match &original {
            Some(o) => run("/usr/bin/ditto", &[OsStr::new("--noqtn"), o.as_os_str(), staging.as_os_str()]),
            None => Err("no original path".to_string()),
        };
        if let Err(e) = copied {
            eprintln!("align-helper: copy from the original failed ({e}); copying the running mirror");
            let _ = std::fs::remove_dir_all(&staging);
            run("/usr/bin/ditto", &[OsStr::new("--noqtn"), here.as_os_str(), staging.as_os_str()])?;
        }
        // ditto --noqtn already leaves it out; xattr fails when there is none to remove, so its exit is not checked.
        let _ = run("/usr/bin/xattr", &[OsStr::new("-dr"), OsStr::new(QUARANTINE), staging.as_os_str()]);
        if target.exists() {
            std::fs::remove_dir_all(&target).map_err(|e| format!("replace {}: {e}", target.display()))?;
        }
        std::fs::rename(&staging, &target).map_err(|e| format!("{}: {e}", target.display()))?;
    } else {
        // Already in an Applications folder, only quarantined: clear it where it is.
        let _ = run("/usr/bin/xattr", &[OsStr::new("-dr"), OsStr::new(QUARANTINE), target.as_os_str()]);
    }
    if quarantined(&target) {
        return Err(format!("{} is still quarantined", target.display()));
    }
    run("/usr/bin/open", &[OsStr::new("-n"), target.as_os_str(), OsStr::new("--args"), OsStr::new(RELAUNCHED)])?;
    // Only once the copy is open; a failure here leaves a spare copy in Downloads, nothing worse.
    if let Some(o) = original.filter(|o| removable_original(o, &target)) {
        match std::fs::remove_dir_all(&o) {
            Ok(()) => eprintln!("align-helper: removed {}", o.display()),
            Err(e) => eprintln!("align-helper: left {} in place ({e})", o.display()),
        }
    }
    Ok(target)
}

fn run(cmd: &str, args: &[&OsStr]) -> Result<(), String> {
    let out = Command::new(cmd).args(args).output().map_err(|e| format!("{cmd}: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!("{cmd}: {}", String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// `xattr -p` exits 0 only when the attribute is there.
fn quarantined(path: &Path) -> bool {
    Command::new("/usr/bin/xattr")
        .args([OsStr::new("-p"), OsStr::new(QUARANTINE), path.as_os_str()])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn writable(dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    extern "C" {
        fn access(path: *const std::ffi::c_char, mode: std::ffi::c_int) -> std::ffi::c_int;
    }
    const W_OK: std::ffi::c_int = 2;
    let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: a valid NUL-terminated path; access(2) only reads it.
    unsafe { access(c.as_ptr(), W_OK) == 0 }
}

/// The untranslocated path through Security.framework's SecTranslocateCreateOriginalPathForURL, which has no public
/// header: Apple's DTS calls it unsupported and says it may break (developer.apple.com/forums/thread/728725, read 24 Nov
/// 2026 1:52 AM). So it is looked up with dlsym and any failure is None, never a crash. Signature from
/// security-translocate-sys's bindings of SecTranslocate.h (docs.rs, read 1:52 AM): `CFURLRef
/// SecTranslocateCreateOriginalPathForURL(CFURLRef translocatedPath, CFErrorRef *error)`, Create rule.
#[cfg(target_os = "macos")]
fn original_path(translocated: &Path) -> Option<PathBuf> {
    use std::ffi::{c_char, c_int, c_void, CStr};
    use std::os::unix::ffi::OsStrExt;
    type CFRef = *const c_void;
    type OriginalPathForUrl = unsafe extern "C" fn(CFRef, *mut CFRef) -> CFRef;
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFURLCreateFromFileSystemRepresentation(alloc: CFRef, buffer: *const u8, len: isize, is_dir: u8) -> CFRef;
        fn CFURLGetFileSystemRepresentation(url: CFRef, resolve: u8, buffer: *mut u8, max: isize) -> u8;
        fn CFRelease(cf: CFRef);
    }
    extern "C" {
        fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }
    const RTLD_LAZY: c_int = 0x1;
    // SAFETY: every CF object made here (the Create rule) is released once; the symbol is checked before the call and
    // its error out-parameter is NULL, which the header allows.
    unsafe {
        let lib = dlopen(c"/System/Library/Frameworks/Security.framework/Security".as_ptr(), RTLD_LAZY);
        if lib.is_null() {
            return None;
        }
        let sym = dlsym(lib, c"SecTranslocateCreateOriginalPathForURL".as_ptr());
        if sym.is_null() {
            return None;
        }
        let original_for: OriginalPathForUrl = std::mem::transmute::<*mut c_void, OriginalPathForUrl>(sym);
        let bytes = translocated.as_os_str().as_bytes();
        let url = CFURLCreateFromFileSystemRepresentation(std::ptr::null(), bytes.as_ptr(), bytes.len() as isize, 1);
        if url.is_null() {
            return None;
        }
        let original = original_for(url, std::ptr::null_mut());
        CFRelease(url);
        if original.is_null() {
            return None;
        }
        let mut buf = vec![0u8; 4096];
        let ok = CFURLGetFileSystemRepresentation(original, 1, buf.as_mut_ptr(), buf.len() as isize);
        CFRelease(original);
        if ok == 0 {
            return None;
        }
        let path = CStr::from_bytes_until_nul(&buf).ok()?;
        Some(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
    }
}

/// Only macOS translocates; this lets the file's logic build and test elsewhere.
#[cfg(not(target_os = "macos"))]
fn original_path(_translocated: &Path) -> Option<PathBuf> {
    None
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

fn plist_path() -> Option<PathBuf> {
    home().map(|h| h.join("Library/LaunchAgents").join(format!("{LABEL}.plist")))
}

/// The user's id, from the owner of their home folder, else `id -u`; never a guess, as a wrong one would install
/// into another user's session (code review, 24 Nov 2026).
fn uid() -> Result<String, String> {
    use std::os::unix::fs::MetadataExt;
    if let Some(m) = home().and_then(|h| std::fs::metadata(h).ok()) {
        return Ok(m.uid().to_string());
    }
    Command::new("/usr/bin/id")
        .arg("-u")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
        .ok_or_else(|| "cannot read this user's id".to_string())
}

/// What makes a new copy of the app take over a running one: the version and the binary's own modified time, written
/// into the agent, so a newer app over the old one rewrites the agent and restarts it (code review, 24 Nov 2026).
fn build_of(exe: &Path) -> String {
    let mtime = std::fs::metadata(exe)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{}-{mtime}", env!("CARGO_PKG_VERSION"))
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// The LaunchAgent: started at load and at login, restarted after a crash but not after a clean exit and at most
/// every 30 s, at the priority of an app the user is using (audio must not be throttled), its log in `~/Library/Logs`.
/// `--build` carries `build_of`, so the agent's text changes when the app does. `AssociatedBundleIdentifiers` (a string
/// or an array of strings, launchd.plist(5)) ties it to the app for macOS's notice and Login Items.
pub fn plist(exe: &Path, log: &Path, build: &str) -> String {
    let exe = xml(&exe.to_string_lossy());
    let log = xml(&log.to_string_lossy());
    let build = xml(build);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{LABEL}</string>
  <key>AssociatedBundleIdentifiers</key>
  <array>
    <string>{BUNDLE_ID}</string>
  </array>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>{FROM_LAUNCHD}</string>
    <string>--build</string>
    <string>{build}</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>ThrottleInterval</key>
  <integer>30</integer>
  <key>ProcessType</key>
  <string>Interactive</string>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#
    )
}

fn launchctl(args: &[&str]) -> Result<(), String> {
    let out = Command::new("/bin/launchctl").args(args).output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!("launchctl {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// Writes the LaunchAgent if it is new or names another path, loads it, and makes sure it runs. True the first
/// time, so the user is told once; an unchanged, loaded agent is only kicked (a Start press while it runs).
fn hand_to_launchd(exe: &Path) -> Result<bool, String> {
    let file = plist_path().ok_or("no home folder")?;
    let log = home().ok_or("no home folder")?.join("Library/Logs/Align Link.log");
    let want = plist(exe, &log, &build_of(exe));
    let had = std::fs::read_to_string(&file).ok();
    let target = format!("gui/{}", uid()?);
    let job = format!("{target}/{LABEL}");
    let loaded = || launchctl(&["print", &job]).is_ok();
    if had.as_deref() == Some(want.as_str()) && loaded() {
        launchctl(&["kickstart", &job])?;
        return Ok(false);
    }
    if loaded() {
        let _ = launchctl(&["bootout", &job]);
        // bootout can return before the job is gone, and a bootstrap then fails with error 5 (code review, 24 Nov 2026).
        for _ in 0..25 {
            if !loaded() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(&file, &want).map_err(|e| e.to_string())?;
    let mut last = String::new();
    for _ in 0..3 {
        match launchctl(&["bootstrap", &target, &file.to_string_lossy()]) {
            Ok(()) => return Ok(had.is_none()),
            // A second launch at the same moment (a double-click and the page's Start) loaded it first: that is a success.
            // `-k` restarts it, so a slow or failed bootout cannot leave the old binary serving (verifier, 24 Nov 2026).
            Err(_) if loaded() => {
                let _ = launchctl(&["kickstart", "-k", &job]);
                return Ok(false);
            }
            Err(e) => last = e,
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    Err(last)
}

fn uninstall() {
    let mut said = Vec::new();
    match uid() {
        Ok(u) => {
            let job = format!("gui/{u}/{LABEL}");
            if launchctl(&["print", &job]).is_ok() {
                if let Err(e) = launchctl(&["bootout", &job]) {
                    said.push(format!("could not stop it: {e}"));
                }
            }
        }
        Err(e) => said.push(e),
    }
    if let Some(file) = plist_path() {
        if file.exists() {
            if let Err(e) = std::fs::remove_file(&file) {
                said.push(format!("could not remove {}: {e}", file.display()));
            }
        }
    }
    // A stopped copy can hold the port for a moment after bootout returns.
    let mut still = true;
    for _ in 0..15 {
        still = std::net::TcpStream::connect(("127.0.0.1", 47800)).is_ok();
        if !still {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    if still {
        said.push("a copy is still running on port 47800 (close its window)".to_string());
    }
    if said.is_empty() {
        eprintln!("align-helper: no longer starts at login, and stopped");
    } else {
        eprintln!("align-helper: {}", said.join("; "));
        std::process::exit(1);
    }
}

/// One dialog the user closes, gone by itself after 30 s, only when the move to Applications failed. AppleScript text
/// has its quotes and backslashes escaped.
fn tell(text: &str) {
    eprintln!("align-helper: {text}");
    let safe = text.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!(
        "display dialog \"{safe}\" with title \"Align Link\" buttons {{\"OK\"}} default button 1 giving up after 30"
    );
    let _ = Command::new("/usr/bin/osascript").args(["-e", &script]).output();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_names_the_app_and_the_launchd_flag() {
        let p = plist(
            Path::new("/Applications/Align Link.app/Contents/MacOS/align-helper"),
            Path::new("/Users/r/Library/Logs/Align Link.log"),
            "0.2.0-1700000000",
        );
        assert!(p.contains("<string>/Applications/Align Link.app/Contents/MacOS/align-helper</string>"));
        assert!(p.contains("<string>--from-launchd</string>"));
        assert!(p.contains("<string>--build</string>\n    <string>0.2.0-1700000000</string>"));
        assert!(p.contains("<key>ThrottleInterval</key>\n  <integer>30</integer>"));
        assert_ne!(p, plist(Path::new("/Applications/Align Link.app/Contents/MacOS/align-helper"), Path::new("/Users/r/Library/Logs/Align Link.log"), "0.3.0-1700000001"), "a new build rewrites the agent");
        assert!(p.contains("<key>RunAtLoad</key>\n  <true/>"));
        assert!(p.contains("<key>SuccessfulExit</key>\n    <false/>"));
        assert!(p.contains(&format!("<string>{LABEL}</string>")));
    }

    #[test]
    fn plist_escapes_a_path_with_xml_characters() {
        let p = plist(Path::new("/Users/a&b/<x>.app/Contents/MacOS/align-helper"), Path::new("/tmp/l"), "0.2.0-1");
        assert!(p.contains("/Users/a&amp;b/&lt;x&gt;.app"));
        assert!(!p.contains("a&b"));
    }

    #[test]
    fn plist_ties_the_agent_to_the_app_so_macos_names_align_link() {
        let p = plist(Path::new("/Applications/Align Link.app/Contents/MacOS/align-helper"), Path::new("/tmp/l"), "0.2.1-1");
        assert!(p.contains(
            "<key>AssociatedBundleIdentifiers</key>\n  <array>\n    <string>com.netlco.align-helper</string>\n  </array>"
        ));
        assert_eq!(BUNDLE_ID, "com.netlco.align-helper", "the CFBundleIdentifier in mac/Info.plist");
    }

    #[test]
    fn translocation_is_seen_from_the_path() {
        assert!(is_translocated(
            "/private/var/folders/x/T/AppTranslocation/0C1D-22/d/Align Link.app/Contents/MacOS/align-helper"
        ));
        assert!(!is_translocated("/Applications/Align Link.app/Contents/MacOS/align-helper"));
    }

    #[test]
    fn bundle_of_finds_the_app_around_the_binary() {
        assert_eq!(
            bundle_of(Path::new("/x/AppTranslocation/1/d/Align Link.app/Contents/MacOS/align-helper")),
            Some(PathBuf::from("/x/AppTranslocation/1/d/Align Link.app"))
        );
        assert_eq!(bundle_of(Path::new("/usr/local/bin/align-helper")), None);
    }

    #[test]
    fn move_target_is_applications_else_the_home_applications() {
        let home = Path::new("/Users/r");
        let dl = Path::new("/Users/r/Downloads/Align Link.app");
        assert_eq!(move_target(dl, home, true), PathBuf::from("/Applications/Align Link.app"));
        assert_eq!(move_target(dl, home, false), PathBuf::from("/Users/r/Applications/Align Link.app"));
        // Already in an Applications folder (moved there by Terminal, so still quarantined): it stays where it is.
        let in_apps = Path::new("/Applications/Align Link.app");
        assert_eq!(move_target(in_apps, home, true), in_apps.to_path_buf());
        let in_home_apps = Path::new("/Users/r/Applications/Align Link.app");
        assert_eq!(move_target(in_home_apps, home, true), in_home_apps.to_path_buf());
    }

    #[test]
    fn staging_sits_beside_the_target_and_hidden() {
        assert_eq!(
            staging_of(Path::new("/Applications/Align Link.app")),
            PathBuf::from("/Applications/.Align Link.app.partial")
        );
    }

    #[test]
    fn the_original_goes_only_when_it_was_copied_elsewhere_and_is_an_app() {
        let target = Path::new("/Applications/Align Link.app");
        assert!(removable_original(Path::new("/Users/r/Downloads/Align Link.app"), target));
        assert!(removable_original(Path::new("/Users/r/Downloads/Align Link 2.app"), target));
        assert!(!removable_original(target, target), "never the copy just made");
        assert!(!removable_original(Path::new("/Users/r/Downloads"), target), "never a folder that is not an app");
        assert!(!removable_original(Path::new("/"), target));
    }

    #[test]
    fn a_relaunched_copy_never_moves_again() {
        // The relaunch passes RELAUNCHED, so a copy macOS still translocates cannot loop.
        let t = "/private/var/folders/x/T/AppTranslocation/1/d/Align Link.app/Contents/MacOS/align-helper";
        assert!(should_move(t, &[]));
        assert!(!should_move(t, &[RELAUNCHED.to_string()]));
        assert!(!should_move("/Applications/Align Link.app/Contents/MacOS/align-helper", &[]));
    }

    #[test]
    fn bare_binary_and_launchd_copy_serve() {
        assert!(matches!(start(&[FROM_LAUNCHD.to_string()]), Next::Serve));
        assert!(matches!(start(&["--foreground".to_string()]), Next::Serve));
        // The test binary is not inside an .app, so it serves as the bare binary does.
        assert!(matches!(start(&[]), Next::Serve));
    }
}
