//! bwrap sandbox for untrusted PKGBUILD phases (`pkgver`/`prepare`/
//! `build`/`check`/`package`). Second layer after the static scanner:
//! no real $HOME, no /run (session bus / agents), cleared env, writes

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};

pub(crate) const BWRAP_BIN: &str = "/usr/bin/bwrap";

/// Scratch $HOME for the sandboxed build -- not the real one, so a
/// malicious `prepare()`/`build()` finds nothing worth stealing.
const SANDBOX_HOME: &str = "/tmp/aura-emerge-sandbox-home";

/// Scratch for fakeroot shim / generated makepkg.conf / public keyring.
/// Must remain visible inside the sandbox (`--tmpfs /run` and `/tmp`
/// hide those trees). Prefer `/var/tmp`; never `build_dir`.
const FAKEROOT_SHIM_ROOT: &str = "/var/tmp";

fn is_masked_inside_sandbox(p: &Path) -> bool {
    let s = p.to_string_lossy();
    for prefix in ["/run", "/tmp", "/home", "/mnt", "/media"] {
        if s == prefix || s.starts_with(&(prefix.to_string() + "/")) {
            return true;
        }
    }
    false
}

/// Scratch parent: XDG_RUNTIME_DIR only if not under a sandbox tmpfs mask.
fn shim_root() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
        let p = PathBuf::from(&xdg);
        if is_real_dir(&p) && !is_masked_inside_sandbox(&p) {
            return p;
        }
    }
    PathBuf::from(FAKEROOT_SHIM_ROOT)
}

/// Replaced by empty tmpfs after `--ro-bind / /` (before writable binds).
/// /home secrets, /run session bus+agents, /mnt+/media other disks.
const HIDDEN_DIRS: &[&str] = &["/home", "/run", "/mnt", "/media"];

/// With network on, DNS still has to resolve: `/etc/resolv.conf` is
/// usually a symlink into one of these (now hidden by `--tmpfs /run`).
const NET_RO_BINDS: &[&str] = &["/run/systemd/resolve", "/run/NetworkManager"];

/// The only environment variables the sandboxed makepkg inherits
/// (plus `LC_*`, `HOME`, `PATH` and our own `--setenv`s). Everything
/// else -- SSH_AUTH_SOCK, DBUS_SESSION_BUS_ADDRESS, *_TOKEN, ... -- is
const ENV_PASSTHROUGH: &[&str] = &[
    "LANG",
    "LANGUAGE",
    "TERM",
    "COLORTERM",
    "NO_COLOR",
    "TZ",
    "USER",
    "LOGNAME",
    "SHELL",
    "PACKAGER",
    "SOURCE_DATE_EPOCH",
];

/// Only passed when the call has network (`net: true`).
const ENV_PROXY: &[&str] = &[
    "http_proxy",
    "https_proxy",
    "ftp_proxy",
    "all_proxy",
    "no_proxy",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "FTP_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
];

/// A real directory (not a symlink to one, not missing) -- the only
/// kind `--tmpfs` can safely mount over under a read-only root.
fn is_real_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p)
        .map(|m| m.is_dir())
        .unwrap_or(false)
}

/// Config files whose *target* lives in a directory we hide.
///
/// `/etc/makepkg.conf` (and `/etc/makepkg.conf.d/*`) are often
fn exposed_targets(candidates: &[PathBuf], hidden: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for c in candidates {
        let Ok(real) = std::fs::canonicalize(c) else {
            continue;
        };
        if real == *c || out.contains(&real) {
            continue;
        }
        if hidden.iter().any(|h| real.starts_with(h)) {
            out.push(real);
        }
    }
    out
}

fn exposed_config_targets(real_home: Option<&Path>) -> Vec<PathBuf> {
    let mut hidden: Vec<PathBuf> = HIDDEN_DIRS.iter().map(PathBuf::from).collect();
    if let Some(h) = real_home {
        hidden.push(h.to_path_buf());
    }
    let mut candidates = vec![
        PathBuf::from("/etc/makepkg.conf"),
        PathBuf::from("/etc/makepkg.conf.d"),
    ];
    if let Ok(rd) = std::fs::read_dir("/etc/makepkg.conf.d") {
        candidates.extend(rd.flatten().map(|e| e.path()));
    }
    exposed_targets(&candidates, &hidden)
}

pub(crate) fn bwrap_available() -> bool {
    Path::new(BWRAP_BIN).exists()
}

/// Per-build scratch dir, for files makepkg should read but the
/// untrusted `prepare()`/`build()` shouldn't be able to rewrite (the
/// fakeroot shim, the generated makepkg.conf carrying emerge.conf's
pub(crate) fn scratch_dir(build_dir: &Path) -> PathBuf {
    fakeroot_shim_scratch_dir(build_dir)
}

struct RustEnv {
    env: Vec<(String, String)>,
    /// Real paths re-exposed read-only on top of the hidden /home.
    ro_binds: Vec<PathBuf>,
}

