//! Helper-side libalpm: package db writes, runs as root.
//! No `crate::` imports: std, alpm, alpm-utils and siblings only.
//! Alpm is !Send and caches the db, so a fresh handle per request.
//!
//! Hooks: libalpm runs every `*.hook` under the configured HookDirs during
//! `trans_commit` (system dirs from pacman.conf + `/etc/portage/hooks`).
//! Event lines on the wire:
//!   `pkg start|done <name>`
//!   `hook start|done pre|post`
//!   `hook run <pos>/<total> <name> [<desc…>]`
//!   `hook fail <hook|script> <name> <msg>` + `hook out <line>` (a hook or
//!   install script failed, with its captured output) and `hook warn <text>`
//!   (libalpm warning). Output of scripts that succeed is never sent.

use std::fs;
use std::io::{self};
use std::path::PathBuf;
use std::sync::mpsc;

use alpm::{Alpm, PackageReason, PrepareData, SigLevel, TransFlag};
use alpm_utils::alpm_with_conf;
use alpm_utils::config::Config;

use super::stage::Stage;
use super::validate::{self, FileOpts, RemoveMode};

/// HookDirs that must always be registered. `pacman-conf` / the
/// `pacmanconf` crate often expand a commented-out `HookDir` in
/// `/etc/pacman.conf` to only `/etc/pacman.d/hooks/` (or nothing) and
/// **omit** `/usr/share/libalpm/hooks/`, where package-provided hooks
/// live (`60-depmod.hook`, `90-dracut-install.hook`, `70-dkms-*.hook`, …).
/// Empty / wrong hookdirs ⇒ silent installs and a broken boot after a
/// kernel upgrade. Missing directories are fine: libalpm skips them.
const REQUIRED_HOOK_DIRS: &[&str] = &[
    "/usr/share/libalpm/hooks/",
    "/etc/pacman.d/hooks/",
    "/etc/portage/hooks/",
];

fn fail(msg: impl Into<String>) -> io::Error {
    io::Error::other(msg.into())
}

/// libalpm ERROR log lines of the current handle. The commit error is
/// often just "unexpected error"; the real reason only goes to the log
/// (we used to drop it).
static LOG_ERRS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn capture_log(alpm: &Alpm) {
    if let Ok(mut g) = LOG_ERRS.lock() {
        g.clear();
    }
    alpm.set_log_cb((), |level, msg, _| {
        if !level.contains(alpm::LogLevel::ERROR) {
            return;
        }
        capture_error(msg);
    });
}

/// Remembers one libalpm ERROR line for `log_suffix`.
fn capture_error(msg: &str) {
    let m = msg.trim().to_string();
    if let Ok(mut g) = LOG_ERRS.lock()
        && !m.is_empty()
        && g.len() < 16
        && !g.contains(&m)
    {
        g.push(m);
    }
}

/// Installed packages the user approved for removal *inside* the next
/// transaction, to resolve a conflict with an incoming package. They are
/// used only when libalpm itself reports that very conflict, so this
/// cannot remove anything the transaction does not already collide with.
/// Single use: dropped when the request ends (`ApprovalScope`).
static APPROVED_REMOVALS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// `repo/name` of the packages the user agreed to have *replace* an
/// installed one (`replaces=`). A replacement needs both halves: the
/// installed package in `APPROVED_REMOVALS` and the exact replacer here,
/// so the repo the user was shown is the repo that gets installed.
static APPROVED_REPLACERS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Replaces the approved sets. A bare name is an installed package that
/// may be removed; a `repo/name` atom is a replacer that may be installed
/// in place of an approved one.
pub(crate) fn approve_removals(names: &[String]) {
    let (Ok(mut rm), Ok(mut rep)) = (APPROVED_REMOVALS.lock(), APPROVED_REPLACERS.lock()) else {
        return;
    };
    rm.clear();
    rep.clear();
    for n in names {
        if n.is_empty() {
            continue;
        }
        let (list, item) = if n.contains('/') {
            (&mut *rep, n.as_str())
        } else {
            (&mut *rm, n.as_str())
        };
        if !list.iter().any(|x| x == item) {
            list.push(item.to_string());
        }
    }
}

fn approved_replacers() -> std::collections::HashSet<String> {
    APPROVED_REPLACERS
        .lock()
        .map(|g| g.iter().cloned().collect())
        .unwrap_or_default()
}

fn approved_removals() -> std::collections::HashSet<String> {
    APPROVED_REMOVALS
        .lock()
        .map(|g| g.iter().cloned().collect())
        .unwrap_or_default()
}

/// Forgets the approvals when a request ends, whatever its outcome.
struct ApprovalScope;

impl Drop for ApprovalScope {
    fn drop(&mut self) {
        if let Ok(mut g) = APPROVED_REMOVALS.lock() {
            g.clear();
        }
        if let Ok(mut g) = APPROVED_REPLACERS.lock() {
            g.clear();
        }
    }
}

/// What the running hook / install script printed, so that the output
/// stays hidden unless it fails (then the front end shows it). Shared by
/// the event and the log callback of one handle.
#[derive(Default)]
struct ScriptCtx {
    /// `hook` or `script`, and the hook / package name.
    kind: &'static str,
    name: String,
    /// Last lines of output of the current hook / script.
    out: Vec<String>,
    /// Warnings already sent (each one once).
    warned: Vec<String>,
}

type SharedCtx = std::sync::Arc<std::sync::Mutex<ScriptCtx>>;

/// Output lines kept per hook / script, and bytes per wire line.
const CTX_LINES: usize = 40;
const WIRE_TEXT_MAX: usize = 300;

/// Printable ASCII only, so script output can neither break the line
/// protocol nor carry terminal escapes to the front end.
fn wire_text(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '?'
            }
        })
        .take(WIRE_TEXT_MAX)
        .collect();
    out = out.trim_end().to_string();
    out
}

fn ctx_begin(ctx: &SharedCtx, kind: &'static str, name: &str) {
    if let Ok(mut c) = ctx.lock() {
        c.kind = kind;
        c.name = wire_text(name).replace(' ', "_");
        c.out.clear();
    }
}

fn ctx_push_line(ctx: &SharedCtx, line: &str) {
    let l = line.trim_end();
    if l.is_empty() {
        return;
    }
    if let Ok(mut c) = ctx.lock() {
        if c.out.len() >= CTX_LINES {
            c.out.remove(0);
        }
        c.out.push(wire_text(l));
    }
}

/// A libalpm ERROR that means the script it just ran did not succeed.
fn is_script_failure(msg: &str) -> bool {
    let m = msg.to_lowercase();
    m.contains("command failed to execute correctly")
        || m.contains("command terminated by signal")
        || m.contains("call to execv failed")
        || m.contains("could not execute")
}

/// `hook fail <hook|script> <name> <message>` plus the captured output
/// as `hook out <line>` lines.
fn send_script_failure(tx: &mpsc::Sender<String>, ctx: &SharedCtx, msg: &str) {
    let (kind, name, out) = match ctx.lock() {
        Ok(mut c) => {
            let kind = if c.kind.is_empty() { "hook" } else { c.kind };
            let name = if c.name.is_empty() {
                "?".to_string()
            } else {
                c.name.clone()
            };
            (kind, name, std::mem::take(&mut c.out))
        }
        Err(_) => ("hook", "?".to_string(), Vec::new()),
    };
    let _ = tx.send(format!("hook fail {} {} {}", kind, name, wire_text(msg)));
    for l in out {
        let _ = tx.send(format!("hook out {}", l));
    }
}

/// libalpm WARNING lines, each sent once. The `.pacnew` / `.pacsave`
/// notices are skipped: those have their own `conf` event.
fn send_warning(tx: &mpsc::Sender<String>, ctx: &SharedCtx, msg: &str) {
    let m = wire_text(msg);
    if m.is_empty() || m.contains(" installed as ") || m.contains(" saved as ") {
        return;
    }
    if let Ok(mut c) = ctx.lock() {
        if c.warned.len() >= 24 || c.warned.contains(&m) {
            return;
        }
        c.warned.push(m.clone());
    }
    let _ = tx.send(format!("hook warn {}", m));
}

/// ` (line; line)` with the captured log errors, or "".
fn log_suffix() -> String {
    match LOG_ERRS.lock() {
        Ok(g) if !g.is_empty() => format!(" ({})", g.join("; ")),
        _ => String::new(),
    }
}

/// Failed for lack of a trusted key ("required key missing
/// from keyring" / "signature ... is unknown trust").
fn key_problem(e: &io::Error) -> bool {
    let s = e.to_string().to_lowercase();
    s.contains("key missing")
        || s.contains("unknown trust")
        || (s.contains("key") && s.contains("is unknown"))
        // A db/package signed with a key that is expired, revoked or only
        // marginally trusted: a refreshed packaged keyring often fixes it.
        || (s.contains("signature")
            && (s.contains("is invalid")
                || s.contains("marginal trust")
                || s.contains("is expired")
                || s.contains("is revoked")))
}

/// Populate every packaged keyring (see `keyring.rs`).
fn populate_keyrings() -> bool {
    match super::keyring::populate_all(&mut |m| eprintln!(">>> {}", m)) {
        Ok(()) => true,
        Err(e) => {
            eprintln!(">>> Keyring: {}", e);
            false
        }
    }
}

