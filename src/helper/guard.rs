//! Helper process guard: runs first, before anything is read or parsed.
//! Std + libc only, no `crate::` imports.
//!

use std::fmt;
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::OnceLock;

/// Only this binary may run as the helper.
pub(crate) const EXPECTED_EXE: &str = "/usr/bin/emerge";
pub(crate) const FD_IN: i32 = 3;
pub(crate) const FD_OUT: i32 = 4;

/// PATH for the helper and for hook/scriptlet children.
/// Absolute Exec= paths in hooks do not need this, but many `.install`
/// scriptlets and third-party hooks call bare `depmod`/`mkinitcpio`/…
const SAFE_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// prctl() is variadic and wants full-width args.
const ZERO: libc::c_ulong = 0;

/// Programs that may sit between the front end and the helper.
const ELEVATORS: &[&str] = &[
    "/usr/bin/sudo",
    "/usr/bin/sudo-rs",
    "/usr/bin/doas",
    "/usr/bin/pkexec",
];

/// Who the helper works for (uid, gid), fixed once at start. `None` when
/// nothing trustworthy says (then only root-owned input is accepted and
/// nothing is written on behalf of a user).
static INVOKER: OnceLock<Option<(u32, u32)>> = OnceLock::new();

pub(crate) fn invoker() -> Option<(u32, u32)> {
    INVOKER.get().copied().flatten()
}

#[derive(Debug)]
pub(crate) struct GuardError(String);

impl fmt::Display for GuardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn err(msg: impl Into<String>) -> GuardError {
    GuardError(msg.into())
}

fn os_err(what: &str) -> GuardError {
    err(format!("{}: {}", what, io::Error::last_os_error()))
}

/// Call first thing in the helper path of `main()`.
pub(crate) fn harden() -> Result<(), GuardError> {
    // SAFETY: plain getters/setters below, no pointers except where noted.
    let ppid = unsafe { libc::getppid() };

    check_ids(unsafe { libc::getuid() }, unsafe { libc::geteuid() })?;
    check_exe_in(Path::new("/proc/self/exe"), Path::new(EXPECTED_EXE), 0)?;

    ensure_std_fds()?;
    // A terminal here means someone ran the helper by hand.
    if !is_channel(0) || !is_channel(1) {
        return Err(err("stdin/stdout must be pipes/sockets"));
    }
    // Who started us: the installed front end, directly or through
    // sudo/doas/pkexec. Must happen before clean_env() drops what the
    // starter handed over.
    let hops = find_starter(ppid)?;
    let _ = INVOKER.set(read_invoker(hops == 0));
    clean_env();

    unsafe { libc::umask(0o077) };
    std::env::set_current_dir("/").map_err(|e| err(format!("chdir /: {}", e)))?;
    // No core dumps / ptrace-by-attach of a root process.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, ZERO, ZERO, ZERO, ZERO) } != 0 {
        return Err(os_err("prctl(DUMPABLE)"));
    }
    let no_core = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &no_core) } != 0 {
        return Err(os_err("setrlimit(CORE)"));
    }

    close_fds_from(3);
    move_channel()?;

    // Belt and braces: the real "client died" signal is EOF on fd 3.
    let sigterm = libc::SIGTERM as libc::c_ulong;
    if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, sigterm, ZERO, ZERO, ZERO) } != 0 {
        return Err(os_err("prctl(PDEATHSIG)"));
    }
    // Parent may have died before the signal was armed.
    if unsafe { libc::getppid() } != ppid {
        return Err(err("parent exited during startup"));
    }
    Ok(())
}

/// stdin/stdout -> fd 3/4 (close-on-exec), then stdin = /dev/null and
/// stdout = stderr. Call after everything >= 3 is closed.
fn move_channel() -> Result<(), GuardError> {
    // SAFETY: plain fd syscalls on fds we own; valid C string.
    unsafe {
        if libc::dup2(0, FD_IN) != FD_IN || libc::dup2(1, FD_OUT) != FD_OUT {
            return Err(os_err("dup2(channel)"));
        }
        for fd in [FD_IN, FD_OUT] {
            if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) != 0 {
                return Err(os_err("fcntl(CLOEXEC)"));
            }
        }
        let null = std::ffi::CString::new("/dev/null").unwrap();
        let nfd = libc::open(null.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
        if nfd < 0 || libc::dup2(nfd, 0) != 0 {
            return Err(os_err("stdin -> /dev/null"));
        }
        libc::close(nfd);
        if libc::dup2(2, 1) != 1 {
            return Err(os_err("stdout -> stderr"));
        }
    }
    Ok(())
}