/// Fixes "rustup could not choose a version of cargo to run" in a
/// sandboxed `build()`: rustup's `$RUSTUP_HOME` (default
/// `$HOME/.rustup`) is empty under the fake `$HOME`, so the
/// `~/.cargo/bin` shims can't find the default toolchain. The real
/// rustup home is therefore re-exposed read-only (see `ro_binds`):
/// the build may *run* the host toolchains, never *write* there.
///
/// Read-only is what keeps a hostile PKGBUILD from planting a trojaned
/// `~/.cargo/bin/rustc` that would later run outside the sandbox -- but
/// it also means rustup cannot install anything inside it. A package
/// whose `rust-toolchain.toml` pins a channel the host doesn't have
/// (say `stable` on a nightly-default host) makes every shim attempt
/// "syncing channel updates" and die on the read-only bind:
/// `could not create temp file .../.rustup/tmp/...: Read-only file
/// system (os error 30)`, mid-`prepare()`. Pin `RUSTUP_TOOLCHAIN` to
/// the host's installed default so the shims skip all override and
/// channel resolution and go straight to the existing toolchain
/// (`RUSTUP_TOOLCHAIN` outranks `rust-toolchain.toml` and
/// `settings.toml`). A `RUSTUP_TOOLCHAIN` already set by the caller is
/// passed through untouched. CARGO_HOME needs no such pin: it already
/// points at the writable per-build scratch dir below.
fn rustup_env(build_dir: &Path) -> RustEnv {
    let mut out = RustEnv {
        env: Vec::new(),
        ro_binds: Vec::new(),
    };

    let real_home = std::env::var_os("HOME").map(PathBuf::from);
    let real_rustup_home = std::env::var("RUSTUP_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| real_home.as_ref().map(|h| h.join(".rustup")));
    if let Some(rustup_home) = real_rustup_home
        && rustup_home.is_dir()
    {
        if std::env::var_os("RUSTUP_TOOLCHAIN").is_none()
            && let Some(tc) = installed_default_toolchain(&rustup_home)
        {
            out.env.push(("RUSTUP_TOOLCHAIN".to_string(), tc));
        }
        out.env.push((
            "RUSTUP_HOME".to_string(),
            rustup_home.to_string_lossy().to_string(),
        ));
        out.ro_binds.push(rustup_home);
    }
    if let Some(h) = &real_home {
        let cargo_bin = h.join(".cargo").join("bin");
        if cargo_bin.is_dir() {
            out.ro_binds.push(cargo_bin);
        }
    }

    let cargo_home = build_dir.join(".aura-emerge-sandbox-cargo-home");
    if std::fs::create_dir_all(&cargo_home).is_ok() {
        out.env.push((
            "CARGO_HOME".to_string(),
            cargo_home.to_string_lossy().to_string(),
        ));
    }

    out
}

/// The host rustup's `default_toolchain` from `settings.toml`, but only
/// when that toolchain is actually installed (its `toolchains/` dir
/// exists). Any read/parse miss or dangling default returns `None` and
/// the caller simply doesn't pin -- rustup then behaves exactly as it
/// did before the pin existed.
fn installed_default_toolchain(rustup_home: &Path) -> Option<String> {
    let settings = std::fs::read_to_string(rustup_home.join("settings.toml")).ok()?;
    let default = settings.lines().find_map(|line| {
        let v = line.trim().strip_prefix("default_toolchain = \"")?;
        v.strip_suffix('"').map(str::to_string)
    })?;
    if rustup_home.join("toolchains").join(&default).is_dir() {
        Some(default)
    } else {
        None
    }
}

// ── per-build scratch dir ─────────────────────────────────────────────────────

/// build_dir -> its scratch dir, so the fetch/build/package
/// `sandboxed_makepkg` calls of one build reuse one dir.
static SCRATCH_DIRS: OnceLock<Mutex<HashMap<PathBuf, PathBuf>>> = OnceLock::new();

fn scratch_dirs() -> &'static Mutex<HashMap<PathBuf, PathBuf>> {
    SCRATCH_DIRS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 96 random bits as hex. If /dev/urandom is unreadable the fallback
/// is guessable -- fine, because safety doesn't rest on the name being
/// secret but on the *exclusive* `mkdir` below.
fn random_token() -> String {
    let mut buf = [0u8; 12];
    let ok = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_ok();
    if !ok {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        std::time::SystemTime::now().hash(&mut h);
        std::process::id().hash(&mut h);
        buf[..8].copy_from_slice(&h.finish().to_le_bytes());
    }
    buf.iter().map(|b| format!("{:02x}", b)).collect()
}

/// Once per build_dir: exclusive mkdir 0700 under shim_root() (random name).
fn fakeroot_shim_scratch_dir(build_dir: &Path) -> PathBuf {
    let mut map = scratch_dirs().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(dir) = map.get(build_dir) {
        return dir.clone();
    }
    let root = shim_root();
    let mut candidate = root.join(".aura-emerge-sandbox-unavailable");
    for _ in 0..8 {
        candidate = root.join(format!(".aura-emerge-sandbox-{}", random_token()));
        if std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&candidate)
            .is_ok()
        {
            map.insert(build_dir.to_path_buf(), candidate.clone());
            return candidate;
        }
    }
    // Could not create one (unwritable root?): hand back the last
    // candidate; every later write into it fails and callers degrade
    // to "no shim"/"no keyring" instead of writing somewhere unsafe.
    candidate
}

/// RAII cleanup for the scratch dir -- it lives outside `build_dir`,
/// so something has to delete it explicitly. Construct one at the top
/// of `build_with_sandbox` so every exit path cleans up.
pub(crate) struct FakerootShimGuard {
    build_dir: PathBuf,
}

impl FakerootShimGuard {
    pub(crate) fn new(build_dir: &Path) -> Self {
        let _ = fakeroot_shim_scratch_dir(build_dir);
        Self {
            build_dir: build_dir.to_path_buf(),
        }
    }
}