/// Run `run`; on a missing-key failure populate the keyrings and run it
/// once more. Other errors pass through untouched.
pub(crate) fn retry_after_keyring<F>(mut run: F) -> io::Result<()>
where
    F: FnMut() -> io::Result<()>,
{
    let e = match run() {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    if !key_problem(&e) || !populate_keyrings() {
        return Err(e);
    }
    run().map_err(|e2| {
        if key_problem(&e2) {
            fail(format!(
                "{}; key not in any packaged keyring: pacman-key --recv-keys <ID> && pacman-key --lsign-key <ID>",
                e2
            ))
        } else {
            e2
        }
    })
}

/// Root handle from /etc/pacman.conf.
/// Keeps pacman.conf SigLevel so package/db signatures are verified
/// (user-side `alpm_db::open` turns them off to avoid gpg "unsafe
/// ownership" on `/etc/pacman.d/gnupg`).
fn open() -> io::Result<super::signals::Tracked> {
    let conf = Config::new().map_err(|e| fail(format!("pacman.conf: {}", e)))?;
    let mut alpm = alpm_with_conf(&conf).map_err(|e| fail(format!("libalpm: {}", e)))?;
    crate::alpm_db::apply_conf_ignores(&mut alpm, &conf);
    // FEATURES="repos": replace sync dbs with /etc/portage/repos.conf order.
    if let Err(e) = super::reposconf::apply_to_alpm(&mut alpm) {
        return Err(fail(format!("repos.conf: {}", e)));
    }
    ensure_hook_dirs(&mut alpm);
    capture_log(&alpm);
    // From here a signal can interrupt the transaction cleanly.
    Ok(super::signals::Tracked::new(alpm, &conf.db_path))
}

/// Register every required HookDir if not already present (idempotent).
///
/// Order matters: for a hook of the same name the **last** directory wins
/// (pacman.conf(5)), and pacman registers the package directory
/// (`/usr/share/libalpm/hooks/`) first so that `/etc/pacman.d/hooks/` can
/// override it. So a missing package directory goes to the front, the
/// configured ones keep their order, and the other missing ones follow.
fn ensure_hook_dirs(alpm: &mut Alpm) {
    let existing: Vec<String> = alpm.hookdirs().iter().map(|s| s.to_string()).collect();
    let ordered = hook_dir_order(&existing);
    if ordered != existing {
        let _ = alpm.set_hookdirs(ordered.iter().map(|s| s.as_str()));
    }
}

/// Pure ordering rule of `ensure_hook_dirs`.
fn hook_dir_order(existing: &[String]) -> Vec<String> {
    let has = |list: &[String], dir: &str| {
        list.iter()
            .any(|e| e.trim_end_matches('/') == dir.trim_end_matches('/'))
    };
    let mut out: Vec<String> = Vec::new();
    for (i, dir) in REQUIRED_HOOK_DIRS.iter().enumerate() {
        // Index 0 is the package directory: first, before the configured.
        if i == 0 && !has(existing, dir) {
            out.push((*dir).to_string());
        }
    }
    out.extend(existing.iter().cloned());
    for dir in REQUIRED_HOOK_DIRS.iter().skip(1) {
        if !has(&out, dir) {
            out.push((*dir).to_string());
        }
    }
    out
}

/// New-side package name of an install/upgrade step (removes are skipped
/// for the `pkg start/done` progress line; removals still fire hooks).
fn op_name(op: alpm::PackageOperation) -> Option<String> {
    use alpm::PackageOperation as P;
    match op {
        P::Install(p) | P::Upgrade(p, _) | P::Reinstall(p, _) | P::Downgrade(p, _) => {
            Some(p.name().to_string())
        }
        P::Remove(_) => None,
    }
}

/// Package of any step, removals included (install scripts run on those
/// too, and a failing one has to be named).
fn op_target(op: alpm::PackageOperation) -> String {
    use alpm::PackageOperation as P;
    match op {
        P::Install(p) | P::Upgrade(p, _) | P::Reinstall(p, _) | P::Downgrade(p, _) => {
            p.name().to_string()
        }
        P::Remove(p) => p.name().to_string(),
    }
}

/// `replaces=`: for each installed package a newer sync package says it
/// replaces, libalpm asks once. With no answer function it says No, which
/// is why replaces never applied. Yes only for a pair the user approved
/// (`approve_removals`): the installed package *and* the `repo/name` of
/// the replacer they were shown. libalpm asks about every repo that has a
/// package with a `replaces`, also ones shadowed by a higher-priority repo
/// or masked; those keep the default No.
fn answer_replace_questions(alpm: &Alpm) {
    let data = (approved_removals(), approved_replacers());
    alpm.set_question_cb(data, |q, data| {
        if let alpm::Question::Replace(r) = q.question() {
            let (old_ok, new_ok) = &*data;
            let old = r.oldpkg().name().to_string();
            let new = format!("{}/{}", r.newdb().name(), r.newpkg().name());
            if old_ok.contains(&old) && new_ok.contains(&new) {
                r.set_replace(true);
            }
        }
    });
}

/// Wire libalpm package + hook events onto `tx` (non-blocking best-effort).
/// Must be called **before** `trans_init` / `trans_commit`.
///
/// The frontend owns the terminal (Jobs footer + `>>>` lines); the helper
/// only ships events on the protocol channel so the Jobs line can stay
/// pinned at the bottom via `progress::note`.
/// Parallel downloads asked by the client (`jobs <n>`); 0 = pacman.conf.
static DL_JOBS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub(crate) fn set_jobs(n: u32) {
    DL_JOBS.store(n, std::sync::atomic::Ordering::Relaxed);
}

fn wire_events(alpm: &mut Alpm, tx: mpsc::Sender<String>) {
    let jobs = DL_JOBS.load(std::sync::atomic::Ordering::Relaxed);
    if jobs > 0 {
        alpm.set_parallel_downloads(jobs);
    }
    // `dl <file> <pct>` per package file, only when the percent changes.
    let dl_tx = tx.clone();
    alpm.set_dl_cb(
        std::collections::HashMap::<String, i64>::new(),
        move |file, ev, last| {
            if !file.contains(".pkg.tar") || file.ends_with(".sig") {
                return;
            }
            // Only real downloads (cache hits never report progress).
            let pct = match ev.event() {
                alpm::DownloadEvent::Progress(p) if p.total > 0 => {
                    (p.downloaded * 100 / p.total).clamp(0, 100)
                }
                alpm::DownloadEvent::Completed(c)
                    if last.contains_key(file)
                        && matches!(
                            c.result,
                            alpm::DownloadResult::Success | alpm::DownloadResult::UpToDate
                        ) =>
                {
                    100
                }
                _ => return,
            };
            if last.get(file).copied() != Some(pct) {
                last.insert(file.to_string(), pct);
                let _ = dl_tx.send(format!("dl {} {}", file, pct));
            }
        },
    );
    // Hook and install-script output stays hidden (the front end only
    // draws progress lines), but a failure is reported with that output:
    // `hook fail <hook|script> <name> <msg>`, `hook out <line>`, and
    // libalpm warnings as `hook warn <text>`.
    let ctx: SharedCtx = SharedCtx::default();
    let log_tx = tx.clone();
    alpm.set_log_cb(ctx.clone(), move |level, msg, ctx| {
        let m = msg.trim();
        if m.is_empty() {
            return;
        }
        if level.contains(alpm::LogLevel::ERROR) {
            capture_error(m);
            if is_script_failure(m) {
                send_script_failure(&log_tx, ctx, m);
            }
        } else if level.contains(alpm::LogLevel::WARNING) {
            send_warning(&log_tx, ctx, m);
        }
    });
    alpm.set_event_cb(ctx, move |ev, ctx| match ev.event() {
        alpm::Event::PackageOperationStart(e) => {
            ctx_begin(ctx, "script", &op_target(e.operation()));
            if let Some(n) = op_name(e.operation()) {
                let _ = tx.send(format!("pkg start {}", n));
            }
        }
        // Output lines of install scripts and hooks.
        alpm::Event::ScriptletInfo(e) => {
            ctx_push_line(ctx, e.line());
        }
        alpm::Event::PackageOperationDone(e) => {
            if let Some(n) = op_name(e.operation()) {
                let _ = tx.send(format!("pkg done {}", n));
            }
        }
        alpm::Event::HookStart(e) => {
            let when = match e.when() {
                alpm::HookWhen::PreTransaction => "pre",
                alpm::HookWhen::PostTransaction => "post",
            };
            let _ = tx.send(format!("hook start {}", when));
        }
        alpm::Event::HookDone(e) => {
            let when = match e.when() {
                alpm::HookWhen::PreTransaction => "pre",
                alpm::HookWhen::PostTransaction => "post",
            };
            let _ = tx.send(format!("hook done {}", when));
        }
        alpm::Event::HookRunStart(e) => {
            let name = e.name();
            ctx_begin(ctx, "hook", name);
            let pos = e.position();
            let total = e.total();
            let line = match e.desc().filter(|d| !d.is_empty()) {
                Some(d) => format!("hook run {}/{} {} {}", pos, total, name, d),
                None => format!("hook run {}/{} {}", pos, total, name),
            };
            let _ = tx.send(line);
        }
        // A config file libalpm kept aside: the package's new version
        // (`.pacnew`) or the removed package's modified one (`.pacsave`).
        // The front end collects these and lists them after the call.
        alpm::Event::PacnewCreated(e) => {
            let _ = tx.send(conf_line(e.file(), "pacnew"));
        }
        alpm::Event::PacsaveCreated(e) => {
            let _ = tx.send(conf_line(e.file(), "pacsave"));
        }
        _ => {}
    });
}

/// `conf <path>.<suffix>` event line; control characters cannot break
/// the line protocol.
fn conf_line(file: &str, suffix: &str) -> String {
    let clean = file.replace(|c: char| c.is_control(), "?");
    format!("conf {}.{}", clean, suffix)
}

/// Run `work` on a fresh Alpm handle in a worker thread; forward events live.
/// Alpm is !Send, so the handle is created inside the worker (same pattern as
/// `sync` / `sysupgrade`).
fn with_live_events(
    emit: &mut dyn FnMut(&str),
    work: impl FnOnce(mpsc::Sender<String>) -> io::Result<()> + Send,
) -> io::Result<()> {
    std::thread::scope(|s| {
        let (tx, rx) = mpsc::channel::<String>();
        let worker = s.spawn(move || work(tx));
        for ev in rx {
            emit(&ev);
        }
        worker
            .join()
            .unwrap_or_else(|_| Err(fail("alpm worker panicked")))
    })
}

/// `-D --asexplicit` / `--asdeps`.
pub(crate) fn set_reason(explicit: bool, names: &[String]) -> io::Result<()> {
    let mut alpm = open()?;
    set_reason_in(&mut alpm, explicit, names)
}

/// Same, on a given handle (tests use a temp db).
/// Takes the db lock. Every name is tried; the error
/// lists the ones that were not installed or failed.
pub(crate) fn set_reason_in(alpm: &mut Alpm, explicit: bool, names: &[String]) -> io::Result<()> {
    let reason = if explicit {
        PackageReason::Explicit
    } else {
        PackageReason::Depend
    };
    // Validate everything before taking the lock or touching the db.
    let mut bare = Vec::with_capacity(names.len());
    for n in names {
        let a = validate::atom(n).map_err(|r| fail(format!("bad name: {:?}", r)))?;
        bare.push(a.name);
    }
    if bare.is_empty() {
        return Err(fail("no packages"));
    }

    alpm.trans_init(TransFlag::NONE)
        .map_err(|e| fail(format!("db lock: {}", e)))?;
    let res = apply(alpm, reason, &bare);
    let _ = alpm.trans_release();
    res
}

fn apply(alpm: &Alpm, reason: PackageReason, names: &[&str]) -> io::Result<()> {
    let local = alpm.localdb();
    let mut missing = Vec::new();
    let mut failed = Vec::new();
    for &name in names {
        match local.pkg(name) {
            Err(_) => missing.push(name),
            Ok(pkg) => {
                if let Err(e) = pkg.set_reason(reason) {
                    failed.push(format!("{} ({})", name, e));
                }
            }
        }
    }
    if missing.is_empty() && failed.is_empty() {
        return Ok(());
    }
    let mut parts = Vec::new();
    if !missing.is_empty() {
        parts.push(format!("not installed: {}", missing.join(" ")));
    }
    if !failed.is_empty() {
        parts.push(format!("failed: {}", failed.join(" ")));
    }
    Err(fail(parts.join("; ")))
}

/// Libalpm flags for each mode (same as the options in `RemoveMode`).
fn flags_for(mode: RemoveMode) -> TransFlag {
    match mode {
        RemoveMode::Plain => TransFlag::NONE,
        // No NO_SAVE: a modified config file of a removed package is kept
        // as `.pacsave`, like `pacman -R` does, instead of being deleted.
        RemoveMode::Unmerge => TransFlag::NO_DEPS | TransFlag::NO_DEP_VERSION,
        RemoveMode::Prune => TransFlag::RECURSE,
    }
}

/// `-R*` as root. Hooks and scriptlets run as usual.
/// `emit` gets `pkg`/`hook` event lines live (same format as install/sysupgrade).
pub(crate) fn remove(
    mode: RemoveMode,
    names: &[String],
    emit: &mut dyn FnMut(&str),
) -> io::Result<()> {
    ensure_auto_sync()?;
    let names = names.to_vec();
    with_live_events(emit, move |tx| {
        let mut alpm = open()?;
        remove_in_with(&mut alpm, mode, &names, tx)
    })
}

/// Same, on a given handle. All-or-nothing: an unknown name aborts
/// before anything is queued, as with "target not found".
/// Events are drained after commit (for tests on a fixture handle).
pub(crate) fn remove_in(
    alpm: &mut Alpm,
    mode: RemoveMode,
    names: &[String],
    emit: &mut dyn FnMut(&str),
) -> io::Result<()> {
    let (tx, rx) = mpsc::channel::<String>();
    let res = remove_in_with(alpm, mode, names, tx);
    for ev in rx.try_iter() {
        emit(&ev);
    }
    res
}

fn remove_in_with(
    alpm: &mut Alpm,
    mode: RemoveMode,
    names: &[String],
    tx: mpsc::Sender<String>,
) -> io::Result<()> {
    let mut bare = Vec::with_capacity(names.len());
    for n in names {
        let a = validate::atom(n).map_err(|r| fail(format!("bad name: {:?}", r)))?;
        bare.push(a.name);
    }
    if bare.is_empty() {
        return Err(fail("no packages"));
    }

    wire_events(alpm, tx);
    alpm.trans_init(flags_for(mode))
        .map_err(|e| fail(format!("db lock: {}", e)))?;
    let res = run_remove(alpm, &bare);
    let _ = alpm.trans_release();
    res
}

fn run_remove(alpm: &mut Alpm, names: &[&str]) -> io::Result<()> {
    let missing: Vec<&str> = names
        .iter()
        .copied()
        .filter(|n| alpm.localdb().pkg(*n).is_err())
        .collect();
    if !missing.is_empty() {
        return Err(fail(format!("not installed: {}", missing.join(" "))));
    }
    for &name in names {
        let pkg = alpm
            .localdb()
            .pkg(name)
            .map_err(|e| fail(format!("{}: {}", name, e)))?;
        alpm.trans_remove_pkg(pkg)
            .map_err(|e| fail(format!("{}: {}", name, e)))?;
    }
    match alpm.trans_prepare() {
        Ok(()) => {}
        Err(e) => return Err(fail(prepare_msg_other(&e))),
    };
    alpm.trans_commit()
        .map_err(|e| fail(format!("commit: {}{}", e, log_suffix())))
}

/// `-Sy`; `force` = `-Syy` (download even if up to date).
/// `emit` gets `sync <repo> <updated|uptodate|failed>` per db, live, in
/// completion order (libalpm downloads in parallel).
///
/// Before touching the network, empty local-repo dbs (`ae-aur` / `ae-abs`
/// / `ae-local`) are materialised so a pacman.conf that already lists
/// them never fails `file://` with a missing `*.db`.
///
/// libalpm blocks in `update()`, so it runs on a worker thread (the
/// handle is created there: Alpm is !Send) and events cross a channel
/// to the caller's thread, which owns `emit`.
pub(crate) fn sync(force: bool, emit: &mut dyn FnMut(&str)) -> io::Result<()> {
    use std::sync::mpsc;

    // Best effort: a missing / unwritable root is reported, but we still
    // attempt the rest of the sync (official repos may be fine).
    match super::localrepo::ensure_all(&mut |ev| emit(ev)) {
        Ok(()) => {}
        Err(e) => emit(&format!("repo ensure: {}", e)),
    }

    // FEATURES="repos": keep /etc/portage/ae-generated-repos.conf in sync
    // with repos.conf so pacman (and other tools) can Include it. Root-only;
    // never attempted from `emerge --info`.
    if super::reposconf::feature_enabled("repos") {
        match super::reposconf::write_generated_fragment(super::reposconf::feature_enabled(
            "localrepo",
        )) {
            Ok(()) => emit("reposconf fragment updated"),
            Err(e) => emit(&format!("reposconf fragment: {}", e)),
        }
    }

    let (res, failed) = std::thread::scope(|s| {
        let (tx, rx) = mpsc::channel::<String>();
        let worker = s.spawn(move || {
            let mut alpm = open()?;
            sync_in_with(&mut alpm, force, &tx)
        });
        // Ends when the worker is done and its sender is dropped.
        let mut failed: Vec<String> = Vec::new();
        for ev in rx {
            let mut it = ev.split_whitespace();
            if let (Some("sync"), Some(repo), Some("failed")) = (it.next(), it.next(), it.next()) {
                failed.push(repo.to_string());
            }
            emit(&ev);
        }
        let res = worker
            .join()
            .unwrap_or_else(|_| Err(fail("sync: worker panicked")));
        (res, failed)
    });

    // A dead / stale / slow mirror: try the repo's other mirrors one by one.
    let net_fail = matches!(&res, Err(e) if !failed.is_empty() && mirror_problem(&e.to_string()));
    if !net_fail {
        return res;
    }
    let mut unresolved = false;
    for repo in &failed {
        if !failover_one(repo, force, emit) {
            unresolved = true;
        }
    }
    if unresolved { res } else { Ok(()) }
}

/// Max alternate mirrors tried per failed repository.
const FAILOVER_MAX: usize = 6;

/// Network-class failure (mirror down, timed out, 404 on a stale mirror) —
/// not a signature, lock or disk problem, which another mirror cannot fix.
fn mirror_problem(msg: &str) -> bool {
    let s = msg.to_lowercase();
    !s.contains("signature")
        && (s.contains("failed to retrieve")
            || s.contains("failed retrieving")
            || s.contains("timed out")
            || s.contains("could not resolve")
            || s.contains("connection")
            || s.contains("returned error"))
}

/// Retry one repository against its commented-out mirrors until one works.
/// Events: `mirror <repo> failed|ok <url>`, then `sync <repo> updated`.
fn failover_one(repo: &str, force: bool, emit: &mut dyn FnMut(&str)) -> bool {
    let Ok(mut alpm) = open() else {
        return false;
    };
    let arches: Vec<String> = alpm.architectures().iter().map(|s| s.to_string()).collect();
    let (level, active) = {
        let Some(db) = alpm.syncdbs().iter().find(|d| d.name() == repo) else {
            return false;
        };
        let active: Vec<String> = db.servers().iter().map(|s| s.to_string()).collect();
        (db.siglevel(), active)
    };
    let cands = super::reposconf::fallback_servers(repo, &active, &arches, FAILOVER_MAX);
    for url in cands {
        if alpm.unregister_all_syncdbs().is_err() {
            return false;
        }
        {
            let Ok(db) = alpm.register_syncdb_mut(repo, level) else {
                return false;
            };
            if db.add_server(url.as_str()).is_err() {
                emit(&format!("mirror {} failed {}", repo, url));
                continue;
            }
        }
        if alpm.trans_init(TransFlag::NONE).is_err() {
            return false;
        }
        let r = alpm.syncdbs_mut().update(force);
        let _ = alpm.trans_release();
        match r {
            Ok(_) => {
                emit(&format!("mirror {} ok {}", repo, url));
                emit(&format!("sync {} updated", repo));
                return true;
            }
            Err(_) => emit(&format!("mirror {} failed {}", repo, url)),
        }
    }
    false
}

/// If any repos.conf entry has `auto-sync = true`, refresh sync dbs before
/// a root op that mutates the local db (install / remove / -Su / -U).
/// No-op when FEATURES=repos is off or no entry opted in.
pub(crate) fn ensure_auto_sync() -> io::Result<()> {
    if !super::reposconf::feature_enabled("repos") {
        return Ok(());
    }
    if !super::reposconf::any_auto_sync() {
        return Ok(());
    }
    let mut alpm = open()?;
    // Bulk update: libalpm has no per-db update in the safe API.
    // force if any opted-in repo also has sync-type=refresh.
    let force = super::reposconf::auto_sync_force();
    alpm.trans_init(TransFlag::NONE)
        .map_err(|e| fail(format!("db lock: {}", e)))?;
    let res = alpm
        .syncdbs_mut()
        .update(force)
        .map(|_| ())
        .map_err(|e| fail(format!("auto-sync: {}", e)));
    let _ = alpm.trans_release();
    res
}

/// Same, on a given handle. Takes the db lock.
/// The "already up to date" flag from libalpm is dropped on purpose.
pub(crate) fn sync_in(alpm: &mut Alpm, force: bool) -> io::Result<()> {
    let (tx, _rx) = std::sync::mpsc::channel();
    sync_in_with(alpm, force, &tx)
}

pub(crate) fn sync_in_with(
    alpm: &mut Alpm,
    force: bool,
    tx: &std::sync::mpsc::Sender<String>,
) -> io::Result<()> {
    use std::cell::RefCell;
    use std::collections::HashSet;
    use std::rc::Rc;

    // dbs that already reported an outcome
    let seen: Rc<RefCell<HashSet<String>>> = Rc::default();
    let sink = Rc::clone(&seen);
    let cb_tx = tx.clone();
    alpm.set_dl_cb((), move |file, ev, _| {
        if let alpm::DownloadEvent::Completed(c) = ev.event()
            && let Some(db) = file.strip_suffix(".db")
        {
            let state = match c.result {
                alpm::DownloadResult::Success => "updated",
                alpm::DownloadResult::UpToDate => "uptodate",
                alpm::DownloadResult::Failed => "failed",
            };
            sink.borrow_mut().insert(db.to_string());
            let _ = cb_tx.send(format!("sync {} {}", db, state));
        }
    });

    // libalpm's own error lines (bad signature, timeout, HTTP status, …)
    // are the only place the real reason shows up; keep them for the error.
    capture_log(alpm);
    alpm.trans_init(TransFlag::NONE)
        .map_err(|e| fail(format!("db lock: {}", e)))?;

    // FEATURES="repos": honour auto-sync / sync-type per entry.
    // Otherwise one shot for every registered sync db (pacman.conf order).
    // alpm only exposes update() on the full SyncDbs list (not per-Db).
    // sync-type=refresh → force this run; auto-sync is handled separately
    // (pre-op hook), not by skipping dbs here.
    let force = if super::reposconf::feature_enabled("repos") {
        force || super::reposconf::any_sync_type_refresh()
    } else {
        force
    };
    let res = alpm
        .syncdbs_mut()
        .update(force)
        .map(|_| ())
        .map_err(|e| fail(format!("sync: {}{}", e, log_suffix())));
    let _ = alpm.trans_release();

    // A db with no event counts as unchanged (failed if the update failed).
    let seen = seen.borrow();
    for db in alpm.syncdbs() {
        if !seen.contains(db.name()) {
            let state = if res.is_err() { "failed" } else { "uptodate" };
            let _ = tx.send(format!("sync {} {}", db.name(), state));
        }
    }
    res
}

/// `-Su`: upgrade every installed package that has a newer
/// version in a sync db. `ignore` is `--ignore` / package.mask holdback
/// (bare names). Empty transaction is success (nothing to do).
/// `emit` gets `pkg start <name>` / `pkg done <name>` per installed or
/// upgraded package, live (worker thread + channel, as in `sync`).
/// `opts` carries AE Force flags: on unowned file conflicts the helper
/// parks/moves the files and retries once (same path as `-U`).
pub(crate) fn sysupgrade(
    ignore: &[String],
    opts: validate::FileOpts,
    emit: &mut dyn FnMut(&str),
) -> io::Result<()> {
    use std::sync::mpsc;

    ensure_auto_sync()?;
    let _scope = ApprovalScope;
    std::thread::scope(|s| {
        let (tx, rx) = mpsc::channel::<String>();
        let worker = s.spawn(move || {
            let mut alpm = open()?;
            sysupgrade_in_with(&mut alpm, ignore, opts, &tx)
        });
        for ev in rx {
            emit(&ev);
        }
        worker
            .join()
            .unwrap_or_else(|_| Err(fail("sysupgrade: worker panicked")))
    })
}

pub(crate) fn sysupgrade_in(alpm: &mut Alpm, ignore: &[String]) -> io::Result<()> {
    let (tx, _rx) = std::sync::mpsc::channel();
    sysupgrade_in_with(alpm, ignore, validate::FileOpts::default(), &tx)
}

fn sysupgrade_in_with(
    alpm: &mut Alpm,
    ignore: &[String],
    opts: validate::FileOpts,
    tx: &mpsc::Sender<String>,
) -> io::Result<()> {
    for n in ignore {
        let a = validate::atom(n).map_err(|r| fail(format!("bad ignore: {:?}", r)))?;
        let _ = alpm.add_ignorepkg(a.name);
    }
    let mut tried = false;
    let mut moved: Vec<(String, String)> = Vec::new();
    let res = loop {
        wire_events(alpm, tx.clone());
        answer_replace_questions(alpm);
        if let Err(e) = alpm.trans_init(TransFlag::NONE) {
            break Err(fail(format!("db lock: {}", e)));
        }
        let mut movable = Vec::new();
        let res = (|| {
            // false = no downgrade (same as -Su without -d).
            alpm.sync_sysupgrade(false)
                .map_err(|e| fail(format!("sysupgrade: {}", e)))?;
            // Real transaction size, so the client can tell "nothing to do"
            // from "plan and libalpm disagree".
            let _ = tx.send(format!("plan {}", alpm.trans_add().iter().count()));
            prepare_and_commit(alpm, false, &mut movable)
        })();
        let _ = alpm.trans_release();
        if (opts.aeforce || opts.aenew || opts.aekeep)
            && !tried
            && res.is_err()
            && !movable.is_empty()
        {
            tried = true;
            let ext = if opts.aeforce {
                validate::AE_FORCE_EXT
            } else {
                validate::AE_PARK_EXT
            };
            let mut r = Ok(());
            for f in &movable {
                match move_aside(f, ext) {
                    Ok(dst) => moved.push((f.clone(), dst)),
                    Err(e) => {
                        r = Err(e);
                        break;
                    }
                }
            }
            match r {
                Ok(()) => continue,
                Err(e) => break Err(e),
            }
        }
        // Surface movable conflicts so the frontend can offer AE Force.
        if res.is_err() && !movable.is_empty() && !opts.aeforce && !opts.aenew && !opts.aekeep {
            break Err(fail(format!(
                "conflicting files: {}",
                movable
                    .iter()
                    .take(8)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("; ")
                    + if movable.len() > 8 { "; ..." } else { "" }
            )));
        }
        break res;
    };
    finish_moves(opts, res, &moved, tx)
}

/// `-S`: install from the sync dbs by `[repo/]name`.
/// `emit` gets `pkg`/`hook` event lines live.
pub(crate) fn install(
    names: &[String],
    needed: bool,
    download_only: bool,
    nodeps: bool,
    emit: &mut dyn FnMut(&str),
) -> io::Result<()> {
    ensure_auto_sync()?;
    let _scope = ApprovalScope;
    let names = names.to_vec();
    with_live_events(emit, move |tx| {
        let mut alpm = open()?;
        install_in_with(&mut alpm, &names, needed, download_only, nodeps, tx)
    })
}

/// Same, on a given handle. All-or-nothing: an unknown target aborts
/// before anything is queued. Deps are resolved by libalpm; they get
/// the `asdeps` reason, the named targets stay explicit.
/// Events are drained after commit (for tests on a fixture handle).
pub(crate) fn install_in(
    alpm: &mut Alpm,
    names: &[String],
    needed: bool,
    download_only: bool,
    emit: &mut dyn FnMut(&str),
) -> io::Result<()> {
    let (tx, rx) = mpsc::channel::<String>();
    let res = install_in_with(alpm, names, needed, download_only, false, tx);
    for ev in rx.try_iter() {
        emit(&ev);
    }
    res
}

fn install_in_with(
    alpm: &mut Alpm,
    names: &[String],
    needed: bool,
    download_only: bool,
    nodeps: bool,
    tx: mpsc::Sender<String>,
) -> io::Result<()> {
    let mut targets = Vec::with_capacity(names.len());
    for n in names {
        let a = validate::atom(n).map_err(|r| fail(format!("bad name: {:?}", r)))?;
        targets.push((a.repo, a.name));
    }
    if targets.is_empty() {
        return Err(fail("no packages"));
    }

    // package.mask is a hard stop, including transitive names the client
    // asked for by hand. libalpm-resolved deps are not checked here yet
    // (would need a prepare-pass to know them); explicit targets are.
    super::pkgmask::refuse_masked(&targets).map_err(|e| fail(e.to_string()))?;

    let mut flags = TransFlag::NONE;
    if needed {
        flags |= TransFlag::NEEDED;
    }
    if download_only {
        // Same as pacman `-w`: fetch into CacheDir, do not commit install.
        flags |= TransFlag::DOWNLOAD_ONLY;
    }
    if nodeps {
        // pacman `-dd`: targets only, no dependency / version checks.
        flags |= TransFlag::NO_DEPS | TransFlag::NO_DEP_VERSION;
    }
    wire_events(alpm, tx);
    alpm.trans_init(flags)
        .map_err(|e| fail(format!("db lock: {}", e)))?;
    let res = run_install(alpm, &targets);
    let _ = alpm.trans_release();
    res
}

/// First sync db (in pacman.conf order) that has `name`; `repo` pins one.
/// Exact names only, no providers yet.
fn find_sync<'a>(alpm: &'a Alpm, repo: Option<&str>, name: &str) -> Option<&'a alpm::Package> {
    alpm.syncdbs()
        .iter()
        .filter(|d| repo.is_none_or(|r| d.name() == r))
        .find_map(|d| d.pkg(name).ok())
}

