//! Facts about the machine and the run, for the top of a `--log` session
//! file, plus the bookkeeping behind the per-build log lines (which builds
//! run at the same time, load and memory when each starts and ends).
//!
//! Everything here is best effort: a file that cannot be read is a missing
//! line, never an error. Nothing secret goes in: environment variables are
//! taken from a fixed list, proxy URLs lose their credentials, and neither
//! the host name nor the user name is recorded.

use std::collections::HashMap;
use std::ffi::CString;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

// ── time ────────────────────────────────────────────────────────────────────

/// `2026-11-29 10:35:01Z` (UTC) for a Unix time.
pub(crate) fn utc_stamp(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Days since 1970-01-01 to a calendar date (Hinnant's civil_from_days).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}Z",
        y,
        m,
        d,
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    )
}

pub(crate) fn now_stamp() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| utc_stamp(d.as_secs()))
        .unwrap_or_default()
}

static START: OnceLock<Instant> = OnceLock::new();

/// Start of the run, for the `+12.3s` offsets in the log.
pub(crate) fn mark_start() {
    let _ = START.set(Instant::now());
}

pub(crate) fn since_start() -> f64 {
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

// ── small readers ───────────────────────────────────────────────────────────

fn read(path: &str) -> Option<String> {
    fs::read_to_string(path).ok()
}

fn read_trim(path: &str) -> Option<String> {
    read(path)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// `/proc/meminfo` as `name -> kB`.
fn meminfo() -> HashMap<String, u64> {
    let mut m = HashMap::new();
    for line in read("/proc/meminfo").unwrap_or_default().lines() {
        if let Some((k, v)) = line.split_once(':')
            && let Some(n) = v.split_whitespace().next().and_then(|n| n.parse().ok())
        {
            m.insert(k.to_string(), n);
        }
    }
    m
}

fn gib(kb: u64) -> String {
    format!("{:.1} GiB", kb as f64 / 1_048_576.0)
}

fn bytes_gib(b: u64) -> String {
    format!("{:.1} GiB", b as f64 / 1_073_741_824.0)
}

/// First non-empty line of a tool's `--version`, preferring one that
/// contains `prefer` (pacman prints a banner first).
fn first_line(text: &str, prefer: Option<&str>) -> String {
    let lines = || text.lines().map(str::trim).filter(|l| !l.is_empty());
    if let Some(p) = prefer
        && let Some(l) = lines().find(|l| l.contains(p))
    {
        return l.to_string();
    }
    lines().next().unwrap_or("").to_string()
}

fn tool_version(bin: &str, prefer: Option<&str>) -> Option<String> {
    if !Path::new(bin).exists() {
        return None;
    }
    let out = crate::packages::cmd_stdout(bin, &["--version"])?;
    let l = first_line(&out, prefer);
    if l.is_empty() { None } else { Some(l) }
}

/// Proxy URLs may carry `user:password@`.
fn mask_url(v: &str) -> String {
    match (v.find("://"), v.rfind('@')) {
        (Some(i), Some(j)) if j > i => format!("{}***@{}", &v[..i + 3], &v[j + 1..]),
        _ => v.to_string(),
    }
}

/// `-jN` / `--jobs=N` from a MAKEFLAGS string; `None` = absent or unlimited.
fn makeflags_jobs(v: &str) -> Option<u32> {
    let mut it = v.split_whitespace().peekable();
    while let Some(t) = it.next() {
        if let Some(n) = t.strip_prefix("--jobs=") {
            return n.parse().ok();
        }
        if t == "-j" || t == "--jobs" {
            return it.peek().and_then(|n| n.parse().ok());
        }
        if let Some(n) = t.strip_prefix("-j")
            && !n.is_empty()
        {
            return n.parse().ok();
        }
    }
    None
}

// ── load / memory snapshot ──────────────────────────────────────────────────

/// `load 0.8 1.2 3.2 | mem-avail 5.2 GiB / 31.2 GiB | swap-used 0.0 GiB |
/// mem-pressure 0.00`, for the start and end line of every build.
pub(crate) fn snapshot() -> String {
    let mut s = String::new();
    if let Some(l) = read("/proc/loadavg") {
        let mut it = l.split_whitespace();
        let _ = write!(
            s,
            "load {} {} {}",
            it.next().unwrap_or("?"),
            it.next().unwrap_or("?"),
            it.next().unwrap_or("?")
        );
    }
    let mi = meminfo();
    if let (Some(a), Some(t)) = (mi.get("MemAvailable"), mi.get("MemTotal")) {
        let _ = write!(s, " | mem-avail {} / {}", gib(*a), gib(*t));
    }
    if let (Some(t), Some(f)) = (mi.get("SwapTotal"), mi.get("SwapFree"))
        && *t > 0
    {
        let _ = write!(s, " | swap-used {}", gib(t.saturating_sub(*f)));
    }
    if let Some(p) = read("/proc/pressure/memory")
        && let Some(line) = p.lines().find(|l| l.starts_with("some"))
        && let Some(avg) = line.split_whitespace().find_map(|t| t.strip_prefix("avg10="))
    {
        let _ = write!(s, " | mem-pressure {}", avg);
    }
    s
}

// ── builds running at the same time ─────────────────────────────────────────

static BUILDS: Mutex<Vec<(u32, String)>> = Mutex::new(Vec::new());
static NEXT_BUILD: AtomicU32 = AtomicU32::new(1);

fn running_list(g: &[(u32, String)]) -> String {
    let names: Vec<String> = g.iter().map(|(i, l)| format!("#{} {}", i, l)).collect();
    format!("{} [{}]", g.len(), names.join(", "))
}

/// Registers a build. Returns its number and the list of builds running
/// now (itself included), e.g. `3 [#1 foo, #2 bar, #3 baz]`.
pub(crate) fn build_started(label: &str) -> (u32, String) {
    let id = NEXT_BUILD.fetch_add(1, Ordering::Relaxed);
    let mut g = BUILDS.lock().unwrap_or_else(|e| e.into_inner());
    g.push((id, label.to_string()));
    (id, running_list(&g))
}

/// Unregisters a build; returns what is still running.
pub(crate) fn build_finished(id: u32) -> String {
    let mut g = BUILDS.lock().unwrap_or_else(|e| e.into_inner());
    g.retain(|(i, _)| *i != id);
    running_list(&g)
}

// ── mounts and free space ───────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
struct Mount {
    point: String,
    fstype: String,
    opts: String,
}

/// Parses `/proc/self/mountinfo`.
fn parse_mountinfo(text: &str) -> Vec<Mount> {
    let mut out = Vec::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split(' ').collect();
        let Some(dash) = f.iter().position(|t| *t == "-") else {
            continue;
        };
        if f.len() < 6 || f.len() < dash + 3 {
            continue;
        }
        out.push(Mount {
            point: f[4].replace("\\040", " "),
            fstype: f[dash + 1].to_string(),
            opts: f[5].to_string(),
        });
    }
    out
}

/// The mount holding `path`: the longest mount point that contains it.
fn mount_for<'a>(path: &Path, mounts: &'a [Mount]) -> Option<&'a Mount> {
    mounts
        .iter()
        .filter(|m| path.starts_with(&m.point))
        .max_by_key(|m| m.point.len())
}