impl Drop for FakerootShimGuard {
    fn drop(&mut self) {
        let dir = scratch_dirs()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.build_dir);
        if let Some(dir) = dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

// ── fakeroot shim ─────────────────────────────────────────────────────────────

/// Fixes "cp: cannot preserve ownership: Invalid argument" in `package()`
/// (confirmed with strace): `package()` runs under `fakeroot`, which looks
fn fakeroot_shim_dir(build_dir: &Path, extra_dest_dirs: &[(&str, PathBuf)]) -> Option<PathBuf> {
    // Pinned: a `fakeroot` found via the caller's $PATH could be a
    // user-writable file. Only fall back to PATH if the system one is
    // missing.
    let system_fakeroot = PathBuf::from("/usr/bin/fakeroot");
    let real_fakeroot = if system_fakeroot.is_file() {
        system_fakeroot
    } else {
        std::env::var("PATH")
            .unwrap_or_default()
            .split(':')
            .map(|dir| Path::new(dir).join("fakeroot"))
            .find(|p| p.is_file())?
    };

    let shim_dir = fakeroot_shim_scratch_dir(build_dir);

    // Fresh nested mount namespace, so build_dir/extra_dest_dirs need
    // re-binding writable or package() just hits read-only. /dev needs
    // its own --dev-bind (not folded into "/"): plain --bind is nodev,

    let mut inner_binds = format!(
        "--ro-bind / / --dev-bind /dev /dev --bind {0} {0}",
        shq(build_dir)
    );
    for (_, path) in extra_dest_dirs {
        inner_binds.push_str(&format!(" --bind {0} {0}", shq(path)));
    }

    write_shim(&shim_dir, &real_fakeroot, &inner_binds)?;
    Some(shim_dir)
}

/// Writes `<shim_dir>/fakeroot`. `shim_dir` must be our own 0700 dir
/// (see `fakeroot_shim_scratch_dir`); the file is still created with
/// `O_EXCL` (never follows a symlink) and moved into place with
fn write_shim(shim_dir: &Path, real_fakeroot: &Path, inner_binds: &str) -> Option<()> {
    // --die-with-parent: this nested bwrap doesn't outlive the outer
    // makepkg if it's killed. --new-session: matches the outer
    // sandbox's own flag, cutting off TIOCSTI and other terminal-based

    let real = shq(real_fakeroot);
    let script = format!(
        "#!/bin/sh\n\
         case \"$1\" in -v|--version|-h|--help) exec {real} \"$@\" ;; esac\n\
         [ -n \"$FAKEROOTKEY\" ] && exec {real} \"$@\"\n\
         exec {bwrap} --unshare-user --die-with-parent --new-session --cap-drop ALL --uid 0 --gid 0 {binds} -- {real} \"$@\"\n",
        real = real,
        bwrap = BWRAP_BIN,
        binds = inner_binds,
    );

    let tmp = shim_dir.join(".fakeroot.new");
    let _ = std::fs::remove_file(&tmp); // unlink never follows a symlink
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o755)
        .open(&tmp)
        .ok()?;
    f.write_all(script.as_bytes()).ok()?;
    f.set_permissions(std::fs::Permissions::from_mode(0o755))
        .ok()?;
    drop(f);
    std::fs::rename(&tmp, shim_dir.join("fakeroot")).ok()
}

/// Quotes a path for the shim's shell script (our own paths, not
/// attacker input, but cheap to be safe anyway).
fn shq(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', r"'\''"))
}

// ── keyring ───────────────────────────────────────────────────────────────────

/// A copy of the PUBLIC half of the real GnuPG home, for signature
/// verification inside the sandbox.
fn sandbox_gnupg_home(build_dir: &Path) -> Option<PathBuf> {
    let dst = fakeroot_shim_scratch_dir(build_dir).join("gnupg");
    let _ = std::fs::remove_dir_all(&dst);
    std::fs::DirBuilder::new().mode(0o700).create(&dst).ok()?;
    let _ = std::fs::write(dst.join("gpg.conf"), "batch\nno-tty\nkeyid-format long\n");
    Some(dst)
}