fn run_install(alpm: &mut Alpm, targets: &[(Option<&str>, &str)]) -> io::Result<()> {
    let missing: Vec<String> = targets
        .iter()
        .filter(|(r, n)| find_sync(alpm, *r, n).is_none())
        .map(|(r, n)| match r {
            Some(r) => format!("{}/{}", r, n),
            None => n.to_string(),
        })
        .collect();
    if !missing.is_empty() {
        return Err(fail(format!("target not found: {}", missing.join(" "))));
    }
    // Stale CacheDir entries with the same filename but a different
    // SHA256 beat file:// and yield "invalid or corrupted package
    // (checksum)". Refresh from the local-repo archive first.
    for &(repo, name) in targets {
        let Some(rname) = repo else { continue };
        let Some(lr) = super::validate::LocalRepo::from_id(rname) else {
            continue;
        };
        let Some(pkg) = find_sync(alpm, repo, name) else {
            continue;
        };
        let ver = pkg.version().to_string();
        if let Err(e) = super::localrepo::ensure_pkg_cache(lr, name, &ver) {
            // Best effort: still try the install; alpm may succeed if
            // cache was simply missing.
            let _ = e;
        }
    }
    for &(repo, name) in targets {
        let pkg = find_sync(alpm, repo, name).ok_or_else(|| fail(format!("{}: gone", name)))?;
        alpm.trans_add_pkg(pkg)
            .map_err(|e| fail(format!("{}: {}", name, e)))?;
    }
    prepare_and_commit(alpm, false, &mut Vec::new())
}

