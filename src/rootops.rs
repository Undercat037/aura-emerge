//! Crate-side door to the root helper: one lazy connection per process
//! (a single sudo prompt), plus "pinning" of files before they go to
//! root.

use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Mutex;

use crate::helper::client::{Client, ClientError};
use crate::helper::sha256;
use crate::helper::validate::{self, FileOpts};

/// Process-wide helper: one sudo prompt, safe across worker threads
/// (parallel --jobs / --jobsa).
static HELPER: Mutex<Option<Client>> = Mutex::new(None);

/// Runs `f` on the shared helper, starting it on first use. A dead
/// connection is dropped, so the next call starts a fresh helper.
pub(crate) fn with_helper<T>(
    f: impl FnOnce(&mut Client) -> Result<T, ClientError>,
) -> Result<T, ClientError> {
    let mut slot = HELPER.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_none() {
        // Jobs footer redraw would stomp the sudo password prompt.
        crate::progress::status_break();
        let started = Client::start();
        crate::progress::status_resume();
        let mut c = started?;
        push_session_opts(&mut c)?;
        *slot = Some(c);
    }
    let r = match slot.as_mut() {
        Some(c) => f(c),
        None => Err(ClientError::Broken),
    };
    let dead = match &r {
        Err(ClientError::Broken) => true,
        Err(ClientError::Proto(e)) => e.is_fatal(),
        _ => false,
    };
    if dead {
        *slot = None;
    }
    // `.pacnew` / `.pacsave` files the call left behind.
    crate::helper::client::report_conf_files();
    r
}

/// Real-root start: spawn the helper directly (we are root, so there is
/// no sudo prompt) and park it in the process-wide slot. Call right
/// before `privdrop::become_user`; the helper keeps its root, the
/// frontend does not.
pub(crate) fn preopen_as_root(uid: u32, gid: u32) -> Result<(), ClientError> {
    let mut c = Client::start_direct(uid, gid)?;
    push_session_opts(&mut c)?;
    *HELPER.lock().unwrap_or_else(|e| e.into_inner()) = Some(c);
    Ok(())
}

/// Session-scoped options pushed once per fresh helper: the one-time
/// `UNMASK` atoms (frontend env variable), so the helper's mask gate
/// sees the same exceptions the frontend does. Errors here surface
/// like any other helper failure; the next call starts a fresh helper.
fn push_session_opts(c: &mut Client) -> Result<(), ClientError> {
    let atoms: Vec<String> = crate::mask::env_unmask_entries()
        .iter()
        .map(|(repo, pattern)| match repo {
            Some(r) => format!("{}/{}", r, pattern),
            None => pattern.clone(),
        })
        .collect();
    if !atoms.is_empty() {
        c.set_unmask(&atoms)?;
    }
    Ok(())
}

/// A file as it was when it got audited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Pinned {
    pub(crate) path: String,
    pub(crate) sha256: String,
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, msg.to_string())
}

/// Never follows a final symlink; regular files only.
fn hash_nofollow(path: &Path) -> io::Result<String> {
    let mut f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    if !f.metadata()?.is_file() {
        return Err(invalid("not a regular file"));
    }
    sha256::of_reader(&mut f)
}

/// Absolute path (parent canonicalized, file name kept) + sha256.
pub(crate) fn pin(files: &[String]) -> io::Result<Vec<Pinned>> {
    files
        .iter()
        .map(|t| {
            let p = Path::new(t);
            let name = p.file_name().ok_or_else(|| invalid("no file name"))?;
            let dir = match p.parent() {
                Some(d) if !d.as_os_str().is_empty() => d,
                _ => Path::new("."),
            };
            let abs = fs::canonicalize(dir)?.join(name);
            let sha256 = hash_nofollow(&abs)?;
            let path = abs
                .to_str()
                .ok_or_else(|| invalid("non-utf8 path"))?
                .to_string();
            Ok(Pinned { path, sha256 })
        })
        .collect()
}

/// True when every file still hashes to what was pinned.
pub(crate) fn unchanged(pins: &[Pinned]) -> bool {
    pins.iter()
        .all(|p| hash_nofollow(Path::new(&p.path)).is_ok_and(|h| h == p.sha256))
}