/// Import public keys into a sandbox GNUPGHOME via keyserver.
pub(crate) fn sandbox_recv_keys(gnupg: &Path, keys: &[String], keyserver: &str) -> usize {
    if keys.is_empty() || !gnupg.is_dir() {
        return 0;
    }
    let mut ok = 0usize;
    for key in keys {
        let status = std::process::Command::new("gpg")
            .args([
                "--homedir",
                gnupg.to_str().unwrap_or(""),
                "--batch",
                "--yes",
                "--keyserver",
                keyserver,
                "--recv-keys",
                key,
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if status {
            ok += 1;
        }
    }
    ok
}

/// Best-effort: dump host public keys into the sandbox ring.
fn seed_from_host_export(real: &Path, dst: &Path) {
    if !real.is_dir() {
        return;
    }
    let export = std::process::Command::new("gpg")
        .args([
            "--homedir",
            real.to_str().unwrap_or(""),
            "--batch",
            "--export",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output();
    let Ok(out) = export else {
        return;
    };
    if out.stdout.is_empty() {
        return;
    }
    use std::io::Write;
    let mut child = match std::process::Command::new("gpg")
        .args([
            "--homedir",
            dst.to_str().unwrap_or(""),
            "--batch",
            "--yes",
            "--import",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return,
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&out.stdout);
    }
    let _ = child.wait();
}

// ── seccomp (denylist for sandboxed makepkg) ─────────────────────────────────

/// Classic BPF sock_filter word (linux/filter.h).
#[repr(C)]
#[derive(Clone, Copy)]
struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

// linux/bpf_common.h + linux/filter.h opcodes we need.
const BPF_LD: u16 = 0x00;
const BPF_JMP: u16 = 0x05;
const BPF_RET: u16 = 0x06;
const BPF_W: u16 = 0x00;
const BPF_ABS: u16 = 0x20;
const BPF_JEQ: u16 = 0x10;
const BPF_K: u16 = 0x00;
const BPF_ALU: u16 = 0x04;
const BPF_AND: u16 = 0x50;

// seccomp_data offsets / return values (linux/seccomp.h).
const SECCOMP_RET_ALLOW: u32 = 0x7fff0000;
const SECCOMP_RET_KILL_PROCESS: u32 = 0x80000000;
const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
/// What the "probe-able" syscalls answer: a plain `EPERM`, so a tool that
/// tries them (io_uring in libuv, `bpf` in a test suite) falls back
/// instead of dying of SIGSYS in the middle of a build.
const SECCOMP_RET_EPERM: u32 = SECCOMP_RET_ERRNO | (libc::EPERM as u32);
const SECCOMP_DATA_NR: u32 = 0;
const SECCOMP_DATA_ARCH: u32 = 4;
// AUDIT_ARCH_* — only the host arch is accepted; others kill.
#[cfg(target_arch = "x86_64")]
const SECCOMP_AUDIT_ARCH: u32 = 0xc000_003e; // AUDIT_ARCH_X86_64
#[cfg(target_arch = "aarch64")]
const SECCOMP_AUDIT_ARCH: u32 = 0xc000_00b7; // AUDIT_ARCH_AARCH64
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
const SECCOMP_AUDIT_ARCH: u32 = 0;

/// Syscalls a PKGBUILD build has no legitimate reason to call. Denylist
/// (default ALLOW) so normal compilers/linkers keep working; expand as
/// needed. Numbers from the host arch's syscall table.
///
/// Per-arch arrays (no `#[cfg]` inside the slice — that needs
/// `stmt_expr_attributes`, which is still unstable).
///
/// Do NOT denylist `mount` / `umount2` / `pivot_root`: `package()` runs
/// under a nested bwrap (fakeroot shim, uid 0) that needs those syscalls
/// to set up its mounts. Blocking them kills makepkg with SIGSYS
/// (exit 159) right after "Entering fakeroot environment".
#[cfg(target_arch = "x86_64")]
fn denied_syscalls() -> &'static [u32] {
    &[
        libc::SYS_ptrace as u32,
        libc::SYS_process_vm_readv as u32,
        libc::SYS_process_vm_writev as u32,
        libc::SYS_kexec_load as u32,
        libc::SYS_kexec_file_load as u32,
        libc::SYS_init_module as u32,
        libc::SYS_finit_module as u32,
        libc::SYS_delete_module as u32,
        libc::SYS_reboot as u32,
        libc::SYS_swapon as u32,
        libc::SYS_swapoff as u32,
        libc::SYS_open_by_handle_at as u32,
        libc::SYS_name_to_handle_at as u32,
        libc::SYS_iopl as u32,
        libc::SYS_ioperm as u32,
        libc::SYS_acct as u32,
        libc::SYS_settimeofday as u32,
        libc::SYS_clock_settime as u32,
        // pidfd_getfd copies a file descriptor out of another process
        // under ptrace's access rules: denied together with ptrace.
        libc::SYS_pidfd_getfd as u32,
    ]
}

#[cfg(target_arch = "aarch64")]
fn denied_syscalls() -> &'static [u32] {
    &[
        libc::SYS_ptrace as u32,
        libc::SYS_process_vm_readv as u32,
        libc::SYS_process_vm_writev as u32,
        libc::SYS_kexec_load as u32,
        libc::SYS_init_module as u32,
        libc::SYS_finit_module as u32,
        libc::SYS_delete_module as u32,
        libc::SYS_reboot as u32,
        libc::SYS_swapon as u32,
        libc::SYS_swapoff as u32,
        libc::SYS_open_by_handle_at as u32,
        libc::SYS_name_to_handle_at as u32,
        libc::SYS_acct as u32,
        libc::SYS_settimeofday as u32,
        libc::SYS_clock_settime as u32,
        libc::SYS_pidfd_getfd as u32,
    ]
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn denied_syscalls() -> &'static [u32] {
    &[]
}

/// Denied with `EPERM` rather than SIGSYS: kernel attack surface that a
/// build does not need, but that tools probe for and handle failing.
///
/// * `bpf`, `perf_event_open`, `userfaultfd`: unprivileged use is the
///   classic route to kernel bugs.
/// * `io_uring_*`: a large and often exploited interface; libuv and
///   liburing users fall back to plain syscalls when it fails.
/// * `keyctl`, `add_key`, `request_key`: the kernel keyring is shared
///   across the sandbox boundary (session keyrings), nothing to build.
/// * `syslog`: reading the kernel log.
///
/// `mount`, `umount2` and `pivot_root` stay allowed (see above): without
/// capabilities they fail in the sandbox itself, and the nested bwrap of
/// the fakeroot shim needs them inside its own user namespace.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn errno_syscalls() -> &'static [u32] {
    &[
        libc::SYS_bpf as u32,
        libc::SYS_perf_event_open as u32,
        libc::SYS_userfaultfd as u32,
        libc::SYS_io_uring_setup as u32,
        libc::SYS_io_uring_enter as u32,
        libc::SYS_io_uring_register as u32,
        libc::SYS_keyctl as u32,
        libc::SYS_add_key as u32,
        libc::SYS_request_key as u32,
        libc::SYS_syslog as u32,
    ]
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn errno_syscalls() -> &'static [u32] {
    &[]
}

fn bpf(code: u16, jt: u8, jf: u8, k: u32) -> SockFilter {
    SockFilter { code, jt, jf, k }
}

/// Berkeley Packet Filter program for bwrap `--seccomp FD`:
/// validate arch  kill denied syscalls  EPERM for the probe-able ones
/// ALLOW everything else.
fn seccomp_program(denied: &[u32], eperm: &[u32]) -> Vec<SockFilter> {
    let mut f: Vec<SockFilter> = Vec::with_capacity(denied.len() * 2 + eperm.len() * 2 + 6);
    // A = arch
    f.push(bpf(BPF_LD | BPF_W | BPF_ABS, 0, 0, SECCOMP_DATA_ARCH));
    // if arch != host  kill
    f.push(bpf(BPF_JMP | BPF_JEQ | BPF_K, 1, 0, SECCOMP_AUDIT_ARCH));
    f.push(bpf(BPF_RET | BPF_K, 0, 0, SECCOMP_RET_KILL_PROCESS));
    // A = nr
    f.push(bpf(BPF_LD | BPF_W | BPF_ABS, 0, 0, SECCOMP_DATA_NR));
    // mask out X32 high bit on x86_64 (nr & ~0x40000000) — keep simple: just compare
    #[cfg(target_arch = "x86_64")]
    {
        f.push(bpf(BPF_ALU | BPF_AND | BPF_K, 0, 0, !0x4000_0000u32));
    }
    for &nr in denied {
        // if A == nr  kill (jt=0 jumps over the kill when not equal? JEQ jt jf:
        // true  jt, false  jf. We want equal  kill.
        f.push(bpf(BPF_JMP | BPF_JEQ | BPF_K, 0, 1, nr));
        f.push(bpf(BPF_RET | BPF_K, 0, 0, SECCOMP_RET_KILL_PROCESS));
    }
    for &nr in eperm {
        f.push(bpf(BPF_JMP | BPF_JEQ | BPF_K, 0, 1, nr));
        f.push(bpf(BPF_RET | BPF_K, 0, 0, SECCOMP_RET_EPERM));
    }
    f.push(bpf(BPF_RET | BPF_K, 0, 0, SECCOMP_RET_ALLOW));
    f
}

fn seccomp_filter_bytes() -> Vec<u8> {
    let f = seccomp_program(denied_syscalls(), errno_syscalls());
    let mut bytes = Vec::with_capacity(f.len() * 8);
    for ins in f {
        bytes.extend_from_slice(&ins.code.to_ne_bytes());
        bytes.push(ins.jt);
        bytes.push(ins.jf);
        bytes.extend_from_slice(&ins.k.to_ne_bytes());
    }
    bytes
}

/// Writes the filter to a pipe and returns the read end with CLOEXEC
/// cleared so bwrap inherits it via `--seccomp <fd>`. The OwnedFd must
/// stay alive until after `Command::spawn`/`status`.
fn seccomp_fd() -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::{FromRawFd, OwnedFd};
    let mut fds = [0i32; 2];
    // SAFETY: pipe2 with a 2-int buffer is well-defined.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return None;
    }
    let (r_raw, w_raw) = (fds[0], fds[1]);
    let prog = seccomp_filter_bytes();
    // SAFETY: just-created pipe ends; write then close writer.
    let n = unsafe { libc::write(w_raw, prog.as_ptr().cast::<libc::c_void>(), prog.len()) };
    unsafe { libc::close(w_raw) };
    if n < 0 || n as usize != prog.len() {
        unsafe { libc::close(r_raw) };
        return None;
    }
    // bwrap needs the fd open without CLOEXEC so it survives exec.
    if unsafe { libc::fcntl(r_raw, libc::F_SETFD, 0) } != 0 {
        unsafe { libc::close(r_raw) };
        return None;
    }
    // SAFETY: r_raw is open and unique.
    Some(unsafe { OwnedFd::from_raw_fd(r_raw) })
}