/// `-U`. `specs` are `<sha256> <abs path>` lines. The files are
/// copied into a root-private dir and hash-checked *before* libalpm
/// sees them (closes the audit -> install TOCTOU); the stage dir is
/// removed when this returns.
/// `emit` gets `pkg`/`hook` event lines live.
pub(crate) fn install_files(
    opts: FileOpts,
    specs: &[String],
    emit: &mut dyn FnMut(&str),
) -> io::Result<()> {
    ensure_auto_sync()?;
    let _scope = ApprovalScope;
    let mut stage = Stage::create()?;
    let paths = stage.copy_specs(specs)?;
    with_live_events(emit, move |tx| {
        let mut alpm = open()?;
        let level = alpm.local_file_siglevel();
        install_files_in_with(&mut alpm, &paths, level, opts, tx)
    })
}

/// Same, on a given handle and already-staged files.
/// Events are drained after commit (for tests on a fixture handle).
pub(crate) fn install_files_in(
    alpm: &mut Alpm,
    files: &[PathBuf],
    level: SigLevel,
    opts: FileOpts,
    emit: &mut dyn FnMut(&str),
) -> io::Result<()> {
    let (tx, rx) = mpsc::channel::<String>();
    let res = install_files_in_with(alpm, files, level, opts, tx);
    for ev in rx.try_iter() {
        emit(&ev);
    }
    res
}