/// (free to users, total) bytes of the filesystem holding `path`.
fn space(path: &Path) -> Option<(u64, u64)> {
    let c = CString::new(path.to_string_lossy().as_bytes()).ok()?;
    // SAFETY: statvfs fills a zeroed struct for a valid NUL-terminated path.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let bs = st.f_frsize as u64;
    Some((st.f_bavail as u64 * bs, st.f_blocks as u64 * bs))
}

fn dir_line(label: &str, path: &Path, mounts: &[Mount]) -> String {
    if !path.exists() {
        return format!("  {:<14} {} (does not exist yet)\n", label, path.display());
    }
    let mut s = format!("  {:<14} {}", label, path.display());
    if let Some(m) = mount_for(path, mounts) {
        let flags: Vec<&str> = m
            .opts
            .split(',')
            .filter(|o| matches!(*o, "ro" | "noexec" | "nosuid" | "nodev"))
            .collect();
        let _ = write!(s, "  [{} on {}", m.fstype, m.point);
        if !flags.is_empty() {
            let _ = write!(s, ", {}", flags.join(","));
        }
        s.push(']');
    }
    if let Some((free, total)) = space(path) {
        let _ = write!(s, "  free {} of {}", bytes_gib(free), bytes_gib(total));
    }
    s.push('\n');
    s
}

// ── limits ──────────────────────────────────────────────────────────────────

