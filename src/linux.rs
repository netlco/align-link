//! ALIGN LINK ON LINUX. One binary, `align-link`. Run in a terminal it serves in front, as
//! the bare binary does everywhere. `--install` sets up the login start for this user, no root:
//!
//! ```kv
//! --install     copies itself to ~/.local/bin/align-link.partial, then ends an older copy running from
//!               ~/.local/bin/align-link (by its exe path, symlinks in HOME resolved) and renames the new one over it,
//!               writes ~/.config/autostart/align-link.desktop (the freedesktop Autostart spec, which GNOME, KDE, Xfce
//!               and the other desktops read at login) and starts that copy in the background now; if any step
//!               fails, this copy serves in the terminal instead
//! --from-login  the desktop's start at login: serves, waiting for port 47800 if another copy holds it
//! --uninstall   removes the autostart file (the copy in ~/.local/bin can then be deleted)
//! ```
//!
//! Its log at login: ~/.local/state/align-link.log, started afresh past 1 MB.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const FROM_LOGIN: &str = "--from-login";
const LOG_MAX: u64 = 1 << 20;

pub enum Next {
    Serve,
    Done,
}

/// The copy's place and the autostart file's, from the home folder.
pub fn install_paths(home: &Path) -> (PathBuf, PathBuf) {
    (home.join(".local/bin/align-link"), home.join(".config/autostart/align-link.desktop"))
}

/// A running program the installer ends: the installed copy, which Linux names with " (deleted)" once an install
/// renamed a new one over it.
pub fn is_installed_copy(exe_link: &Path, bin: &Path) -> bool {
    // Compared as paths, part by part, so a doubled or trailing slash in HOME still matches.
    let link = exe_link.as_os_str().to_string_lossy();
    Path::new(link.as_ref()) == bin || link.strip_suffix(" (deleted)").is_some_and(|l| Path::new(l) == bin)
}

/// The install place as the kernel names a running copy's exe: symlinks in HOME resolved. Its folder is resolved when
/// the file itself is not there yet; as given when neither is.
pub fn real_path(p: &Path) -> PathBuf {
    if let Ok(real) = std::fs::canonicalize(p) {
        return real;
    }
    match (p.parent().and_then(|d| std::fs::canonicalize(d).ok()), p.file_name()) {
        (Some(dir), Some(name)) => dir.join(name),
        _ => p.to_path_buf(),
    }
}

/// Puts `exe` at `bin`: copied to `bin.partial` first, then `end_old` (so a running copy is ended only once the new one
/// is ready), then renamed over `bin`. A failed copy ends nothing and leaves no partial file.
pub fn put_in_place(exe: &Path, bin: &Path, end_old: impl FnOnce()) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let partial = bin.with_extension("partial");
    let staged = std::fs::copy(exe, &partial)
        .map_err(|e| format!("{}: {e}", partial.display()))
        .and_then(|_| std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string()));
    if let Err(e) = staged {
        let _ = std::fs::remove_file(&partial);
        return Err(e);
    }
    end_old();
    std::fs::rename(&partial, bin).map_err(|e| {
        let _ = std::fs::remove_file(&partial);
        format!("{}: {e}", bin.display())
    })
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

extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}
const SIGTERM: i32 = 15;
const SIGKILL: i32 = 9;

/// Whether a process still runs: its /proc entry is there and not a zombie (state Z, ended and not yet reaped).
fn running(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| s.rsplit_once(") ").map(|(_, rest)| !rest.starts_with('Z')))
        .unwrap_or(false)
}

/// Ends every running copy at the install place (never this process; another user's cannot be read or signalled),
/// waiting for each to go; says how many it ended. By the exe's own path, so no page and no other program can ask a
/// copy to quit. SIGTERM first, SIGKILL after 3 s.
pub fn end_installed_copies(bin: &Path) -> usize {
    let bin = real_path(bin);
    let bin = bin.as_path();
    let me = std::process::id() as i32;
    let Ok(dir) = std::fs::read_dir("/proc") else { return 0 };
    let mut ended = 0;
    for entry in dir.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else { continue };
        if pid == me {
            continue;
        }
        let Ok(link) = std::fs::read_link(entry.path().join("exe")) else { continue };
        if !is_installed_copy(&link, bin) {
            continue;
        }
        // SAFETY: kill(2) on a process id read just above; a stale id fails with ESRCH and nothing happens.
        if unsafe { kill(pid, SIGTERM) } != 0 {
            continue;
        }
        let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while running(pid) && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        if running(pid) {
            // SAFETY: as above.
            unsafe { kill(pid, SIGKILL) };
        }
        ended += 1;
    }
    ended
}