fn install_files_in_with(
    alpm: &mut Alpm,
    files: &[PathBuf],
    level: SigLevel,
    opts: FileOpts,
    tx: mpsc::Sender<String>,
) -> io::Result<()> {
    if files.is_empty() {
        return Err(fail("no packages"));
    }
    let mut flags = TransFlag::NONE;
    if opts.needed {
        flags |= TransFlag::NEEDED;
    }
    if opts.asdeps {
        flags |= TransFlag::ALL_DEPS;
    }
    if opts.nodeps {
        flags |= TransFlag::NO_DEPS | TransFlag::NO_DEP_VERSION;
    }
    let ev = tx.clone();
    wire_events(alpm, tx);
    let mut tried = false;
    // (file, where its old copy went)
    let mut moved: Vec<(String, String)> = Vec::new();
    let res = loop {
        if let Err(e) = alpm.trans_init(flags) {
            break Err(fail(format!("db lock: {}", e)));
        }
        let mut movable = Vec::new();
        let res = run_install_files(alpm, files, level, opts.replace, &mut movable);
        let _ = alpm.trans_release();
        if (opts.aeforce || opts.aenew || opts.aekeep)
            && !tried
            && res.is_err()
            && !movable.is_empty()
        {
            tried = true;
            // --aeforce: old file -> `.aeforce`, the new one lands in its
            // place. Otherwise the old one is parked until the swap below.
            let ext = if opts.aeforce {
                validate::AE_FORCE_EXT
            } else {
                validate::AE_PARK_EXT
            };
            let mut r = Ok(());
            for f in &movable {
                match move_aside(f, ext) {
                    Ok(dst) => moved.push((f.clone(), dst)),
                    Err(e) => {
                        r = Err(e);
                        break;
                    }
                }
            }
            match r {
                Ok(()) => continue,
                Err(e) => break Err(e),
            }
        }
        break res;
    };
    finish_moves(opts, res, &moved, &ev)
}

/// After the install: report `--aeforce`, swap for `--aenew` /
/// `--aekeep`, or put every old file back if the install failed.
/// Events: `ae force|new <file> -> <name>`, `ae keep|drop <file>`.
fn finish_moves(
    opts: FileOpts,
    mut res: io::Result<()>,
    moved: &[(String, String)],
    ev: &mpsc::Sender<String>,
) -> io::Result<()> {
    let note = |r: io::Result<()>, res: &mut io::Result<()>| {
        if let Err(e) = r {
            *res = Err(e);
        }
    };
    for (f, old) in moved {
        if res.is_ok() && opts.aeforce {
            if opts.aekeep {
                // --aeforce --noaefile: the new file wins, no copy kept.
                note(
                    fs::remove_file(old).map_err(|e| fail(format!("{}: {}", old, e))),
                    &mut res,
                );
                let _ = ev.send(format!("ae drop {}", f));
            } else {
                let _ = ev.send(format!("ae force {} -> {}", f, old));
            }
            continue;
        }
        if res.is_ok() {
            // The file at `f` is the new one: rename it, or drop it.
            if opts.aekeep {
                note(
                    fs::remove_file(f).map_err(|e| fail(format!("{}: {}", f, e))),
                    &mut res,
                );
                let _ = ev.send(format!("ae keep {}", f));
            } else {
                match free_name(f, validate::AE_NEW_EXT) {
                    Ok(dst) => {
                        note(
                            fs::rename(f, &dst).map_err(|e| fail(format!("{}: {}", f, e))),
                            &mut res,
                        );
                        let _ = ev.send(format!("ae new {} -> {}", f, dst));
                    }
                    Err(e) => note(Err(e), &mut res),
                }
            }
        }
        // Old file back (also after a failed install).
        note(
            fs::rename(old, f).map_err(|e| fail(format!("restore {}: {}", f, e))),
            &mut res,
        );
    }
    res
}

/// First free `<path><ext>`, then `<ext>.1`, `<ext>.2`, ...
fn free_name(path: &str, ext: &str) -> io::Result<String> {
    let first = format!("{}{}", path, ext);
    if fs::symlink_metadata(&first).is_err() {
        return Ok(first);
    }
    for n in 1..=validate::AE_MAX_N {
        let name = format!("{}.{}", first, n);
        if fs::symlink_metadata(&name).is_err() {
            return Ok(name);
        }
    }
    Err(fail(format!("too many {} files for {}", ext, path)))
}

/// `<file>` -> first free `<file><ext>`; returns the new name.
fn move_aside(path: &str, ext: &str) -> io::Result<String> {
    let dst = free_name(path, ext)?;
    fs::rename(path, &dst).map_err(|e| fail(format!("{}: {}", path, e)))?;
    Ok(dst)
}

/// Absolute path under the alpm root for a conflict path.
/// libalpm may report `usr/share/…` (root-relative) or `/usr/share/…`.
fn abs_under_root(alpm: &Alpm, path: &str) -> Option<String> {
    use std::path::{Component, Path};
    if path.is_empty()
        || path.len() > 400
        || path.contains(';')
        || path.contains(" -> ")
        || validate::line(path).is_err()
    {
        return None;
    }
    let root = alpm.root();
    let root = root.trim_end_matches('/');
    let abs = if Path::new(path).is_absolute() {
        path.to_string()
    } else {
        format!(
            "{}/{}",
            if root.is_empty() { "" } else { root },
            path.trim_start_matches('/')
        )
    };
    let p = Path::new(&abs);
    if p.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    // Must stay under the install root (or be absolute when root is "/").
    if !root.is_empty() && root != "/" && abs != root && !abs.starts_with(&format!("{}/", root)) {
        return None;
    }
    Some(abs)
}

/// Only a plain file or symlink that no installed package owns may be
/// moved. The path also has to fit the helper's event lines.
fn movable_file(alpm: &Alpm, path: &str) -> bool {
    use std::path::Path;
    let Some(abs) = abs_under_root(alpm, path) else {
        return false;
    };
    let p = Path::new(&abs);
    match fs::symlink_metadata(p) {
        Ok(m) if !m.is_dir() => {}
        _ => return false,
    }
    // FileList stores paths without a leading slash.
    let rel = abs
        .strip_prefix(alpm.root())
        .unwrap_or(abs.as_str())
        .trim_start_matches('/');
    if rel.is_empty() {
        return false;
    }
    !alpm
        .localdb()
        .pkgs()
        .iter()
        .any(|pkg| pkg.files().contains(rel).is_some())
}

/// Commit failed: for file conflicts, sort them into movable and not.
/// `movable` is filled with every conflict that can be moved (even when
/// some others cannot — AE Force then clears the movable ones and the
/// next attempt surfaces only what is still stuck).
fn commit_error(alpm: &Alpm, e: &alpm::CommitError, movable: &mut Vec<String>) -> io::Error {
    let Some(alpm::CommitData::FileConflict(list)) = e.data() else {
        return fail(format!("commit: {}{}", e, log_suffix()));
    };
    let mut ok: Vec<String> = Vec::new();
    let mut stuck: Vec<String> = Vec::new();
    for c in list.iter() {
        // alpm 5.0 types this list as `Conflict`, but libalpm fills it
        // with `alpm_fileconflict_t` (same layout as `FileConflict`).
        let c: &alpm::FileConflict =
            unsafe { &*(c as *const alpm::Conflict as *const alpm::FileConflict) };
        let raw = c.file().to_string();
        // Prefer absolute paths in messages / move_aside so the frontend
        // and free_name always see a stable form.
        let f = abs_under_root(alpm, &raw).unwrap_or(raw);
        let is_fs = matches!(c.conflict_type(), alpm::FileConflictType::Filesystem);
        let fixable = is_fs && movable_file(alpm, &f);
        let dst = if fixable { &mut ok } else { &mut stuck };
        if !dst.contains(&f) {
            dst.push(f);
        }
    }
    let cap = |v: &[String]| {
        let mut s = v.iter().take(8).cloned().collect::<Vec<_>>().join("; ");
        if v.len() > 8 {
            s.push_str("; ...");
        }
        s
    };
    // Always hand movable files to the caller so --aeforce can clear them
    // even when other conflicts remain stuck.
    if !ok.is_empty() {
        *movable = ok.clone();
    }
    if stuck.is_empty() && !ok.is_empty() {
        fail(format!("conflicting files: {}", cap(&ok)))
    } else {
        fail(format!(
            "file conflicts that cannot be moved: {}",
            cap(&stuck)
        ))
    }
}

fn run_install_files(
    alpm: &mut Alpm,
    files: &[PathBuf],
    level: SigLevel,
    resolve_conflicts: bool,
    movable: &mut Vec<String>,
) -> io::Result<()> {
    for f in files {
        // Staged names are "<n>-<original>"; show the original.
        let name = f.file_name().and_then(|n| n.to_str()).unwrap_or("?");
        let shown = name.split_once('-').map_or(name, |(_, rest)| rest);
        let path = f.to_str().ok_or_else(|| fail("non-utf8 path"))?;
        let pkg = alpm
            .pkg_load(path, true, level)
            .map_err(|e| fail(format!("{}: {}{}", shown, e, log_suffix())))?;
        alpm.trans_add_pkg(pkg)
            .map_err(|e| fail(format!("{}: {}", shown, e)))?;
    }
    prepare_and_commit(alpm, resolve_conflicts, movable)
}