// ── the sandbox itself ────────────────────────────────────────────────────────

/// Builds the `bwrap ... -- makepkg ...` command running the build-time
/// PKGBUILD functions in an isolated namespace.
///
/// The returned `Command` may hold a seccomp pipe fd (via
/// `keepalive`); drop it only after the child has been spawned.
pub(crate) fn sandboxed_makepkg(
    makepkg_bin: &str,
    build_dir: &Path,
    caller_args: &[&str],
    real_gnupg_home: Option<&Path>,
    extra_dest_dirs: &[(&str, PathBuf)],
    extra_pgp_keys: &[String],
    net: bool,
) -> Command {
    let build_dir_s = build_dir.to_string_lossy().to_string();
    let fake_home = PathBuf::from(SANDBOX_HOME);
    let fake_home_s = fake_home.to_string_lossy().to_string();
    let real_home = std::env::var_os("HOME").map(PathBuf::from);

    let mut cmd = Command::new(BWRAP_BIN);
    cmd.args(["--die-with-parent", "--new-session", "--unshare-all"]);
    if net {
        cmd.arg("--share-net");
    }
    // Untrusted PKGBUILD code has no business holding any capability, so
    // strip them all. Nothing is added back, not even for `net: false`:
    // a kept capability makes the nested `bwrap` that the fakeroot shim
    // starts fail ("Unexpected capabilities but not setuid"). bwrap brings
    // up `lo` in a new network namespace by itself.
    cmd.args(["--cap-drop", "ALL"]);
    // Seccomp denylist (ptrace, kexec, module load, mount, …). Best-effort:
    // if the pipe cannot be built the sandbox still runs without it.
    if let Some(fd) = seccomp_fd() {
        use std::os::fd::AsRawFd;
        let raw = fd.as_raw_fd();
        cmd.args(["--seccomp", &raw.to_string()]);
        // Keep the read end open until the child is spawned. Leaking is
        // intentional: Command does not own extra fds, and a short-lived
        // parent process reclaiming the fd after spawn is enough.
        std::mem::forget(fd);
    }
    // Start from an empty environment; the allowlist is set further
    // down. Must come before every --setenv (bwrap applies in order).
    cmd.arg("--clearenv");
    // Whole real fs, read-only: build() needs to see /usr, makepkg.conf,
    // toolchains, etc., just can't touch any of it.
    cmd.args(["--ro-bind", "/", "/"]);
    // Everything below MUST stay after this ro-bind (bwrap applies bind
    // rules in order; an earlier rule under "/" gets clobbered by it).
    // Bit us before: --proc/--dev too early -> host's real read-only

    cmd.args(["--proc", "/proc"]);
    cmd.args(["--dev", "/dev"]);
    cmd.args(["--tmpfs", "/tmp"]);

    // Hide the real home, session runtime dir and other mounts. This
    // is what makes the "can't see the real $HOME" promise true --
    // `--ro-bind / /` alone leaves /home/<user>/.ssh readable and only

    for dir in HIDDEN_DIRS {
        if is_real_dir(Path::new(dir)) {
            cmd.args(["--tmpfs", dir]);
        }
    }
    if let Some(h) = &real_home {
        // $HOME outside /home (/var/home, /data/me, ...).
        if h.is_absolute() && h != Path::new("/") && !h.starts_with("/home") && is_real_dir(h) {
            let s = h.to_string_lossy().to_string();
            cmd.args(["--tmpfs", &s]);
        }
    }
    if net {
        for p in NET_RO_BINDS {
            cmd.args(["--ro-bind-try", p, p]);
        }
    }

    // makepkg.conf symlinked into a hidden dir: bring just that file
    // back, read-only (see exposed_targets).
    for p in exposed_config_targets(real_home.as_deref()) {
        let s = p.to_string_lossy().to_string();
        cmd.args(["--ro-bind", &s, &s]);
    }

    // The one writable exception: the build's own directory.
    cmd.args(["--bind", &build_dir_s, &build_dir_s]);
    // ...with its .install scripts frozen (see doc comment).
    if let Ok(rd) = std::fs::read_dir(build_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            let is_install = p.extension().and_then(|e| e.to_str()) == Some("install");
            let is_file = entry.file_type().map(|t| t.is_file()).unwrap_or(false);
            if is_install && is_file {
                let s = p.to_string_lossy().to_string();
                cmd.args(["--ro-bind", &s, &s]);
            }
        }
    }
    // ...and the PKGBUILD frozen too, so a build step cannot rewrite what
    // was scanned. Not with pkgver(): makepkg rewrites pkgver= in place.
    let pkgbuild = build_dir.join("PKGBUILD");
    if pkgbuild.is_file() && !pkgbuild_has_pkgver_fn(&pkgbuild) {
        let s = pkgbuild.to_string_lossy().to_string();
        cmd.args(["--ro-bind", &s, &s]);
    }
    // Any configured PKGDEST/SRCDEST/SRCPKGDEST/BUILDDIR outside
    // build_dir gets its own writable bind + env var (best-effort
    // created first, since it may not exist yet).
    for (var, path) in extra_dest_dirs {
        let _ = std::fs::create_dir_all(path);
        let path_s = path.to_string_lossy().to_string();
        cmd.args(["--bind", &path_s, &path_s]);
        cmd.args(["--setenv", *var, &path_s]);
    }
    // Isolated, empty $HOME -- overrides what the "/" ro-bind exposes here.
    cmd.args(["--tmpfs", &fake_home_s]);
    cmd.args(["--setenv", "HOME", &fake_home_s]);

    // ccache / sccache, when the user turned them on: a persistent cache
    // per source (aur, abs, local), see ccache.rs.
    let cache = crate::ccache::compiler_cache(build_dir);
    for p in &cache.rw_binds {
        let s = p.to_string_lossy().to_string();
        cmd.args(["--bind", &s, &s]);
    }
    for (k, v) in &cache.env {
        cmd.args(["--setenv", k, v]);
    }

    // Environment allowlist (see ENV_PASSTHROUGH).
    for key in ENV_PASSTHROUGH {
        if let Some(v) = std::env::var_os(key).and_then(|v| v.into_string().ok()) {
            cmd.args(["--setenv", key, &v]);
        }
    }
    for (k, v) in std::env::vars_os() {
        if let (Some(k), Some(v)) = (k.to_str(), v.to_str())
            && k.starts_with("LC_")
        {
            cmd.args(["--setenv", k, v]);
        }
    }
    if net {
        for key in ENV_PROXY {
            if let Some(v) = std::env::var_os(key).and_then(|v| v.into_string().ok()) {
                cmd.args(["--setenv", key, &v]);
            }
        }
    }

    // Isolated public keyring: fresh GNUPGHOME, seed from host export,
    // then recv any explicit keys (validpgpkeys / log-cited). Bound
    // read-only so the build cannot plant keys or touch the real home.
    if let Some(gnupg) = sandbox_gnupg_home(build_dir) {
        if let Some(real) = real_gnupg_home {
            seed_from_host_export(real, &gnupg);
        }
        if !extra_pgp_keys.is_empty() {
            let _ = sandbox_recv_keys(&gnupg, extra_pgp_keys, "keyserver.ubuntu.com");
        }
        let dest = fake_home.join(".gnupg");
        let dest_s = dest.to_string_lossy().to_string();
        let src_s = gnupg.to_string_lossy().to_string();
        cmd.args(["--ro-bind", &src_s, &dest_s]);
    }

    // rustup: see rustup_env's doc comment.
    let rust = rustup_env(build_dir);
    for p in &rust.ro_binds {
        let s = p.to_string_lossy().to_string();
        cmd.args(["--ro-bind", &s, &s]);
    }
    for (k, v) in &rust.env {
        cmd.args(["--setenv", k, v]);
    }

    // PATH (explicit now that the environment is cleared), with the
    // fakeroot shim in front: see fakeroot_shim_dir's doc comment.
    let host_path =
        std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".to_string());
    let sandboxed_path = match fakeroot_shim_dir(build_dir, extra_dest_dirs) {
        Some(shim_dir) => format!("{}:{}", shim_dir.display(), host_path),
        None => host_path,
    };
    cmd.args(["--setenv", "PATH", &sandboxed_path]);
    // fakeroot tries a real chown() and only ignores EPERM. In the nested
    // user namespace an unmapped uid/gid gives EINVAL instead, which broke
    // `install -o/-g`, `mv`, `cp -a` in package(). Fake it only.
    cmd.args(["--setenv", "FAKEROOTDONTTRYCHOWN", "1"]);

    cmd.args(["--chdir", &build_dir_s]);
    cmd.arg("--");
    cmd.arg(makepkg_bin);
    cmd.args(caller_args);
    cmd
}