/// The autostart entry. Exec takes the absolute path, quoted with the spec's escapes for `"`, `` ` ``, `$` and `\`,
/// then each backslash doubled for the string value, so a home folder with a space or a quote still starts
/// (Desktop Entry Specification, "The Exec key", specifications.freedesktop.org, read 24 Nov 2026 7:43 AM).
pub fn desktop_entry(exe: &Path) -> String {
    let mut quoted = String::new();
    for c in exe.to_string_lossy().chars() {
        if matches!(c, '"' | '`' | '$' | '\\') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    let exec = quoted.replace('\\', "\\\\");
    format!(
        "[Desktop Entry]\nType=Application\nName=Align Link\nComment=Hands every input of your audio interface to Align\n\
         Exec=\"{exec}\" {FROM_LOGIN}\nTerminal=false\nNoDisplay=true\nX-GNOME-Autostart-enabled=true\n"
    )
}

/// cpal 0.18.2 lists an ALSA device's channels only up to 64 (alsa/mod.rs:542, CHANNEL_ENUM_CAP), and a card fixed
/// at more than 64 (min = max = 128) gets an empty list, so it vanishes; its open takes any count (alsa/mod.rs:1517,
/// set_channels). So the helper reads ALSA's own range: a fixed width is taken whole, with no top. A device that
/// offers a range above 64 is taken up to its top only up to ALSA_RANGE_TOP, since ALSA's converting plugins (plug,
/// null, file) report any count up to u32::MAX and are no interface; past it cpal's own list stands.
pub const ALSA_RANGE_TOP: u32 = 1024;

/// The width to open past cpal's list, or None to keep cpal's.
pub fn wide_channels(min: u32, max: u32) -> Option<u16> {
    const CPAL_LISTS: u32 = 64;
    if max <= CPAL_LISTS {
        return None;
    }
    // A fixed width is the card's own; a range is trusted only up to ALSA_RANGE_TOP.
    if min != max && max > ALSA_RANGE_TOP {
        return None;
    }
    Some(max.min(u16::MAX as u32) as u16)
}

/// The formats the helper opens a wide card in, best first.
pub const WIDE_FORMATS: [cpal::SampleFormat; 3] = [cpal::SampleFormat::F32, cpal::SampleFormat::I32, cpal::SampleFormat::I16];

/// The rate and format a wide card opens with: the first rate of its own default, 48, 44.1 and 96 kHz, then its lowest,
/// at which one of WIDE_FORMATS `fits` together with the width (code review, 24 Nov 2026: rate and format were tested
/// apart, so hello could list a layout the open refuses).
pub fn pick_wide(default_rate: Option<u32>, rate_min: u32, fits: impl Fn(u32, cpal::SampleFormat) -> bool) -> Option<(u32, cpal::SampleFormat)> {
    let mut rates: Vec<u32> = Vec::new();
    for r in default_rate.into_iter().chain([48_000, 44_100, 96_000, rate_min]) {
        if r > 0 && !rates.contains(&r) {
            rates.push(r);
        }
    }
    rates.into_iter().find_map(|r| WIDE_FORMATS.into_iter().find(|f| fits(r, *f)).map(|f| (r, f)))
}

/// The widest capture (or, with `capture` false, playback) layout of an ALSA device past cpal's 64: its width, with
/// the rate and format `pick_wide` finds open together on it, set as cpal sets them at open (alsa/mod.rs
/// init_hw_params: access, format, rate, channels). cpal opens an output stream at any count too (protocol v2).
pub fn alsa_wide(id: &str, default_rate: Option<u32>, capture: bool) -> Option<(cpal::StreamConfig, cpal::SampleFormat)> {
    use alsa::pcm::{Access, Format, HwParams};
    let name = id.strip_prefix("alsa:")?;
    let direction = if capture { alsa::Direction::Capture } else { alsa::Direction::Playback };
    let pcm = alsa::PCM::new(name, direction, true).ok()?;
    let hw = HwParams::any(&pcm).ok()?;
    let channels = wide_channels(hw.get_channels_min().ok()?, hw.get_channels_max().ok()?)?;
    let alsa_format = |f: cpal::SampleFormat| match f {
        cpal::SampleFormat::F32 => Format::float(),
        cpal::SampleFormat::I32 => Format::s32(),
        _ => Format::s16(),
    };
    let set = |rate: u32, f: cpal::SampleFormat| -> Option<HwParams> {
        let hw = HwParams::any(&pcm).ok()?;
        hw.set_access(Access::RWInterleaved).ok()?;
        hw.set_format(alsa_format(f)).ok()?;
        hw.set_rate(rate, alsa::ValueOr::Nearest).ok()?;
        hw.set_channels(channels as u32).ok()?;
        Some(hw)
    };
    let (rate, format) = pick_wide(default_rate, hw.get_rate_min().ok()?, |r, f| set(r, f).is_some())?;
    let hw = set(rate, format)?;
    // About 10 ms inside ALSA's own period range at that layout, as for every other device (`pick_buffer`); cpal reads
    // Fixed as the period and asks a buffer of two (alsa/mod.rs DEFAULT_PERIODS), so the top is half the largest buffer.
    let max_period = match hw.get_buffer_size_max() {
        Ok(b) if b > 0 => hw.get_period_size_max().map(|p| p.min(b / 2)),
        _ => hw.get_period_size_max(),
    };
    let period = match (hw.get_period_size_min(), max_period) {
        (Ok(min), Ok(max)) if min > 0 && max >= min => cpal::SupportedBufferSize::Range {
            min: min.min(u32::MAX as i64) as u32,
            max: max.min(u32::MAX as i64) as u32,
        },
        _ => cpal::SupportedBufferSize::Unknown,
    };
    let buffer_size = crate::pick_buffer(&period, rate);
    Some((cpal::StreamConfig { channels, sample_rate: rate, buffer_size }, format))
}

pub fn start(args: &[String]) -> Next {
    let has = |a: &str| args.iter().any(|x| x == a);
    if has(FROM_LOGIN) {
        log_to_file();
        return Next::Serve;
    }
    if has("--install") {
        return install();
    }
    if has("--uninstall") {
        uninstall();
        return Next::Done;
    }
    Next::Serve
}

fn home() -> Result<PathBuf, String> {
    std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| "no HOME".to_string())
}