fn prepare_and_commit(
    alpm: &mut Alpm,
    resolve_conflicts: bool,
    movable: &mut Vec<String>,
) -> io::Result<()> {
    // `--needed` can leave nothing to do; that is success.
    if alpm.trans_add().iter().next().is_none() && alpm.trans_remove().iter().next().is_none() {
        return Ok(());
    }

    // When `resolve_conflicts` is set (`-U` after its question) the
    // installed side of each conflict is removed in this very transaction
    // and the prepare is retried. Otherwise only the packages the user
    // approved (`approve_removals`) are removed that way; any other
    // conflict returns a detailed error for the frontend to ask about.
    // Nothing is removed unless the whole transaction commits.
    for _attempt in 0..6u8 {
        use std::collections::HashSet;
        let add_names: HashSet<String> = alpm
            .trans_add()
            .iter()
            .map(|p| p.name().to_string())
            .collect();

        // Drain prepare result fully so PrepareError's borrow ends before we
        // touch `alpm` again (mask check, remove, commit).
        let prepared = alpm.trans_prepare();
        if prepared.is_ok() {
            drop(prepared);
            let owned: Vec<(Option<String>, String)> = alpm
                .trans_add()
                .iter()
                .map(|p| {
                    let repo = p.db().map(|d| d.name().to_string());
                    (repo, p.name().to_string())
                })
                .collect();
            let refs: Vec<(Option<&str>, &str)> = owned
                .iter()
                .map(|(r, n)| (r.as_deref(), n.as_str()))
                .collect();
            super::pkgmask::refuse_masked(&refs).map_err(|e| fail(e.to_string()))?;
            return match alpm.trans_commit() {
                Ok(()) => Ok(()),
                Err(e) => Err(commit_error(alpm, &e, movable)),
            };
        }

        let e = prepared.unwrap_err();
        // Own all conflict data before dropping PrepareError.
        let conflicts: Option<Vec<(String, String, String, String)>> =
            if let Some(PrepareData::ConflictingDeps(list)) = e.data() {
                Some(
                    list.iter()
                        .map(|c| {
                            let a = c.package1();
                            let b = c.package2();
                            (
                                a.name().to_string(),
                                a.version().to_string(),
                                b.name().to_string(),
                                b.version().to_string(),
                            )
                        })
                        .collect(),
                )
            } else {
                None
            };
        let detail = match &conflicts {
            Some(pairs) => format_conflict_msg(&add_names, pairs),
            None => prepare_msg_other(&e),
        };
        drop(e);

        let Some(pairs) = conflicts else {
            return Err(fail(detail));
        };
        let approved = approved_removals();
        if !resolve_conflicts && approved.is_empty() {
            return Err(fail(detail));
        }

        let rm_names: HashSet<String> = alpm
            .trans_remove()
            .iter()
            .map(|p| p.name().to_string())
            .collect();
        let mut queued = 0u32;
        for (n1, _v1, n2, _v2) in &pairs {
            for name in [n1.as_str(), n2.as_str()] {
                if add_names.contains(name) || rm_names.contains(name) {
                    continue;
                }
                if !resolve_conflicts && !approved.contains(name) {
                    continue;
                }
                let Ok(pkg) = alpm.localdb().pkg(name) else {
                    continue;
                };
                alpm.trans_remove_pkg(pkg)
                    .map_err(|err| fail(format!("conflict remove {}: {}", name, err)))?;
                eprintln!("\x1b[1;32m>>>\x1b[0m resolving conflict: removing {}", name);
                queued += 1;
            }
        }
        if queued == 0 {
            return Err(fail(detail));
        }
    }
    Err(fail(
        "conflicting dependencies: could not auto-resolve after several attempts",
    ))
}

fn format_conflict_msg(
    add_names: &std::collections::HashSet<String>,
    pairs: &[(String, String, String, String)],
) -> String {
    let top: Vec<String> = pairs
        .iter()
        .take(6)
        .map(|(n1, v1, n2, v2)| {
            let (ins_n, ins_v, loc_n, loc_v) = if add_names.contains(n1) {
                (n1, v1, n2, v2)
            } else if add_names.contains(n2) {
                (n2, v2, n1, v1)
            } else {
                (n1, v1, n2, v2)
            };
            format!("{} [{}] vs {} [{}]", ins_n, ins_v, loc_n, loc_v)
        })
        .collect();
    format!("conflicting dependencies: {}", top.join("; "))
}

/// Short one-liner for non-conflict prepare failures; the wire caps it anyway.
/// This program links libalpm (`depends=('libalpm.so')`). When an upgrade
/// would move that soname, libalpm refuses it with an unsatisfied
/// `libalpm.so=N-64`; say what to do instead of leaving the bare list.
fn libalpm_hint(needs: &[String]) -> Option<&'static str> {
    needs.iter().any(|n| n.starts_with("libalpm.so")).then_some(
        "libalpm changes with this upgrade and aura-emerge was built against the old one: \
         rebuild or update aura-emerge first (its AUR package, or `make deltainst` from the \
         source), then run the upgrade again; until then use `pacman -Syu`",
    )
}