macro_rules! rlim {
    ($res:expr) => {{
        let mut r = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: getrlimit writes one rlimit struct.
        if unsafe { libc::getrlimit($res, &mut r) } == 0 {
            Some((r.rlim_cur, r.rlim_max))
        } else {
            None
        }
    }};
}

fn lim(v: libc::rlim_t) -> String {
    if v == libc::RLIM_INFINITY {
        "unlimited".to_string()
    } else {
        v.to_string()
    }
}

fn rlim_line(name: &str, v: Option<(libc::rlim_t, libc::rlim_t)>) -> String {
    match v {
        Some((c, m)) => format!("{} {}/{}", name, lim(c), lim(m)),
        None => format!("{} ?", name),
    }
}

// ── the report ──────────────────────────────────────────────────────────────

/// Environment variables worth knowing about when a build misbehaves.
const ENV_LIST: &[&str] = &[
    "PATH",
    "SHELL",
    "TERM",
    "COLORTERM",
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "LC_MESSAGES",
    "LC_CTYPE",
    "TMPDIR",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_RUNTIME_DIR",
    "MAKEFLAGS",
    "NINJAFLAGS",
    "CFLAGS",
    "CXXFLAGS",
    "CPPFLAGS",
    "LDFLAGS",
    "RUSTFLAGS",
    "CARGO_HOME",
    "CARGO_TARGET_DIR",
    "CARGO_BUILD_JOBS",
    "RUSTUP_TOOLCHAIN",
    "RUSTC_WRAPPER",
    "CC",
    "CXX",
    "LD",
    "AR",
    "CCACHE_DIR",
    "CCACHE_DISABLE",
    "SCCACHE_DIR",
    "GOFLAGS",
    "GOPATH",
    "GOCACHE",
    "GOMAXPROCS",
    "JAVA_HOME",
    "SUDO_UID",
    "DOAS_USER",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
];

fn section(out: &mut String, title: &str) {
    let _ = writeln!(out, "[{}]", title);
}