/// Installs and starts the login copy; on any failure this copy serves in front instead, as on Windows (code review,
/// 24 Nov 2026), so the buyer is never left with no copy running.
fn install() -> Next {
    match install_steps() {
        Ok(()) => Next::Done,
        Err(e) => {
            eprintln!("align-helper: could not install ({e}); serving from this copy until you close this terminal");
            Next::Serve
        }
    }
}

fn install_steps() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let (bin, autostart) = install_paths(&home()?);
    for dir in [bin.parent(), autostart.parent()].into_iter().flatten() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    // An older copy still serving would keep the port, and the new one would wait for it until logout (code review,
    // 24 Nov 2026): it is ended by its path, once the new file is ready, and its port given time to free.
    let end_old = || {
        let ended = end_installed_copies(&bin);
        if ended > 0 {
            eprintln!("align-helper: ended {ended} older running copy or copies");
            wait_port_free(47800, 5000);
        }
    };
    if real_path(&exe) == real_path(&bin) {
        end_old();
    } else {
        // Through a new name and a rename, as a running binary cannot be written over (ETXTBSY) but can be replaced.
        put_in_place(&exe, &bin, end_old)?;
    }
    std::fs::write(&autostart, desktop_entry(&bin)).map_err(|e| format!("{}: {e}", autostart.display()))?;
    Command::new(&bin)
        .arg(FROM_LOGIN)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("start {}: {e}", bin.display()))?;
    eprintln!("align-helper: installed at {}, started, and it starts at every login ({})", bin.display(), autostart.display());
    Ok(())
}