fn prepare_msg_other(e: &alpm::PrepareError) -> String {
    match e.data() {
        Some(PrepareData::UnsatisfiedDeps(list)) => {
            let top: Vec<String> = list
                .iter()
                .take(4)
                .map(|d| format!("{} needs {}", d.target(), d.depend()))
                .collect();
            if !top.is_empty() {
                let needs: Vec<String> = list.iter().map(|d| d.depend().to_string()).collect();
                return match libalpm_hint(&needs) {
                    Some(h) => format!("unsatisfied: {} ({})", top.join(", "), h),
                    None => format!("unsatisfied: {}", top.join(", ")),
                };
            }
        }
        Some(PrepareData::PkgInvalidArch(list)) => {
            let top: Vec<String> = list.iter().take(4).map(|p| p.name().to_string()).collect();
            if !top.is_empty() {
                return format!("invalid arch: {}", top.join(", "));
            }
        }
        Some(PrepareData::ConflictingDeps(_)) => {
            return "conflicting dependencies".into();
        }
        None => {}
    }
    format!("prepare: {}", e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};

    /// Temp root with an empty-but-valid local db and `pkgs` installed.
    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new(tag: &str, pkgs: &[(&str, &str)]) -> Fixture {
            let root =
                std::env::temp_dir().join(format!("ae-pkgdb-{}-{}", tag, std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let local = root.join("db/local");
            fs::create_dir_all(&local).unwrap();
            fs::write(local.join("ALPM_DB_VERSION"), "9\n").unwrap();
            for (name, ver) in pkgs {
                let dir = local.join(format!("{}-{}", name, ver));
                fs::create_dir_all(&dir).unwrap();
                fs::write(
                    dir.join("desc"),
                    format!("%NAME%\n{}\n\n%VERSION%\n{}\n\n", name, ver),
                )
                .unwrap();
            }
            Fixture { root }
        }

        /// Adds an installed package that owns `files` (root-relative,
        /// created on disk) and, optionally, depends on / was pulled in as dep.
        fn add(&self, name: &str, ver: &str, files: &[&str], deps: &[&str], asdep: bool) {
            let dir = self.root.join("db/local").join(format!("{}-{}", name, ver));
            fs::create_dir_all(&dir).unwrap();
            let mut desc = format!("%NAME%\n{}\n\n%VERSION%\n{}\n\n", name, ver);
            if asdep {
                desc.push_str("%REASON%\n1\n\n");
            }
            if !deps.is_empty() {
                desc.push_str(&format!("%DEPENDS%\n{}\n\n", deps.join("\n")));
            }
            fs::write(dir.join("desc"), desc).unwrap();
            let mut list = String::from("%FILES%\n");
            for f in files {
                let p = self.root.join(f);
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(&p, "x").unwrap();
                list.push_str(f);
                list.push('\n');
            }
            fs::write(dir.join("files"), list).unwrap();
        }

        fn installed(&self, name: &str) -> bool {
            self.handle().localdb().pkg(name).is_ok()
        }

        fn handle(&self) -> Alpm {
            let r = self.root.to_str().unwrap();
            let db = self.root.join("db");
            Alpm::new(r, db.to_str().unwrap()).unwrap()
        }

        fn desc(&self, dir: &str) -> String {
            fs::read_to_string(self.root.join("db/local").join(dir).join("desc")).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(Path::new(&self.root));
        }
    }

    fn reason(fx: &Fixture, name: &str) -> PackageReason {
        // New handle: proves the change reached the disk.
        let h = fx.handle();
        let r = h.localdb().pkg(name).unwrap().reason();
        r
    }

    fn names(l: &[&str]) -> Vec<String> {
        l.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn asdeps_then_asexplicit_roundtrip() {
        let fx = Fixture::new("rt", &[("foo", "1.0-1")]);
        assert_eq!(reason(&fx, "foo"), PackageReason::Explicit);

        set_reason_in(&mut fx.handle(), false, &names(&["foo"])).unwrap();
        assert_eq!(reason(&fx, "foo"), PackageReason::Depend);
        assert!(fx.desc("foo-1.0-1").contains("%REASON%\n1"));

        set_reason_in(&mut fx.handle(), true, &names(&["foo"])).unwrap();
        assert_eq!(reason(&fx, "foo"), PackageReason::Explicit);
    }

    #[test]
    fn repo_prefix_is_ignored() {
        let fx = Fixture::new("repo", &[("foo", "1.0-1")]);
        set_reason_in(&mut fx.handle(), false, &names(&["extra/foo"])).unwrap();
        assert_eq!(reason(&fx, "foo"), PackageReason::Depend);
    }

    #[test]
    fn missing_is_reported_but_others_still_done() {
        let fx = Fixture::new("miss", &[("foo", "1.0-1"), ("bar", "2-1")]);
        let err = set_reason_in(&mut fx.handle(), false, &names(&["foo", "nope", "bar"]))
            .unwrap_err()
            .to_string();
        assert_eq!(err, "not installed: nope");
        assert_eq!(reason(&fx, "foo"), PackageReason::Depend);
        assert_eq!(reason(&fx, "bar"), PackageReason::Depend);
    }

    #[test]
    fn bad_name_touches_nothing() {
        let fx = Fixture::new("bad", &[("foo", "1.0-1")]);
        let err = set_reason_in(&mut fx.handle(), false, &names(&["foo", "--noconfirm"]));
        assert!(err.is_err());
        assert_eq!(reason(&fx, "foo"), PackageReason::Explicit);
    }

    #[test]
    fn empty_list_is_an_error() {
        let fx = Fixture::new("empty", &[]);
        assert!(set_reason_in(&mut fx.handle(), true, &[]).is_err());
    }

    #[test]
    fn lock_is_released_after() {
        let fx = Fixture::new("lock", &[("foo", "1.0-1")]);
        set_reason_in(&mut fx.handle(), false, &names(&["foo"])).unwrap();
        assert!(!fx.root.join("db/db.lck").exists());
        // Failing run must release it too.
        let _ = set_reason_in(&mut fx.handle(), false, &names(&["nope"]));
        assert!(!fx.root.join("db/db.lck").exists());
    }

    #[test]
    fn held_lock_is_an_error() {
        let fx = Fixture::new("held", &[("foo", "1.0-1")]);
        fs::write(fx.root.join("db/db.lck"), "").unwrap();
        let err = set_reason_in(&mut fx.handle(), false, &names(&["foo"])).unwrap_err();
        assert!(err.to_string().starts_with("db lock:"));
        assert_eq!(reason(&fx, "foo"), PackageReason::Explicit);
    }

    #[test]
    fn conf_line_keeps_one_line() {
        assert_eq!(
            conf_line("/etc/a.conf", "pacnew"),
            "conf /etc/a.conf.pacnew"
        );
        assert_eq!(conf_line("/etc/a\nb", "pacsave"), "conf /etc/a?b.pacsave");
    }

    #[test]
    fn flags_match_remove_options() {
        assert_eq!(flags_for(RemoveMode::Plain), TransFlag::NONE);
        let u = flags_for(RemoveMode::Unmerge);
        assert!(u.contains(TransFlag::NO_DEPS | TransFlag::NO_DEP_VERSION));
        assert!(!u.contains(TransFlag::RECURSE));
        assert!(!u.contains(TransFlag::NO_SAVE));
        let p = flags_for(RemoveMode::Prune);
        assert!(p.contains(TransFlag::RECURSE));
        assert!(!p.contains(TransFlag::NO_SAVE));
        assert!(!p.contains(TransFlag::NO_DEPS));
    }

    #[test]
    fn remove_deletes_files_and_db_entry() {
        let fx = Fixture::new("rm", &[]);
        fx.add("foo", "1.0-1", &["usr/bin/foo"], &[], false);
        remove_in(
            &mut fx.handle(),
            RemoveMode::Plain,
            &names(&["foo"]),
            &mut |_| {},
        )
        .unwrap();
        assert!(!fx.installed("foo"));
        assert!(!fx.root.join("usr/bin/foo").exists());
        assert!(!fx.root.join("db/db.lck").exists());
    }

    #[test]
    fn unknown_name_aborts_before_removing_anything() {
        let fx = Fixture::new("rmmiss", &[]);
        fx.add("foo", "1.0-1", &["usr/bin/foo"], &[], false);
        let err = remove_in(
            &mut fx.handle(),
            RemoveMode::Plain,
            &names(&["foo", "nope"]),
            &mut |_| {},
        )
        .unwrap_err()
        .to_string();
        assert_eq!(err, "not installed: nope");
        assert!(fx.installed("foo"));
        assert!(fx.root.join("usr/bin/foo").exists());
        assert!(!fx.root.join("db/db.lck").exists());
    }

    #[test]
    fn plain_refuses_needed_package_unmerge_does_not() {
        let fx = Fixture::new("rmdep", &[]);
        fx.add("lib", "1-1", &["usr/lib/lib"], &[], false);
        fx.add("app", "1-1", &["usr/bin/app"], &["lib"], false);

        let err = remove_in(
            &mut fx.handle(),
            RemoveMode::Plain,
            &names(&["lib"]),
            &mut |_| {},
        )
        .unwrap_err()
        .to_string();
        assert!(err.starts_with("unsatisfied:"), "{}", err);
        assert!(fx.installed("lib"));

        remove_in(
            &mut fx.handle(),
            RemoveMode::Unmerge,
            &names(&["lib"]),
            &mut |_| {},
        )
        .unwrap();
        assert!(!fx.installed("lib"));
        assert!(fx.installed("app"));
    }

    #[test]
    fn prune_takes_unneeded_deps_but_not_explicit_ones() {
        let fx = Fixture::new("rmprune", &[]);
        fx.add("dep", "1-1", &["usr/lib/dep"], &[], true);
        fx.add("keep", "1-1", &["usr/lib/keep"], &[], false);
        fx.add("app", "1-1", &["usr/bin/app"], &["dep", "keep"], false);
        remove_in(
            &mut fx.handle(),
            RemoveMode::Prune,
            &names(&["app"]),
            &mut |_| {},
        )
        .unwrap();
        assert!(!fx.installed("app"));
        assert!(!fx.installed("dep"));
        assert!(fx.installed("keep"));
    }

    #[test]
    fn remove_rejects_bad_names_and_empty_list() {
        let fx = Fixture::new("rmbad", &[]);
        fx.add("foo", "1.0-1", &["usr/bin/foo"], &[], false);
        assert!(
            remove_in(
                &mut fx.handle(),
                RemoveMode::Plain,
                &names(&["--nodeps"]),
                &mut |_| {}
            )
            .is_err()
        );
        assert!(remove_in(&mut fx.handle(), RemoveMode::Plain, &[], &mut |_| {}).is_err());
        assert!(fx.installed("foo"));
    }

    #[test]
    fn sync_pulls_a_file_repo() {
        let fx = Fixture::new("sync", &[]);
        fs::create_dir_all(fx.root.join("db/sync")).unwrap();
        // Tiny repo db served over file://; needs `tar` (always on Arch).
        let repo = fx.root.join("repo");
        let entry = repo.join("src/foo-1.0-1");
        fs::create_dir_all(&entry).unwrap();
        fs::write(entry.join("desc"), "%NAME%\nfoo\n\n%VERSION%\n1.0-1\n\n").unwrap();
        let st = std::process::Command::new("tar")
            .arg("-czf")
            .arg(repo.join("test.db"))
            .arg("-C")
            .arg(repo.join("src"))
            .arg("foo-1.0-1")
            .status()
            .unwrap();
        assert!(st.success());

        let url = format!("file://{}", repo.display());
        let handle = || {
            let mut h = fx.handle();
            h.register_syncdb_mut("test", SigLevel::NONE)
                .unwrap()
                .add_server(url.clone())
                .unwrap();
            h
        };
        sync_in(&mut handle(), false).unwrap();
        assert!(fx.root.join("db/sync/test.db").exists());
        assert!(!fx.root.join("db/db.lck").exists());
        // New handle: proves the db really landed on disk.
        assert!(handle().syncdbs().iter().any(|d| d.pkg("foo").is_ok()));
        // -Syy path works too.
        sync_in(&mut handle(), true).unwrap();
    }

    /// Serves `body` on 127.0.0.1 for every GET. With `need_ua` a request
    /// without a User-Agent header gets a 403 and an HTML page, like a
    /// mirror behind a firewall. Returns the port.
    fn serve_db(body: Vec<u8>, need_ua: bool) -> u16 {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                let mut req = Vec::new();
                let mut buf = [0u8; 1024];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&req).to_lowercase();
                let has_ua = head.lines().any(|l| l.starts_with("user-agent:"));
                let (status, payload): (&str, Vec<u8>) = if need_ua && !has_ua {
                    ("403 Forbidden", b"<html>blocked</html>".to_vec())
                } else {
                    ("200 OK", body.clone())
                };
                let _ = write!(
                    s,
                    "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    status,
                    payload.len()
                );
                let _ = s.write_all(&payload);
            }
        });
        port
    }

    #[test]
    fn a_mirror_that_wants_a_user_agent_gets_ours() {
        let fx = Fixture::new("ua", &[]);
        fs::create_dir_all(fx.root.join("db/sync")).unwrap();
        let repo = fx.root.join("repo");
        let entry = repo.join("src/foo-1.0-1");
        fs::create_dir_all(&entry).unwrap();
        fs::write(entry.join("desc"), "%NAME%\nfoo\n\n%VERSION%\n1.0-1\n\n").unwrap();
        let st = std::process::Command::new("tar")
            .arg("-czf")
            .arg(repo.join("test.db"))
            .arg("-C")
            .arg(repo.join("src"))
            .arg("foo-1.0-1")
            .status()
            .unwrap();
        assert!(st.success());
        let port = serve_db(fs::read(repo.join("test.db")).unwrap(), true);
        let url = format!("http://127.0.0.1:{}", port);
        let sync = || {
            let mut h = fx.handle();
            h.register_syncdb_mut("test", SigLevel::NONE)
                .unwrap()
                .add_server(url.clone())
                .unwrap();
            let _ = sync_in(&mut h, true);
        };
        let db = fx.root.join("db/sync/test.db");

        // Without the variable the mirror says 403 and no db lands.
        // SAFETY: only this test touches HTTP_USER_AGENT.
        unsafe { std::env::remove_var("HTTP_USER_AGENT") };
        sync();
        assert!(!db.exists(), "the strict mirror should have refused");

        // With the helper's own User-Agent (what clean_env sets) it works.
        unsafe { std::env::set_var("HTTP_USER_AGENT", crate::helper::guard::user_agent()) };
        sync();
        assert!(db.exists(), "the db should arrive with a User-Agent");
    }

    #[test]
    fn sync_with_held_lock_is_an_error() {
        let fx = Fixture::new("synclock", &[]);
        fs::write(fx.root.join("db/db.lck"), "").unwrap();
        let err = sync_in(&mut fx.handle(), false).unwrap_err();
        assert!(err.to_string().starts_with("db lock:"));
    }

    /// Local `file://` repo "test" with `foo-1.0-1` (owns usr/bin/foo).
    /// Needs `tar`, `sha256sum`, `md5sum` (coreutils/Arch base).
    fn make_repo(fx: &Fixture) -> String {
        use std::process::Command;
        let run = |cmd: &str| -> String {
            let o = Command::new("sh").arg("-c").arg(cmd).output().unwrap();
            assert!(o.status.success(), "{}", cmd);
            String::from_utf8(o.stdout).unwrap()
        };
        let repo = fx.root.join("repo");
        let src = fx.root.join("pkgsrc");
        let dbsrc = fx.root.join("dbsrc/foo-1.0-1");
        fs::create_dir_all(src.join("usr/bin")).unwrap();
        fs::create_dir_all(&dbsrc).unwrap();
        fs::write(src.join("usr/bin/foo"), "x").unwrap();
        fs::write(
            src.join(".PKGINFO"),
            "pkgname = foo\npkgver = 1.0-1\npkgdesc = t\nsize = 1\narch = any\n",
        )
        .unwrap();
        let file = "foo-1.0-1-any.pkg.tar.gz";
        let pkg = repo.join(file);
        fs::create_dir_all(&repo).unwrap();
        run(&format!(
            "tar -czf {} -C {} .PKGINFO usr",
            pkg.display(),
            src.display()
        ));
        let sum = |tool: &str| {
            run(&format!("{} {}", tool, pkg.display()))
                .split_whitespace()
                .next()
                .unwrap()
                .to_string()
        };
        let size = fs::metadata(&pkg).unwrap().len();
        fs::write(
            dbsrc.join("desc"),
            format!(
                "%FILENAME%\n{}\n\n%NAME%\nfoo\n\n%VERSION%\n1.0-1\n\n%ARCH%\nany\n\n\
                 %CSIZE%\n{}\n\n%ISIZE%\n1\n\n%MD5SUM%\n{}\n\n%SHA256SUM%\n{}\n\n",
                file,
                size,
                sum("md5sum"),
                sum("sha256sum")
            ),
        )
        .unwrap();
        run(&format!(
            "tar -czf {} -C {} foo-1.0-1",
            repo.join("test.db").display(),
            fx.root.join("dbsrc").display()
        ));
        format!("file://{}", repo.display())
    }

    /// Handle with repo "test" registered and a private cache dir.
    fn repo_handle(fx: &Fixture, url: &str) -> Alpm {
        let cache = fx.root.join("cache");
        fs::create_dir_all(&cache).unwrap();
        let mut h = fx.handle();
        h.add_cachedir(cache.to_str().unwrap().to_string()).unwrap();
        h.register_syncdb_mut("test", SigLevel::NONE)
            .unwrap()
            .add_server(url.to_string())
            .unwrap();
        h
    }

    #[test]
    fn install_unknown_target_aborts_and_unlocks() {
        let fx = Fixture::new("inmiss", &[]);
        let err = install_in(
            &mut fx.handle(),
            &names(&["nope"]),
            false,
            false,
            &mut |_| {},
        )
        .unwrap_err()
        .to_string();
        assert_eq!(err, "target not found: nope");
        assert!(!fx.root.join("db/db.lck").exists());
    }

    #[test]
    fn install_rejects_bad_names_and_empty_list() {
        let fx = Fixture::new("inbad", &[]);
        assert!(
            install_in(
                &mut fx.handle(),
                &names(&["--noconfirm"]),
                false,
                false,
                &mut |_| {}
            )
            .is_err()
        );
        assert!(install_in(&mut fx.handle(), &[], false, false, &mut |_| {}).is_err());
        assert!(!fx.root.join("db/db.lck").exists());
    }

    #[test]
    fn install_with_held_lock_is_an_error() {
        let fx = Fixture::new("inlock", &[]);
        fs::write(fx.root.join("db/db.lck"), "").unwrap();
        let err = install_in(
            &mut fx.handle(),
            &names(&["foo"]),
            false,
            false,
            &mut |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().starts_with("db lock:"));
    }

    #[test]
    fn install_pinned_to_the_wrong_repo_is_not_found() {
        let fx = Fixture::new("inrepo", &[]);
        let url = make_repo(&fx);
        sync_in(&mut repo_handle(&fx, &url), false).unwrap();
        let err = install_in(
            &mut repo_handle(&fx, &url),
            &names(&["other/foo"]),
            false,
            false,
            &mut |_| {},
        )
        .unwrap_err()
        .to_string();
        assert_eq!(err, "target not found: other/foo");
        assert!(!fx.installed("foo"));
    }

    #[test]
    fn install_from_file_repo() {
        let fx = Fixture::new("inok", &[]);
        let url = make_repo(&fx);
        sync_in(&mut repo_handle(&fx, &url), false).unwrap();
        // `test/foo` and bare `foo` both resolve.
        install_in(
            &mut repo_handle(&fx, &url),
            &names(&["test/foo"]),
            false,
            false,
            &mut |_| {},
        )
        .unwrap();
        assert!(fx.installed("foo"));
        assert!(fx.root.join("usr/bin/foo").exists());
        assert_eq!(reason(&fx, "foo"), PackageReason::Explicit);
        assert!(!fx.root.join("db/db.lck").exists());
    }

    #[test]
    fn install_local_file() {
        let fx = Fixture::new("localpkg", &[]);
        make_repo(&fx);
        let file = fx.root.join("repo/foo-1.0-1-any.pkg.tar.gz");
        install_files_in(
            &mut fx.handle(),
            &[file],
            SigLevel::NONE,
            FileOpts::default(),
            &mut |_| {},
        )
        .unwrap();
        assert!(fx.installed("foo"));
        assert!(fx.root.join("usr/bin/foo").exists());
        assert_eq!(reason(&fx, "foo"), PackageReason::Explicit);
        assert!(!fx.root.join("db/db.lck").exists());
    }

    #[test]
    fn install_local_garbage_is_an_error_and_unlocks() {
        let fx = Fixture::new("localbad", &[]);
        // Named like a staged copy: "<n>-<original>".
        let junk = fx.root.join("1-junk.pkg");
        fs::write(&junk, "not a package").unwrap();
        let err = install_files_in(
            &mut fx.handle(),
            &[junk],
            SigLevel::NONE,
            FileOpts::default(),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().starts_with("junk.pkg:"), "{}", err);
        assert!(!fx.root.join("db/db.lck").exists());
        assert!(
            install_files_in(
                &mut fx.handle(),
                &[],
                SigLevel::NONE,
                FileOpts::default(),
                &mut |_| {},
            )
            .is_err()
        );
    }

    #[test]
    fn install_local_asdeps_and_needed() {
        let fx = Fixture::new("localopts", &[]);
        make_repo(&fx);
        let file = fx.root.join("repo/foo-1.0-1-any.pkg.tar.gz");
        let opts = FileOpts {
            needed: true,
            asdeps: true,
            replace: false,
            aeforce: false,
            aenew: false,
            aekeep: false,
            nodeps: false,
        };
        install_files_in(
            &mut fx.handle(),
            &[file.clone()],
            SigLevel::NONE,
            opts,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(reason(&fx, "foo"), PackageReason::Depend);
        // Same version again with --needed: nothing to do, still success.
        install_files_in(&mut fx.handle(), &[file], SigLevel::NONE, opts, &mut |_| {}).unwrap();
        assert!(fx.installed("foo"));
        assert!(!fx.root.join("db/db.lck").exists());
    }

    #[test]
    fn only_network_errors_trigger_failover() {
        assert!(mirror_problem(
            "sync: failed to retrieve some files (failed retrieving file 'x.db' from h : Connection timed out)"
        ));
        assert!(mirror_problem("The requested URL returned error: 404"));
        assert!(!mirror_problem(
            "sync: failed to retrieve some files (blackarch: signature from \"x\" is invalid)"
        ));
        assert!(!mirror_problem("db lock: unable to lock database"));
    }

    fn v(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn hook_dirs_put_the_package_dir_first() {
        // pacman.conf expanded to /etc/pacman.d/hooks/ only: the package
        // directory must come before it, so /etc can override it.
        assert_eq!(
            hook_dir_order(&v(&["/etc/pacman.d/hooks/"])),
            v(&[
                "/usr/share/libalpm/hooks/",
                "/etc/pacman.d/hooks/",
                "/etc/portage/hooks/"
            ])
        );
        // Nothing configured at all.
        assert_eq!(
            hook_dir_order(&[]),
            v(&[
                "/usr/share/libalpm/hooks/",
                "/etc/pacman.d/hooks/",
                "/etc/portage/hooks/"
            ])
        );
    }

    #[test]
    fn hook_dirs_keep_the_configured_order() {
        // Already in pacman's order (trailing slash or not): unchanged.
        let ok = v(&[
            "/usr/share/libalpm/hooks",
            "/etc/pacman.d/hooks/",
            "/etc/portage/hooks/",
        ]);
        assert_eq!(hook_dir_order(&ok), ok);
        // A custom dir stays between the package dir and the extras.
        assert_eq!(
            hook_dir_order(&v(&["/usr/share/libalpm/hooks/", "/opt/hooks/"])),
            v(&[
                "/usr/share/libalpm/hooks/",
                "/opt/hooks/",
                "/etc/pacman.d/hooks/",
                "/etc/portage/hooks/"
            ])
        );
    }

    #[test]
    fn wire_text_is_one_safe_ascii_line() {
        assert_eq!(wire_text("a\x1b[31mb\nc"), "a?[31mb?c");
        assert_eq!(wire_text("caf\u{e9}  "), "caf?");
        assert!(wire_text(&"x".repeat(5000)).len() <= WIRE_TEXT_MAX);
        // What goes on the wire must pass the protocol's own check.
        assert!(validate::line(&format!("hook out {}", wire_text("\x07 \u{202e}evil"))).is_ok());
    }

    #[test]
    fn script_failures_are_told_from_other_errors() {
        assert!(is_script_failure("command failed to execute correctly"));
        assert!(is_script_failure(
            "Command terminated by signal 11: Segmentation fault"
        ));
        assert!(!is_script_failure("could not lock database"));
    }

    #[test]
    fn script_output_is_kept_and_sent_only_on_failure() {
        let ctx = SharedCtx::default();
        let (tx, rx) = mpsc::channel::<String>();
        ctx_begin(&ctx, "hook", "60-depmod");
        ctx_push_line(&ctx, "depmod: WARNING: could not open modules.order");
        ctx_push_line(&ctx, "   ");
        send_script_failure(&tx, &ctx, "command failed to execute correctly");
        // The buffer is consumed: a second failure repeats no old output.
        send_script_failure(&tx, &ctx, "command failed to execute correctly");
        let got: Vec<String> = rx.try_iter().collect();
        assert_eq!(
            got,
            v(&[
                "hook fail hook 60-depmod command failed to execute correctly",
                "hook out depmod: WARNING: could not open modules.order",
                "hook fail hook 60-depmod command failed to execute correctly",
            ])
        );
    }

    #[test]
    fn warnings_are_sent_once_and_pacnew_notices_skipped() {
        let ctx = SharedCtx::default();
        let (tx, rx) = mpsc::channel::<String>();
        send_warning(&tx, &ctx, "directory permissions differ on /srv/x");
        send_warning(&tx, &ctx, "directory permissions differ on /srv/x");
        send_warning(&tx, &ctx, "/etc/foo.conf installed as /etc/foo.conf.pacnew");
        let got: Vec<String> = rx.try_iter().collect();
        assert_eq!(
            got,
            v(&["hook warn directory permissions differ on /srv/x"])
        );
    }

    #[test]
    fn approvals_are_bare_and_single_use() {
        {
            let _scope = ApprovalScope;
            // Bare names may be removed; `repo/name` atoms are replacers.
            approve_removals(&v(&["extra/jack2", "jack2", "old-pkg"]));
            let a = approved_removals();
            assert_eq!(a.len(), 2);
            assert!(a.contains("jack2") && a.contains("old-pkg"));
            let r = approved_replacers();
            assert_eq!(r.len(), 1);
            assert!(r.contains("extra/jack2"));
        }
        assert!(approved_removals().is_empty());
        assert!(approved_replacers().is_empty());
    }

    #[test]
    fn libalpm_soname_break_gets_a_hint() {
        assert!(libalpm_hint(&v(&["libalpm.so=16-64"])).is_some());
        assert!(libalpm_hint(&v(&["glibc>=2.40", "libalpm.so=17-64"])).is_some());
        assert!(libalpm_hint(&v(&["libalpmfoo", "glibc"])).is_none());
        assert!(libalpm_hint(&[]).is_none());
    }
}