pub(crate) fn specs(pins: &[Pinned]) -> Result<Vec<String>, String> {
    pins.iter()
        .map(|p| validate::spec(&p.sha256, &p.path).map_err(|r| format!("{}: {:?}", p.path, r)))
        .collect()
}

/// `-U` through the root helper.
/// `on_event` gets live `pkg`/`hook` lines (pass `&mut |_| {}` if quiet).
pub(crate) fn install_files(
    pins: &[Pinned],
    opts: FileOpts,
    on_event: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let lines = specs(pins)?;
    with_helper(|c| c.install_files(opts, &lines, on_event)).map_err(|e| e.to_string())
}

/// Publish already-installed, audited packages into a local repo
/// (aurutils style) through the root helper.
/// `on_event` gets live `repo <name> add|drop|db …` lines.
pub(crate) fn repo_add(
    pins: &[Pinned],
    repo: crate::helper::validate::LocalRepo,
    on_event: &mut dyn FnMut(&str),
) -> Result<(), String> {
    if pins.is_empty() {
        return Ok(());
    }
    let lines = specs(pins)?;
    with_helper(|c| c.repo_add(repo, &lines, on_event)).map_err(|e| e.to_string())
}

/// Ensure empty local-repo databases exist (idempotent). Safe to call
/// before the user includes `ae-repos.conf` in pacman.conf.
pub(crate) fn repo_ensure(on_event: &mut dyn FnMut(&str)) -> Result<(), String> {
    with_helper(|c| c.repo_ensure(on_event)).map_err(|e| e.to_string())
}

/// Drop packages from `ae-aur` / `ae-abs` / `ae-local` after unmerge or
/// `--localrepo-clean`.
pub(crate) fn repo_remove(names: &[String], on_event: &mut dyn FnMut(&str)) -> Result<(), String> {
    if names.is_empty() {
        return Ok(());
    }
    with_helper(|c| c.repo_remove(names, on_event)).map_err(|e| e.to_string())
}

/// `--jobs` > 1 = that many parallel downloads; default keeps pacman.conf.
fn set_dl_jobs(c: &mut Client) -> Result<(), ClientError> {
    let j = crate::runtime::get().jobsr;
    if j > 1 {
        c.set_jobs(j.min(64))?;
    }
    Ok(())
}

/// `-S` through the root helper (libalpm transaction).
/// `on_event` gets live `pkg start|done` and `hook …` lines.
pub(crate) fn install(
    names: &[String],
    needed: bool,
    on_event: &mut dyn FnMut(&str),
) -> Result<(), String> {
    install_ex(names, needed, false, false, on_event)
}

/// Like `install`, with pacman `-w` style download-only and/or `-dd`
/// (`nodeps`: no dependency resolution, targets only).
pub(crate) fn install_ex(
    names: &[String],
    needed: bool,
    download_only: bool,
    nodeps: bool,
    on_event: &mut dyn FnMut(&str),
) -> Result<(), String> {
    if names.is_empty() {
        return Ok(());
    }
    with_helper(|c| {
        set_dl_jobs(c)?;
        c.install(names, needed, download_only, nodeps, on_event)
    })
    .map_err(|e| e.to_string())
}

/// Starts the helper now if it is not running yet, so the (single) sudo
/// prompt is answered before the caller draws anything it wants to
/// rewrite in place: the password prompt and the Enter that follows
/// scroll the terminal and break cursor-relative redraws.
pub(crate) fn ensure_helper() -> Result<(), String> {
    with_helper(|_| Ok(())).map_err(|e| e.to_string())
}

/// Refresh sync dbs (`-Sy` / `-Syy` when force).
pub(crate) fn sync(force: bool, on_event: &mut dyn FnMut(&str)) -> Result<(), String> {
    with_helper(|c| c.sync(force, on_event)).map_err(|e| e.to_string())
}

/// Official sysupgrade (`-Su`); `ignore` is holdback list.
/// `opts` carries AE Force flags for unowned file conflicts (same as `-U`).
pub(crate) fn sysupgrade(
    ignore: &[String],
    opts: crate::helper::validate::FileOpts,
    on_event: &mut dyn FnMut(&str),
) -> Result<(), String> {
    with_helper(|c| {
        set_dl_jobs(c)?;
        c.sysupgrade(ignore, opts, on_event)
    })
    .map_err(|e| e.to_string())
}