/// The block written once under the command line at the top of a session
/// log. Call after `runtime::init`.
pub(crate) fn report() -> String {
    let rt = crate::runtime::get();
    let mut o = String::new();
    let _ = writeln!(o, "=== environment ===");

    section(&mut o, "run");
    let _ = writeln!(
        o,
        "  aura-emerge {} ({}), libalpm {}",
        env!("CARGO_PKG_VERSION"),
        if cfg!(debug_assertions) {
            "debug build"
        } else {
            "release build"
        },
        alpm::version()
    );
    let _ = writeln!(o, "  started        {} (unix {})", now_stamp(), {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    });
    let _ = writeln!(
        o,
        "  jobs           official {} / AUR+ABS {} | load-average {} | keep-going {} | debug {}",
        rt.jobsr,
        rt.jobsa,
        rt.load_average
            .map(|v| v.to_string())
            .unwrap_or_else(|| "off".into()),
        rt.keep_going,
        rt.debug
    );
    let cfg = &rt.config;
    let _ = writeln!(
        o,
        "  FEATURES       {}",
        if cfg.features.is_empty() {
            "(none)".to_string()
        } else {
            cfg.features.join(" ")
        }
    );
    let _ = writeln!(
        o,
        "  default opts   {}",
        if cfg.default_flags.is_empty() {
            "(none)".to_string()
        } else {
            cfg.default_flags.join(" ")
        }
    );
    for (k, v) in &cfg.build_vars {
        let _ = writeln!(o, "  make.conf      {}={}", k, v.display());
    }
    // SAFETY: plain getters.
    let (uid, euid) = unsafe { (libc::getuid(), libc::geteuid()) };
    let _ = writeln!(
        o,
        "  user           uid {} euid {} | via {}",
        uid,
        euid,
        if std::env::var_os("SUDO_UID").is_some() {
            "sudo"
        } else if std::env::var_os("DOAS_USER").is_some() {
            "doas"
        } else {
            "direct login"
        }
    );

    section(&mut o, "machine");
    let osr = read("/etc/os-release").unwrap_or_default();
    let osv = |key: &str| {
        osr.lines()
            .find_map(|l| l.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
            .map(|v| v.trim_matches('"').to_string())
    };
    let _ = writeln!(
        o,
        "  system         {} ({})",
        osv("PRETTY_NAME").unwrap_or_else(|| "unknown".into()),
        std::env::consts::ARCH
    );
    let _ = writeln!(
        o,
        "  kernel         {} {}",
        read_trim("/proc/sys/kernel/osrelease").unwrap_or_default(),
        read_trim("/proc/sys/kernel/version").unwrap_or_default()
    );
    let cpuinfo = read("/proc/cpuinfo").unwrap_or_default();
    let model = cpuinfo
        .lines()
        .find(|l| l.starts_with("model name"))
        .and_then(|l| l.split_once(':'))
        .map(|(_, v)| v.trim().to_string())
        .unwrap_or_else(|| "unknown".into());
    let threads = cpuinfo
        .lines()
        .filter(|l| l.starts_with("processor"))
        .count();
    let _ = writeln!(
        o,
        "  cpu            {} | {} threads (available to us: {})",
        model,
        threads,
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(0)
    );
    if let Some(g) = read_trim("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor") {
        let _ = writeln!(o, "  cpu governor   {}", g);
    }
    let mi = meminfo();
    let _ = writeln!(
        o,
        "  memory         {} total, {} available | swap {} total, {} free",
        gib(*mi.get("MemTotal").unwrap_or(&0)),
        gib(*mi.get("MemAvailable").unwrap_or(&0)),
        gib(*mi.get("SwapTotal").unwrap_or(&0)),
        gib(*mi.get("SwapFree").unwrap_or(&0))
    );
    let _ = writeln!(o, "  now            {}", snapshot());
    if let Some(l) = read_trim("/sys/kernel/security/lsm") {
        let _ = writeln!(o, "  security (LSM) {}", l);
    }
    // The sandbox needs unprivileged user namespaces.
    let _ = writeln!(
        o,
        "  user namespaces max_user_namespaces={} unprivileged_userns_clone={} apparmor_restrict={}",
        read_trim("/proc/sys/user/max_user_namespaces").unwrap_or_else(|| "?".into()),
        read_trim("/proc/sys/kernel/unprivileged_userns_clone")
            .unwrap_or_else(|| "n/a".into()),
        read_trim("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
            .unwrap_or_else(|| "n/a".into())
    );

    section(&mut o, "limits");
    let _ = writeln!(
        o,
        "  {} | {} | {} | {}",
        rlim_line("nofile", rlim!(libc::RLIMIT_NOFILE)),
        rlim_line("nproc", rlim!(libc::RLIMIT_NPROC)),
        rlim_line("stack", rlim!(libc::RLIMIT_STACK)),
        rlim_line("as", rlim!(libc::RLIMIT_AS))
    );
    // This process's cgroup (systemd slice/scope): memory.max and friends
    // decide whether a big parallel build gets OOM-killed.
    if let Some(cg) = read("/proc/self/cgroup")
        && let Some(path) = cg.lines().find_map(|l| l.strip_prefix("0::"))
    {
        let base = format!("/sys/fs/cgroup{}", path.trim());
        let _ = writeln!(o, "  cgroup         {}", path.trim());
        for f in ["memory.max", "memory.high", "memory.swap.max", "cpu.max", "pids.max"] {
            if let Some(v) = read_trim(&format!("{}/{}", base, f)) {
                let _ = writeln!(o, "    {:<16} {}", f, v);
            }
        }
    }

    section(&mut o, "shell and terminal");
    let shell = std::env::var("SHELL").unwrap_or_default();
    let shell_ver = if shell.is_empty() {
        None
    } else {
        tool_version(&shell, None)
    };
    let _ = writeln!(
        o,
        "  login shell    {}{}",
        if shell.is_empty() { "(SHELL unset)" } else { shell.as_str() },
        shell_ver.map(|v| format!(" - {}", v)).unwrap_or_default()
    );
    // SAFETY: getppid and isatty are plain calls.
    let ppid = unsafe { libc::getppid() };
    let _ = writeln!(
        o,
        "  parent process {} (pid {})",
        read_trim(&format!("/proc/{}/comm", ppid)).unwrap_or_else(|| "?".into()),
        ppid
    );
    let tty = |fd| unsafe { libc::isatty(fd) } == 1;
    let _ = writeln!(
        o,
        "  tty            stdin {} stdout {} stderr {} | TERM={} COLORTERM={}",
        tty(0),
        tty(1),
        tty(2),
        std::env::var("TERM").unwrap_or_default(),
        std::env::var("COLORTERM").unwrap_or_default()
    );

    section(&mut o, "tools");
    let _ = writeln!(o, "  libalpm        {}", alpm::version());
    for (name, bin, prefer) in [
        ("makepkg", crate::MAKEPKG_BIN, None),
        ("pacman", "/usr/bin/pacman", Some("Pacman")),
        ("bwrap", "/usr/bin/bwrap", None),
        ("fakeroot", "/usr/bin/fakeroot", None),
        ("git", "/usr/bin/git", None),
        ("gcc", "/usr/bin/gcc", None),
        ("clang", "/usr/bin/clang", None),
        ("rustc", "/usr/bin/rustc", None),
        ("ccache", "/usr/bin/ccache", None),
        ("sccache", "/usr/bin/sccache", None),
        ("sudo", "/usr/bin/sudo", None),
    ] {
        match tool_version(bin, prefer) {
            Some(v) => {
                let _ = writeln!(o, "  {:<14} {}", name, v);
            }
            None if Path::new(bin).exists() => {
                let _ = writeln!(o, "  {:<14} present (no version output)", name);
            }
            None => {}
        }
    }

    section(&mut o, "pacman.conf");
    match alpm_utils::config::Config::new() {
        Ok(c) => {
            let _ = writeln!(
                o,
                "  architecture   {} | ParallelDownloads {}",
                c.architecture.join(" "),
                c.parallel_downloads
            );
            let repos: Vec<String> = c
                .repos
                .iter()
                .map(|r| format!("{}({})", r.name, r.servers.len()))
                .collect();
            let _ = writeln!(o, "  repositories   {} (servers in brackets)", repos.join(" "));
            let _ = writeln!(
                o,
                "  HoldPkg {} | IgnorePkg {} | IgnoreGroup {}",
                c.hold_pkg.len(),
                c.ignore_pkg.join(" "),
                c.ignore_group.join(" ")
            );
        }
        Err(e) => {
            let _ = writeln!(o, "  cannot read: {}", e);
        }
    }

    section(&mut o, "makepkg.conf (effective)");
    let mp = crate::packages::read_makepkg_vars();
    let mut keys: Vec<&String> = mp.keys().collect();
    keys.sort();
    for k in keys {
        let v = &mp[k];
        if !v.is_empty() {
            let _ = writeln!(o, "  {}={}", k, v);
        }
    }
    // jobs x make -j: the number that explains a build that thrashes.
    let mf = std::env::var("MAKEFLAGS")
        .ok()
        .or_else(|| mp.get("MAKEFLAGS").cloned())
        .unwrap_or_default();
    match makeflags_jobs(&mf) {
        Some(n) => {
            let _ = writeln!(
                o,
                "  parallelism    --jobsa {} x make -j{} = up to {} compile jobs on {} threads",
                rt.jobsa,
                n,
                rt.jobsa as u64 * n as u64,
                threads
            );
        }
        None => {
            let _ = writeln!(
                o,
                "  parallelism    --jobsa {} builds, MAKEFLAGS gives no job count",
                rt.jobsa
            );
        }
    }

    section(&mut o, "directories");
    let mounts = parse_mountinfo(&read("/proc/self/mountinfo").unwrap_or_default());
    let mut dirs: Vec<(String, std::path::PathBuf)> = vec![
        ("/tmp".into(), "/tmp".into()),
        ("/var/lib/pacman".into(), "/var/lib/pacman".into()),
    ];
    if let Ok(t) = std::env::var("TMPDIR")
        && !t.is_empty()
    {
        dirs.push(("TMPDIR".into(), t.into()));
    }
    if let Ok(h) = std::env::var("HOME")
        && !h.is_empty()
    {
        dirs.push(("HOME".into(), h.into()));
    }
    if let Some(p) = crate::packages::pacman_cache_dir() {
        dirs.push(("pacman cache".into(), p));
    }
    if let Some(p) = crate::packages::source_cache_dir() {
        dirs.push(("sources".into(), p));
    }
    if let Some(p) = crate::packages::package_cache_dir() {
        dirs.push(("packages".into(), p));
    }
    for (label, path) in &dirs {
        o.push_str(&dir_line(label, path, &mounts));
    }

    section(&mut o, "environment (fixed list, credentials masked)");
    for k in ENV_LIST {
        if let Ok(v) = std::env::var(k) {
            let v = if k.to_ascii_lowercase().ends_with("proxy") {
                mask_url(&v)
            } else {
                v
            };
            let _ = writeln!(o, "  {}={}", k, v);
        }
    }
    let mut extra: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| k.starts_with("AE_") || k.starts_with("EMERGE_"))
        .collect();
    extra.sort();
    for (k, v) in extra {
        let _ = writeln!(o, "  {}={}", k, v);
    }
    let _ = writeln!(o, "=== end of environment ===");
    o
}

// ── automatic debug log ─────────────────────────────────────────────────────

/// `20261129-173004` in local time.
fn local_stamp_compact() -> String {
    // SAFETY: time/localtime_r with a zeroed tm and a valid pointer.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

/// How many automatic debug logs are kept.
const KEEP_LOGS: usize = 20;

/// Where `--debug` writes its log when no `--log PATH` is given:
/// `$XDG_STATE_HOME/aura-emerge/logs/emerge-<date>-<time>-<pid>.log`
/// (default `~/.local/state/...`), one file per run, the newest
/// `KEEP_LOGS` kept. `None` when no home can be found or the directory
/// cannot be created.
pub(crate) fn default_log_path() -> Option<std::path::PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let base = match std::env::var("XDG_STATE_HOME") {
        Ok(x) if !x.is_empty() => std::path::PathBuf::from(x),
        _ => std::path::PathBuf::from(std::env::var("HOME").ok().filter(|h| !h.is_empty())?)
            .join(".local/state"),
    };
    let dir = base.join("aura-emerge").join("logs");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .ok()?;
    let mut old: Vec<String> = fs::read_dir(&dir)
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("emerge-") && n.ends_with(".log"))
        .collect();
    old.sort();
    // Room for the one about to be created.
    while old.len() >= KEEP_LOGS {
        let victim = old.remove(0);
        let _ = fs::remove_file(dir.join(victim));
    }
    Some(dir.join(format!(
        "emerge-{}-{}.log",
        local_stamp_compact(),
        std::process::id()
    )))
}