/// True if the PKGBUILD defines `pkgver()` (makepkg then edits the file).
/// Unreadable file counts as yes: stay writable rather than break a build.
fn pkgbuild_has_pkgver_fn(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return true;
    };
    text.lines().any(|l| {
        let l = l.trim_start();
        let l = l.strip_prefix("function").map_or(l, str::trim_start);
        l.strip_prefix("pkgver")
            .is_some_and(|r| r.trim_start().starts_with('('))
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn pkgver_fn_is_found_in_both_spellings() {
        let d = std::env::temp_dir().join(format!("ae-pkgver-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("PKGBUILD");
        for (body, want) in [
            ("pkgname=a\npkgver=1\n", false),
            ("pkgname=a\npkgver() {\n  echo 1\n}\n", true),
            ("function pkgver ( ) {\n  echo 1\n}\n", true),
            ("# pkgver() later\npkgver=2\n", false),
        ] {
            std::fs::write(&f, body).unwrap();
            assert_eq!(super::pkgbuild_has_pkgver_fn(&f), want, "{body}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn temp(name: &str) -> PathBuf {
        let p =
            std::env::temp_dir().join(format!("ae-sandbox-test-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn scratch_dir_is_private_random_cached_and_cleaned() {
        let a = Path::new("/nonexistent/ae-build-a");
        let b = Path::new("/nonexistent/ae-build-b");
        let da = fakeroot_shim_scratch_dir(a);
        assert_eq!(da, fakeroot_shim_scratch_dir(a));
        let db = fakeroot_shim_scratch_dir(b);
        assert_ne!(da, db);
        assert_eq!(std::fs::metadata(&da).unwrap().mode() & 0o777, 0o700);
        drop(FakerootShimGuard::new(a));
        drop(FakerootShimGuard::new(b));
        assert!(!da.exists() && !db.exists());
    }

    #[test]
    fn rustup_pin_only_fires_for_an_installed_default() {
        let home = temp("rustup-pin");
        let toolchains = home.join("toolchains");
        // No settings.toml at all -> no pin.
        assert_eq!(installed_default_toolchain(&home), None);
        // Default declared but its toolchain dir missing -> no pin
        // (rustup would try to install it either way; don't pretend).
        std::fs::write(
            home.join("settings.toml"),
            "default_toolchain = \"stable-x86_64-unknown-linux-gnu\"\nprofile = \"default\"\nversion = \"12\"\n",
        )
        .unwrap();
        assert_eq!(installed_default_toolchain(&home), None);
        // Installed default -> pinned by exact name.
        std::fs::create_dir_all(toolchains.join("stable-x86_64-unknown-linux-gnu")).unwrap();
        assert_eq!(
            installed_default_toolchain(&home).as_deref(),
            Some("stable-x86_64-unknown-linux-gnu")
        );
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn shim_skips_bwrap_for_version_probe_and_when_already_in_fakeroot() {
        let dir = temp("shim");
        let real = dir.join("real-fakeroot");
        std::fs::write(&real, "#!/bin/sh\necho REAL \"$@\"\n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        write_shim(&dir, &real, "--ro-bind / /").unwrap();
        let shim = dir.join("fakeroot");

        // `fakeroot -v` (makepkg's .PKGINFO stamp): must not touch bwrap.
        let out = Command::new(&shim)
            .arg("-v")
            .env_remove("FAKEROOTKEY")
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "REAL -v\n");

        // Already inside a fakeroot: pass straight through.
        let out = Command::new(&shim)
            .args(["--", "true"])
            .env("FAKEROOTKEY", "123")
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "REAL -- true\n");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn shim_write_does_not_follow_a_planted_symlink() {
        let dir = temp("symlink");
        let victim = dir.join("victim");
        std::fs::write(&victim, "precious").unwrap();
        std::os::unix::fs::symlink(&victim, dir.join(".fakeroot.new")).unwrap();
        std::os::unix::fs::symlink(&victim, dir.join("fakeroot")).unwrap();
        write_shim(&dir, Path::new("/usr/bin/fakeroot"), "--ro-bind / /").unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "precious");
        assert!(
            std::fs::read_to_string(dir.join("fakeroot"))
                .unwrap()
                .starts_with("#!/bin/sh")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Runs a classic-BPF seccomp program for one `(arch, nr)`, enough of
    /// the instruction set for what `seccomp_program` emits.
    fn run_filter(prog: &[SockFilter], arch: u32, nr: u32) -> u32 {
        let (mut a, mut pc) = (0u32, 0usize);
        loop {
            let i = prog[pc];
            pc += 1;
            match i.code {
                c if c == BPF_LD | BPF_W | BPF_ABS => {
                    a = match i.k {
                        SECCOMP_DATA_NR => nr,
                        SECCOMP_DATA_ARCH => arch,
                        k => panic!("unexpected load at {k}"),
                    };
                }
                c if c == BPF_ALU | BPF_AND | BPF_K => a &= i.k,
                c if c == BPF_JMP | BPF_JEQ | BPF_K => {
                    let step = if a == i.k { i.jt } else { i.jf };
                    pc += step as usize;
                }
                c if c == BPF_RET | BPF_K => return i.k,
                c => panic!("unexpected opcode {c:#x}"),
            }
        }
    }

    #[test]
    fn filter_kills_denies_with_eperm_and_allows_the_rest() {
        let prog = seccomp_program(denied_syscalls(), errno_syscalls());
        let run = |nr: i64| run_filter(&prog, SECCOMP_AUDIT_ARCH, nr as u32);
        // Ordinary build syscalls pass.
        for nr in [
            libc::SYS_read,
            libc::SYS_openat,
            libc::SYS_execve,
            libc::SYS_clone,
        ] {
            assert_eq!(run(nr), SECCOMP_RET_ALLOW, "syscall {nr}");
        }
        // The nested bwrap of the fakeroot shim still has what it needs.
        for nr in [libc::SYS_mount, libc::SYS_umount2, libc::SYS_pivot_root] {
            assert_eq!(run(nr), SECCOMP_RET_ALLOW, "syscall {nr}");
        }
        // Never legitimate: the process dies.
        for nr in [
            libc::SYS_ptrace,
            libc::SYS_pidfd_getfd,
            libc::SYS_init_module,
        ] {
            assert_eq!(run(nr), SECCOMP_RET_KILL_PROCESS, "syscall {nr}");
        }
        // Probe-able: a plain EPERM.
        for nr in [
            libc::SYS_bpf,
            libc::SYS_io_uring_setup,
            libc::SYS_io_uring_enter,
            libc::SYS_io_uring_register,
            libc::SYS_perf_event_open,
            libc::SYS_userfaultfd,
            libc::SYS_keyctl,
            libc::SYS_add_key,
            libc::SYS_request_key,
            libc::SYS_syslog,
        ] {
            assert_eq!(
                run(nr),
                SECCOMP_RET_ERRNO | libc::EPERM as u32,
                "syscall {nr}"
            );
        }
        // Another ABI than the host's is killed outright.
        assert_eq!(
            run_filter(
                &prog,
                SECCOMP_AUDIT_ARCH ^ 0x4000_0000,
                libc::SYS_read as u32
            ),
            SECCOMP_RET_KILL_PROCESS
        );
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn the_x32_bit_does_not_get_a_denied_call_through() {
        let prog = seccomp_program(denied_syscalls(), errno_syscalls());
        let x32 = 0x4000_0000u32;
        assert_eq!(
            run_filter(&prog, SECCOMP_AUDIT_ARCH, x32 | libc::SYS_bpf as u32),
            SECCOMP_RET_EPERM
        );
        assert_eq!(
            run_filter(&prog, SECCOMP_AUDIT_ARCH, x32 | libc::SYS_ptrace as u32),
            SECCOMP_RET_KILL_PROCESS
        );
    }

    #[test]
    fn a_denied_syscall_is_in_one_list_only() {
        for nr in errno_syscalls() {
            assert!(!denied_syscalls().contains(nr), "syscall {nr} is in both");
        }
    }

    #[test]
    fn net_off_build_has_only_loopback_and_nested_bwrap_works() {
        // Needs bwrap with user namespaces, fakeroot and ip; skipped where
        // the machine cannot run them.
        let tools = [BWRAP_BIN, "/usr/bin/fakeroot", "/usr/bin/ip"];
        if !tools.iter().all(|t| Path::new(t).exists()) {
            return;
        }
        let probe = Command::new(BWRAP_BIN)
            .args(["--unshare-all", "--ro-bind", "/", "/", "true"])
            .status();
        if !matches!(probe, Ok(s) if s.success()) {
            return;
        }
        let dir = temp("nonet");
        // `fakeroot -- true` goes through the shim, i.e. a nested bwrap.
        let script = "fakeroot -- true || exit 3; ip -o addr show | awk '{print $2, $4}'";
        let out = sandboxed_makepkg("/bin/sh", &dir, &["-c", script], None, &[], &[], false)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(
            out.status.success(),
            "status {:?}, stdout {:?}, stderr {:?}",
            out.status.code(),
            text,
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            text.contains("lo 127.0.0.1/8"),
            "loopback is not up: {text:?}"
        );
        assert!(
            text.lines().all(|l| l.starts_with("lo ")),
            "an interface besides lo: {text:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_real_dir_rejects_missing_and_symlinks() {
        let d = temp("realdir");
        std::os::unix::fs::symlink(&d, d.join("link")).unwrap();
        assert!(is_real_dir(&d));
        assert!(!is_real_dir(&d.join("nope")));
        assert!(!is_real_dir(&d.join("link")));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn config_symlinked_into_hidden_dir_is_reexposed() {
        let root = temp("cfglink");
        let home = root.join("home");
        std::fs::create_dir_all(home.join("dots")).unwrap();
        std::fs::create_dir_all(root.join("etc")).unwrap();
        std::fs::write(home.join("dots/makepkg.conf"), "PKGEXT='.pkg.tar.zst'").unwrap();
        std::fs::write(root.join("etc/plain.conf"), "x").unwrap();
        std::os::unix::fs::symlink(
            home.join("dots/makepkg.conf"),
            root.join("etc/makepkg.conf"),
        )
        .unwrap();
        let real_home = std::fs::canonicalize(&home).unwrap();
        let cands = vec![
            root.join("etc/makepkg.conf"),
            root.join("etc/plain.conf"),
            root.join("etc/missing.conf"),
        ];
        let got = exposed_targets(&cands, &[real_home.clone()]);
        assert_eq!(got, vec![real_home.join("dots/makepkg.conf")]);
        assert!(exposed_targets(&cands, &[PathBuf::from("/nonexistent-hidden")]).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn sandbox_gnupg_home_is_empty_ring() {
        let bd = Path::new("/nonexistent/ae-build-gnupg");
        let copy = sandbox_gnupg_home(bd).unwrap();
        assert!(copy.is_dir());
        assert!(copy.join("gpg.conf").is_file());
        assert!(!copy.join("private-keys-v1.d").exists());
        drop(FakerootShimGuard::new(bd));
    }
}