/// Remove installed packages through the helper.
/// `on_event` gets live `pkg`/`hook` lines (pass `&mut |_| {}` if quiet).
pub(crate) fn remove(
    mode: crate::helper::validate::RemoveMode,
    names: &[String],
    on_event: &mut dyn FnMut(&str),
) -> Result<(), String> {
    if names.is_empty() {
        return Ok(());
    }
    // pacman.conf HoldPkg: every removal path ends here.
    crate::hold::confirm_holdpkg(names)?;
    with_helper(|c| c.remove(mode, names, on_event)).map_err(|e| e.to_string())
}

/// Approves removals for the next helper request: installed package
/// names that may be removed inside that one transaction (conflicts,
/// `replaces=`) and `repo/name` atoms of approved replacers. The helper
/// takes the whole list as the new approval and forgets it when the
/// request ends. HoldPkg is confirmed by the caller
/// (`packages::approve_blockers`).
pub(crate) fn approve_confirmed(names: &[String]) -> Result<(), String> {
    if names.is_empty() {
        return Ok(());
    }
    with_helper(|c| c.approve_removals(names)).map_err(|e| e.to_string())
}

/// `-D --asexplicit` / `--asdeps`.
pub(crate) fn set_reason(explicit: bool, names: &[String]) -> Result<(), String> {
    if names.is_empty() {
        return Ok(());
    }
    with_helper(|c| c.set_reason(explicit, names)).map_err(|e| e.to_string())
}

/// Enable / disable init services and sockets through the helper
/// (profile-switch migration). `kind` is one of `validate::INIT_KINDS`.
pub(crate) fn service_ctl(enable: bool, kind: &str, units: &[String]) -> Result<(), String> {
    if units.is_empty() {
        return Ok(());
    }
    with_helper(|c| c.svc_ctl(enable, kind, units)).map_err(|e| e.to_string())
}

/// Copy root-owned CacheDir archives into `dest` as the calling user.
pub(crate) fn copy_out(dest: &std::path::Path, files: &[std::path::PathBuf]) -> Result<(), String> {
    if files.is_empty() {
        return Ok(());
    }
    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };
    let dest_s = dest.to_string_lossy().into_owned();
    let specs: Vec<String> = files
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    with_helper(|c| c.copy_out(uid, gid, &dest_s, &specs)).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn tmp(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("ae-rootops-{}-{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn pin_hashes_and_unchanged_notices_edits() {
        let d = tmp("pin");
        let f = d.join("a.pkg.tar.zst");
        fs::write(&f, "abc").unwrap();
        let pins = pin(&[f.to_str().unwrap().to_string()]).unwrap();
        assert_eq!(pins[0].sha256, ABC);
        assert!(Path::new(&pins[0].path).is_absolute());
        assert!(unchanged(&pins));
        fs::write(&f, "abd").unwrap();
        assert!(!unchanged(&pins));
        fs::remove_file(&f).unwrap();
        assert!(!unchanged(&pins));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn pin_refuses_symlink_dir_and_missing() {
        let d = tmp("refuse");
        let f = d.join("a.pkg");
        fs::write(&f, "abc").unwrap();
        let l = d.join("l.pkg");
        std::os::unix::fs::symlink(&f, &l).unwrap();
        assert!(pin(&[l.to_str().unwrap().to_string()]).is_err());
        assert!(pin(&[d.to_str().unwrap().to_string()]).is_err());
        assert!(pin(&[d.join("nope.pkg").to_str().unwrap().to_string()]).is_err());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn specs_are_valid_wire_lines() {
        let d = tmp("specs");
        let f = d.join("a b.pkg");
        fs::write(&f, "abc").unwrap();
        let pins = pin(&[f.to_str().unwrap().to_string()]).unwrap();
        let lines = specs(&pins).unwrap();
        let parsed = validate::file_spec(&lines[0]).unwrap();
        assert_eq!(parsed.sha256, ABC);
        assert!(parsed.path.ends_with("/a b.pkg"));
        let _ = fs::remove_dir_all(&d);
    }
}