// ── why a repo signature is "invalid" ───────────────────────────────────────

pub(crate) struct SigDiagnosis {
    /// One line for the terminal.
    pub(crate) verdict: String,
    /// Files, sizes and gpg's own output, for the log.
    pub(crate) detail: String,
}

/// Verifies `<dbpath>/sync/<repo>.db.sig` against the `.db` with the pacman
/// keyring, the way libalpm does, and says what gpg found. `repo` must be
/// a plain repository name.
pub(crate) fn sig_diagnosis(repo: &str) -> SigDiagnosis {
    use std::process::{Command, Stdio};
    let conf = alpm_utils::config::Config::new().ok();
    let dbpath = conf
        .as_ref()
        .map(|c| c.db_path.trim_end_matches('/').to_string())
        .unwrap_or_else(|| "/var/lib/pacman".into());
    let gpgdir = conf
        .as_ref()
        .map(|c| c.gpg_dir.clone())
        .unwrap_or_else(|| "/etc/pacman.d/gnupg".into());
    let db = format!("{}/sync/{}.db", dbpath, repo);
    let sig = format!("{}.sig", db);
    let meta = |p: &str| match fs::metadata(p) {
        Ok(m) => format!(
            "{} bytes, modified {}",
            m.len(),
            m.modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| utc_stamp(d.as_secs()))
                .unwrap_or_default()
        ),
        Err(e) => format!("missing ({})", e),
    };
    let mut detail = format!(
        "  {}: {}\n  {}: {}\n  keyring: {}\n",
        db,
        meta(&db),
        sig,
        meta(&sig),
        gpgdir
    );
    if !Path::new(&sig).exists() {
        return SigDiagnosis {
            verdict: "no .sig next to the database although one is required".into(),
            detail,
        };
    }
    let out = Command::new("/usr/bin/gpg")
        .args([
            "--homedir",
            gpgdir.as_str(),
            "--batch",
            "--no-tty",
            "--no-autostart",
            "--lock-never",
            "--no-permission-warning",
            "--verify",
            sig.as_str(),
            db.as_str(),
        ])
        .env("LC_ALL", "C")
        .env("LANGUAGE", "C")
        .stdin(Stdio::null())
        .output();
    let text = match out {
        Ok(o) => format!(
            "{}{}",
            String::from_utf8_lossy(&o.stderr),
            String::from_utf8_lossy(&o.stdout)
        ),
        Err(e) => {
            return SigDiagnosis {
                verdict: format!("cannot run gpg to check it: {}", e),
                detail,
            };
        }
    };
    for l in text.lines() {
        let _ = writeln!(detail, "  gpg: {}", l.trim_start_matches("gpg: "));
    }
    let has = |needle: &str| text.contains(needle);
    let verdict = if has("BAD signature") {
        format!(
            "the database does not match its signature (stale .sig or a mirror out of step); remove {}* and sync again",
            db
        )
    } else if has("No public key") || has("Can't check signature") {
        "the signing key is not in the pacman keyring (pacman-key --recv-keys / the repo's keyring package)"
            .into()
    } else if has("expired") {
        "the signing key or the signature has expired (update the repo's keyring package)".into()
    } else if has("Good signature") && (has("not certified") || has("unknown")) {
        "the signature is good but the key is not trusted (pacman-key --lsign-key <KEYID>)".into()
    } else if has("Good signature") {
        "gpg on the host says the signature is GOOD: the failure comes from how libalpm reads the keyring inside the sandbox, not from the repo"
            .into()
    } else {
        "gpg could not verify it, see the log for its output".into()
    };
    SigDiagnosis { verdict, detail }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_stamp_known_dates() {
        assert_eq!(utc_stamp(0), "1970-01-01 00:00:00Z");
        assert_eq!(utc_stamp(1_700_000_000), "2023-11-14 22:13:20Z");
        // 2024-02-29 (leap day) 12:00:00
        assert_eq!(utc_stamp(1_709_208_000), "2024-02-29 12:00:00Z");
    }

    #[test]
    fn proxy_credentials_are_masked() {
        assert_eq!(
            mask_url("http://user:pw@proxy.lan:3128"),
            "http://***@proxy.lan:3128"
        );
        assert_eq!(mask_url("http://proxy.lan:3128"), "http://proxy.lan:3128");
        assert_eq!(mask_url("localhost,127.0.0.1"), "localhost,127.0.0.1");
    }

    #[test]
    fn makeflags_job_counts() {
        assert_eq!(makeflags_jobs("-j16"), Some(16));
        assert_eq!(makeflags_jobs("-O -j 8"), Some(8));
        assert_eq!(makeflags_jobs("--jobs=4 -l8"), Some(4));
        assert_eq!(makeflags_jobs("-j"), None);
        assert_eq!(makeflags_jobs(""), None);
    }

    #[test]
    fn first_line_prefers_the_named_one() {
        let banner = "\n .--.  Pacman v7.0.0 - libalpm v16.0.0\n/ _.-' .-.  .-.  .-.\n";
        assert_eq!(
            first_line(banner, Some("Pacman")),
            ".--.  Pacman v7.0.0 - libalpm v16.0.0"
        );
        assert_eq!(first_line("gcc (GCC) 15.1\nmore", None), "gcc (GCC) 15.1");
        assert_eq!(first_line("", None), "");
    }

    #[test]
    fn mountinfo_lookup_takes_the_longest_mount() {
        let text = "\
22 1 8:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw
30 22 0:25 / /tmp rw,nosuid,nodev,noexec shared:2 - tmpfs tmpfs rw
31 22 8:3 / /home rw,relatime shared:3 - btrfs /dev/sda3 rw
";
        let m = parse_mountinfo(text);
        assert_eq!(m.len(), 3);
        let t = mount_for(Path::new("/tmp/build/x"), &m).unwrap();
        assert_eq!(t.fstype, "tmpfs");
        assert!(t.opts.contains("noexec"));
        assert_eq!(mount_for(Path::new("/var/lib"), &m).unwrap().point, "/");
        assert_eq!(mount_for(Path::new("/home/a"), &m).unwrap().fstype, "btrfs");
        // "/tmpfoo" is not under "/tmp".
        assert_eq!(mount_for(Path::new("/tmpfoo"), &m).unwrap().point, "/");
    }

    #[test]
    fn builds_are_numbered_and_listed() {
        let (a, l1) = build_started("alpha");
        let (b, l2) = build_started("beta");
        assert!(b > a);
        assert!(l1.contains("alpha"));
        assert!(l2.contains("alpha") && l2.contains("beta"));
        let left = build_finished(a);
        assert!(!left.contains("alpha") && left.contains("beta"));
        build_finished(b);
    }

    #[test]
    fn snapshot_reads_without_panicking() {
        let _ = snapshot();
    }
}