/// Real and effective uid must both be root (sudo/doas/pkexec do that).
fn check_ids(ruid: u32, euid: u32) -> Result<(), GuardError> {
    if ruid != 0 || euid != 0 {
        return Err(err("must run as root"));
    }
    Ok(())
}

/// `link` (/proc/self/exe) must point at `expected`, and the binary
/// must be a regular file owned by `uid`, not group/world-writable.
/// A " (deleted)" exe (replaced mid-run) fails the path compare.
fn check_exe_in(link: &Path, expected: &Path, uid: u32) -> Result<(), GuardError> {
    let actual = std::fs::read_link(link).map_err(|e| err(format!("readlink exe: {}", e)))?;
    if actual != expected {
        return Err(err(format!(
            "unexpected binary {} (want {})",
            actual.display(),
            expected.display()
        )));
    }
    let md = File::open(link)
        .and_then(|f| f.metadata())
        .map_err(|e| err(format!("stat exe: {}", e)))?;
    if !md.is_file() || md.uid() != uid || md.mode() & 0o022 != 0 {
        return Err(err("binary not root-owned or is writable by others"));
    }
    Ok(())
}

/// The executable behind `pid`. Root may read any `/proc/<pid>/exe`.
fn exe_of(pid: i32) -> Option<std::path::PathBuf> {
    std::fs::read_link(format!("/proc/{}/exe", pid)).ok()
}

/// Parent of `pid` from `/proc/<pid>/stat`.
fn ppid_of(pid: i32) -> Option<i32> {
    let st = std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    ppid_from_stat(&st)
}

/// `pid (comm) S ppid ...`: comm may hold spaces and parentheses, so
/// everything is counted from the last `)`.
fn ppid_from_stat(st: &str) -> Option<i32> {
    let rest = st.get(st.rfind(')')? + 1..)?;
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// Is `pid` the installed front end? A binary replaced while it runs
/// (an upgrade of aura-emerge itself) reads `... (deleted)`.
fn is_front_end(pid: i32) -> bool {
    let Some(exe) = exe_of(pid) else {
        return false;
    };
    let exe = exe.to_string_lossy().into_owned();
    let exe = exe.strip_suffix(" (deleted)").unwrap_or(exe.as_str());
    exe == EXPECTED_EXE
}

/// Walks up from `ppid` over sudo/doas/pkexec processes (sudo may have
/// a monitor process too) until the installed front end turns up.
/// Returns how many elevator hops it took (0 = started by it directly).
fn find_starter(ppid: i32) -> Result<u32, GuardError> {
    let mut pid = ppid;
    for hops in 0..4u32 {
        if is_front_end(pid) {
            return Ok(hops);
        }
        let Some(exe) = exe_of(pid) else {
            break;
        };
        if !ELEVATORS.iter().any(|e| exe.as_path() == Path::new(e)) {
            break;
        }
        let Some(up) = ppid_of(pid) else {
            break;
        };
        pid = up;
    }
    Err(err("not started by the installed emerge front end"))
}

/// uid/gid of the invoking user. Root's own front end passes it in
/// `AE_INVOKER_UID/GID` (only trusted when it started us directly);
/// through sudo it is `SUDO_UID/GID`, which sudo sets itself.
fn read_invoker(direct: bool) -> Option<(u32, u32)> {
    let num = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u32>().ok());
    let pair = |u: &str, g: &str| match (num(u), num(g)) {
        (Some(u), Some(g)) if u != 0 => Some((u, g)),
        _ => None,
    };
    if direct && let Some(p) = pair("AE_INVOKER_UID", "AE_INVOKER_GID") {
        return Some(p);
    }
    pair("SUDO_UID", "SUDO_GID")
}

/// If 0/1/2 are closed, later open() would reuse them. Plug with /dev/null.
fn ensure_std_fds() -> Result<(), GuardError> {
    for fd in 0..3 {
        // SAFETY: F_GETFD on an arbitrary fd is harmless.
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } == -1 {
            let null = std::ffi::CString::new("/dev/null").unwrap();
            let got = unsafe { libc::open(null.as_ptr(), libc::O_RDWR) };
            if got != fd {
                return Err(err("cannot reopen std fds"));
            }
        }
    }
    Ok(())
}

/// `aura-emerge/<ver> (Linux <arch>) libalpm/<ver>`, the shape pacman uses.
fn user_agent_from(app: &str, arch: &str, alpm_ver: &str) -> String {
    format!("aura-emerge/{} (Linux {}) libalpm/{}", app, arch, alpm_ver)
}

/// libalpm reads its HTTP User-Agent only from `HTTP_USER_AGENT`, and the
/// environment is wiped below. Without one a mirror behind a firewall
/// (mirror.krfoss.org, say) answers 403 with an HTML page, and the next
/// mirrors then fail with 416 on the leftover partial file.
pub(crate) fn user_agent() -> String {
    user_agent_from(
        env!("CARGO_PKG_VERSION"),
        std::env::consts::ARCH,
        alpm::version(),
    )
}