fn uninstall() {
    let Ok(h) = home() else { return };
    let (_, autostart) = install_paths(&h);
    match std::fs::remove_file(&autostart) {
        Ok(()) => eprintln!("align-helper: no longer starts at login"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => eprintln!("align-helper: it was not set to start at login"),
        Err(e) => eprintln!("align-helper: could not remove {}: {e}", autostart.display()),
    }
    if std::net::TcpStream::connect(("127.0.0.1", 47800)).is_ok() {
        eprintln!("align-helper: a copy is still running on port 47800 until you sign out (or: pkill -f align-link)");
    }
}

/// The login copy has no terminal, so its stderr goes to a file (fd 2 replaced with dup2).
fn log_to_file() {
    use std::os::fd::AsRawFd;
    extern "C" {
        fn dup2(old: i32, new: i32) -> i32;
    }
    let Ok(h) = home() else { return };
    let dir = h.join(".local/state");
    let _ = std::fs::create_dir_all(&dir);
    let log = dir.join("align-link.log");
    let fresh = std::fs::metadata(&log).map(|m| m.len() > LOG_MAX).unwrap_or(false);
    if let Ok(f) = std::fs::OpenOptions::new().create(true).append(!fresh).write(true).truncate(fresh).open(&log) {
        // SAFETY: both descriptors are open; fd 2 then names the log file, and f's own descriptor closes on drop.
        unsafe {
            dup2(f.as_raw_fd(), 2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_installs_into_the_users_own_folders() {
        let (bin, autostart) = install_paths(Path::new("/home/r"));
        assert_eq!(bin, PathBuf::from("/home/r/.local/bin/align-link"));
        assert_eq!(autostart, PathBuf::from("/home/r/.config/autostart/align-link.desktop"));
    }

    #[test]
    fn the_autostart_entry_runs_the_copy_at_login() {
        let e = desktop_entry(Path::new("/home/r/.local/bin/align-link"));
        assert!(e.starts_with("[Desktop Entry]\n"));
        assert!(e.contains("\nType=Application\n"));
        assert!(e.contains("\nName=Align Link\n"));
        assert!(e.contains("\nExec=\"/home/r/.local/bin/align-link\" --from-login\n"));
        assert!(e.contains("\nX-GNOME-Autostart-enabled=true\n"));
        assert!(e.contains("\nTerminal=false\n"));
    }

    #[test]
    fn a_card_wider_than_64_opens_whole() {
        assert_eq!(wide_channels(128, 128), Some(128), "fixed 128: cpal lists none, the helper opens all");
        assert_eq!(wide_channels(512, 512), Some(512));
        assert_eq!(wide_channels(2, 256), Some(256), "a card that offers 2 to 256");
        assert_eq!(wide_channels(1, ALSA_RANGE_TOP), Some(ALSA_RANGE_TOP as u16));
    }

    #[test]
    fn up_to_64_and_converting_plugins_keep_cpals_list() {
        assert_eq!(wide_channels(2, 64), None);
        assert_eq!(wide_channels(1, u32::MAX), None, "plug, null and file report any count");
        assert_eq!(wide_channels(1, ALSA_RANGE_TOP + 1), None);
        assert_eq!(wide_channels(70_000, 70_000), Some(u16::MAX), "never past cpal's u16 count");
    }

    // Code review, 24 Nov 2026: a re-install left the older copy serving until logout.
    #[test]
    fn it_ends_only_the_installed_copy_replaced_or_not() {
        let bin = Path::new("/home/r/.local/bin/align-link");
        assert!(is_installed_copy(bin, bin));
        assert!(is_installed_copy(Path::new("/home/r/.local/bin/align-link (deleted)"), bin), "renamed over");
        assert!(!is_installed_copy(Path::new("/home/r/Downloads/align-link"), bin), "the copy installing");
        assert!(!is_installed_copy(Path::new("/home/r/.local/bin/align-link-old"), bin));
    }

    #[test]
    fn a_port_reads_free_only_once_nothing_listens() {
        let l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        assert!(!port_free(port));
        drop(l);
        assert!(port_free(port));
    }

    /// Real processes: copies of sleep, one at the install place, one renamed over as an install does, one elsewhere.
    #[test]
    fn running_copies_at_the_install_place_are_ended_and_others_left() {
        let root = std::env::temp_dir().join(format!("align-link-end-{}", std::process::id()));
        let (bin, _) = install_paths(&root);
        let other = root.join("Downloads/align-link");
        for p in [&bin, &other] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::copy("/bin/sleep", p).unwrap();
        }
        let run = |p: &Path| Command::new(p).arg("60").spawn().unwrap();
        let mut a = run(&bin);
        // An install renames a new file over the running one: the old process's exe then reads " (deleted)".
        let next = bin.with_extension("partial");
        std::fs::copy("/bin/sleep", &next).unwrap();
        std::fs::rename(&next, &bin).unwrap();
        let (mut b, mut c) = (run(&bin), run(&other));
        let ended = end_installed_copies(&bin);
        let a_gone = a.try_wait().unwrap().is_some();
        let b_gone = b.try_wait().unwrap().is_some();
        let c_left = c.try_wait().unwrap().is_none();
        for p in [&mut a, &mut b, &mut c] {
            let _ = p.kill();
            let _ = p.wait();
        }
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(ended, 2);
        assert!(a_gone, "the copy renamed over");
        assert!(b_gone, "the installed copy");
        assert!(c_left, "a copy elsewhere is not the installer's to end");
    }

    // Code review, 24 Nov 2026: a symlinked or doubled-slash HOME named the install place differently from the kernel.
    #[test]
    fn the_install_place_matches_the_kernels_name_for_it() {
        let root = std::env::temp_dir().join(format!("align-link-real-{}", std::process::id()));
        let real = root.join("real-home");
        std::fs::create_dir_all(real.join(".local/bin")).unwrap();
        let link = root.join("home-link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let named = real_path(&link.join(".local/bin/align-link"));
        let real_bin = std::fs::canonicalize(real.join(".local/bin")).unwrap().join("align-link");
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(named, real_bin, "a HOME through a symlink, the file not there yet");
        let doubled = Path::new("/home/r//.local/bin/align-link");
        assert!(is_installed_copy(Path::new("/home/r/.local/bin/align-link"), doubled), "a doubled slash");
        assert!(is_installed_copy(Path::new("/home/r/.local/bin/align-link (deleted)"), doubled), "and renamed over");
    }

    #[test]
    fn a_copy_through_a_symlinked_home_is_ended() {
        let root = std::env::temp_dir().join(format!("align-link-sym-{}", std::process::id()));
        let real = root.join("real-home");
        let (bin, _) = install_paths(&real);
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::copy("/bin/sleep", &bin).unwrap();
        let link = root.join("home-link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let mut a = Command::new(&bin).arg("60").spawn().unwrap();
        let (via_link, _) = install_paths(&link);
        let ended = end_installed_copies(&via_link);
        let gone = a.try_wait().unwrap().is_some();
        let _ = a.kill();
        let _ = a.wait();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(ended, 1);
        assert!(gone);
    }

    // Code review, 24 Nov 2026: --install ended the running copy before its own copy and rename had worked.
    #[test]
    fn a_failed_copy_ends_nothing_and_leaves_the_old_copy() {
        let root = std::env::temp_dir().join(format!("align-link-put-{}", std::process::id()));
        let (bin, _) = install_paths(&root);
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::write(&bin, "old").unwrap();
        let mut ended = false;
        let r = put_in_place(&root.join("no-such-download"), &bin, || ended = true);
        let left = std::fs::read_to_string(&bin).unwrap();
        let partial = bin.with_extension("partial").exists();
        let _ = std::fs::remove_dir_all(&root);
        assert!(r.is_err());
        assert!(!ended, "the running copy is not ended for a copy that failed");
        assert_eq!(left, "old");
        assert!(!partial);
    }

    #[test]
    fn the_old_copy_ends_only_once_the_new_one_is_ready() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("align-link-ready-{}", std::process::id()));
        let (bin, _) = install_paths(&root);
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::write(&bin, "old").unwrap();
        let exe = root.join("Downloads-align-link");
        std::fs::write(&exe, "new").unwrap();
        let partial = bin.with_extension("partial");
        let mut seen = None;
        let r = put_in_place(&exe, &bin, || {
            seen = Some((std::fs::read_to_string(&partial).ok(), std::fs::read_to_string(&bin).ok()));
        });
        let after = (std::fs::read_to_string(&bin).ok(), partial.exists(), std::fs::metadata(&bin).map(|m| m.permissions().mode() & 0o777).ok());
        let _ = std::fs::remove_dir_all(&root);
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(seen, Some((Some("new".into()), Some("old".into()))), "staged, and the old file still in place, when the old copy is ended");
        assert_eq!(after, (Some("new".into()), false, Some(0o755)));
    }

    #[test]
    fn a_wide_card_opens_at_a_rate_and_format_that_fit_together() {
        use cpal::SampleFormat::{F32, I16, I32};
        // 48 kHz only in 16 bit, float only at 44.1: testing rate and format apart picked 48 kHz float, which fails.
        let split = |r: u32, f: cpal::SampleFormat| (r == 48_000 && f == I16) || (r == 44_100 && f == F32);
        assert_eq!(pick_wide(None, 8_000, split), Some((48_000, I16)));
        // Its own default rate first, as pick_rate does.
        let both = |r: u32, f: cpal::SampleFormat| (r == 96_000 || r == 48_000) && f == I32;
        assert_eq!(pick_wide(Some(96_000), 8_000, both), Some((96_000, I32)));
        assert_eq!(pick_wide(Some(0), 8_000, both), Some((48_000, I32)), "a 0 default is no default");
        assert_eq!(pick_wide(None, 22_050, |r, f| r == 22_050 && f == F32), Some((22_050, F32)), "its lowest, last");
        assert_eq!(pick_wide(Some(48_000), 8_000, |_, _| false), None, "nothing fits: cpal's own list stands");
    }

    #[test]
    fn exec_escapes_what_the_spec_reserves() {
        let e = desktop_entry(Path::new("/home/a \"b\" $c/.local/bin/align-link"));
        // Inside the quotes: \" and \$ per the Exec rules, then each backslash doubled for the string value.
        assert!(e.contains(r#"Exec="/home/a \\"b\\" \\$c/.local/bin/align-link" --from-login"#), "{e}");
    }
}