/// Drops everything inherited; nothing from the user's env is trusted.
fn clean_env() {
    let keys: Vec<_> = std::env::vars_os().map(|(k, _)| k).collect();
    for k in keys {
        // SAFETY: called only from helper main before any threads; 2024 edition
        // marks set_var/remove_var unsafe (data-race if concurrent readers).
        unsafe { std::env::remove_var(k) };
    }
    // SAFETY: single-threaded helper startup (see above).
    unsafe { std::env::set_var("PATH", SAFE_PATH) };
    unsafe { std::env::set_var("LANG", "C") };
    unsafe { std::env::set_var("LC_ALL", "C") };
    // Hooks/scriptlets that touch $HOME (gpg, user unit paths, …).
    unsafe { std::env::set_var("HOME", "/root") };
    // Ours, never the caller's: see `user_agent`.
    unsafe { std::env::set_var("HTTP_USER_AGENT", user_agent()) };
}

/// Closes every fd >= `min`.
fn close_fds_from(min: libc::c_uint) {
    // SAFETY: plain syscall, no pointers.
    let r = unsafe {
        libc::syscall(
            libc::SYS_close_range,
            min,
            libc::c_uint::MAX,
            0 as libc::c_uint,
        )
    };
    if r == 0 {
        return;
    }
    // Kernel without close_range: brute force.
    let open_max = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
    let max: i32 = if open_max < 0 {
        1024
    } else {
        open_max.min(65536) as i32
    };
    for fd in (min as i32)..max {
        unsafe { libc::close(fd) };
    }
}

fn is_channel(fd: i32) -> bool {
    // SAFETY: zeroed stat is a valid out-buffer.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return false;
    }
    let kind = st.st_mode & libc::S_IFMT;
    kind == libc::S_IFIFO || kind == libc::S_IFSOCK
}

// `clean_env`, `umask`, `close_fds_from` etc. change process-wide state
// and would break parallel tests, so only the pure checks are tested.
#[cfg(test)]
mod tests {
    #[test]
    fn user_agent_reads_like_pacmans() {
        assert_eq!(
            super::user_agent_from("3.0.44-beta", "x86_64", "16.0.1"),
            "aura-emerge/3.0.44-beta (Linux x86_64) libalpm/16.0.1"
        );
        // What really goes out is one clean printable-ASCII header value.
        let ua = super::user_agent();
        assert!(ua.starts_with("aura-emerge/") && ua.contains(" libalpm/"));
        assert!(ua.chars().all(|c| c.is_ascii_graphic() || c == ' '));
    }

    use super::*;

    fn euid() -> u32 {
        unsafe { libc::geteuid() }
    }

    #[test]
    fn ids_must_both_be_root() {
        assert!(check_ids(0, 0).is_ok());
        assert!(check_ids(1000, 0).is_err());
        assert!(check_ids(0, 1000).is_err());
        assert!(check_ids(1000, 1000).is_err());
    }

    #[test]
    fn exe_checks() {
        let link = Path::new("/proc/self/exe");
        let me = std::fs::read_link(link).unwrap();
        let mode = std::fs::metadata(&me).unwrap().mode();

        // right path: ok only if our test binary isn't group/world-writable
        let ok = check_exe_in(link, &me, euid()).is_ok();
        assert_eq!(ok, mode & 0o022 == 0);

        // wrong path / wrong owner always fail
        assert!(check_exe_in(link, Path::new(EXPECTED_EXE), euid()).is_err());
        assert!(check_exe_in(link, &me, euid() + 1).is_err());
        assert!(check_exe_in(Path::new("/nonexistent"), &me, euid()).is_err());
    }

    #[test]
    fn ppid_is_counted_from_the_last_paren() {
        assert_eq!(ppid_from_stat("12 (emerge) S 7 12 12 0"), Some(7));
        assert_eq!(ppid_from_stat("12 (a) b (c)) S 99 1 1 0"), Some(99));
        assert_eq!(ppid_from_stat("garbage"), None);
        assert_eq!(ppid_from_stat("12 (x) S"), None);
    }

    #[test]
    fn a_test_binary_is_not_the_front_end() {
        let me = std::process::id() as i32;
        assert!(!is_front_end(me));
        assert!(find_starter(me).is_err());
    }

    #[test]
    fn channel_detection() {
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        assert!(is_channel(fds[0]) && is_channel(fds[1]));
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
        let f = File::open("/proc/self/exe").unwrap();
        assert!(!is_channel(std::os::fd::AsRawFd::as_raw_fd(&f)));
        assert!(!is_channel(-1));
    }
}
