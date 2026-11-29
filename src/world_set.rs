//! /etc/portage/world: explicit-install tracking, custom sets, and
//! `@world` provisioning (no -u).

use crate::theme::Themed;
use anyhow::{Context, Result, bail};
use colored::Colorize;
use std::collections::HashSet;
use std::fs;
use std::io::{self, BufRead, Write};
use std::process::{Command, Stdio};

use crate::*;

// ── cross-process state lock ────────────────────────────────────────────
// In-process Mutexes only serialize threads: two parallel `emerge` runs
// each read world (or resume/lastaction state), modify, and publish
// through a tmp+rename -- the second publish silently drops the first
// run's writes. The root helper's DB lock only spans one -S/-U/-R
// request, not the read-modify-write around it, so it doesn't help.
//
// A blocking flock on a dedicated, never-replaced lock file serializes
// every state read-modify-write; the kernel releases the lock on
// process exit, so a killed run cannot wedge the next one. The lock is
// best-effort: if the file can't be ensured/opened, state updates run
// unlocked (pre-existing behavior) rather than being refused.

const STATE_LOCK_FILE: &str = "/etc/portage/.state.lock";

/// RAII holder: the flock lives on the open fd and is released when
/// the fd is closed (drop or process exit).
pub(crate) struct StateLock {
    _file: std::fs::File,
}

/// Creates the root-owned lock file once (best-effort), like the state
/// files it protects. Never replaces or truncates an existing one.
fn ensure_state_lock_file() {
    match std::fs::symlink_metadata(STATE_LOCK_FILE) {
        Ok(md) if md.is_file() => return,
        // A symlink or dir where the lock should be is a root-owned
        // anomaly: warn and run without the lock rather than tee'ing
        // through a symlink.
        Ok(_) => {
            eprintln!(
                "{} {} is not a regular file - running without the cross-process state lock.",
                ">>> Warning:".t_yellow().bold(),
                STATE_LOCK_FILE
            );
            return;
        }
        Err(_) => {}
    }
    let _ = Command::new(SUDO_BIN)
        .args([TEE_BIN, STATE_LOCK_FILE])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Blocking exclusive flock across a state read-modify-write. Hold the
/// returned guard from the read to the publish; drop releases.
pub(crate) fn lock_state() -> Option<StateLock> {
    use std::os::unix::io::AsRawFd;
    ensure_state_lock_file();
    let file = match open_nofollow(std::path::Path::new(STATE_LOCK_FILE)) {
        Ok(f) => f,
        Err(_) => return None,
    };
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    if rc != 0 {
        return None;
    }
    Some(StateLock { _file: file })
}

// ── batch repo resolution ────────────────────────────────────────────────
// Resolves a whole package list in at most two spawns total
// (was one, sometimes two, per package -- see pkg_world_entry_from).

pub(crate) fn get_pkg_repos_batch(
    names: &[String],
) -> std::collections::HashMap<String, Option<String>> {
    let bares: Vec<String> = names
        .iter()
        .map(|n| n.split('/').next_back().unwrap_or(n).to_string())
        .collect();
    if bares.is_empty() {
        return std::collections::HashMap::new();
    }
    crate::alpm_db::repos_batch(&bares)
}

/// world entry ("repo/name", "Err/name" local, or bare "name") from an
/// already-resolved get_pkg_repos_batch lookup.
///
/// `repos` already maps `ae-aur`  `aur` (see `alpm_db::world_repo_name`),
/// so entries stay source-oriented: `aur/foo`, not `ae-aur/foo`.
pub(crate) fn pkg_world_entry_from(
    bare: &str,
    forced_prefix: Option<&str>,
    repos: &std::collections::HashMap<String, Option<String>>,
) -> String {
    // Intentional source pins (aur/abs from world or sets) always win over
    // whatever sync db currently carries the same version (e.g. chaotic-aur
    // mirroring an AUR package must not rewrite `aur/figcraft`  chaotic-…).
    if let Some(p) = forced_prefix {
        if p == "aur" || p == "abs" {
            return format!("{}/{}", p, bare);
        }
    }
    match repos.get(bare) {
        Some(Some(repo)) if repo != "None" => {
            // Keep an existing official pin when that repo still has the pkg;
            // only rewrite when the old prefix is gone / was Err/bare.
            if let Some(p) = forced_prefix {
                if p != "Err" && p == repo.as_str() {
                    return format!("{}/{}", p, bare);
                }
                // Keep an intentional official pin unless it is a meta
                // mirror (world/system) that would collide with package.mask
                // world/* — those re-resolve to the real origin in `repo`.
                if p != "Err"
                    && !crate::alpm_db::is_meta_mirror_repo(p)
                    && crate::alpm_db::sync_repo_has(p, bare)
                {
                    return format!("{}/{}", p, bare);
                }
            }
            format!("{}/{}", repo, bare)
        }
        Some(Some(_)) /* "None" = local build */ => {
            format!("{}/{}", forced_prefix.unwrap_or("Err"), bare)
        }
        _ => match forced_prefix {
            Some(p) if p != "Err" => format!("{}/{}", p, bare),
            _ => bare.to_string(),
        },
    }
}

/// Bare name  repo/source prefix from world + expanded `@sets` in world.
/// First win: explicit world line, then set membership (aur/abs preferred
/// over a later official pin so design.set `aur/figcraft` sticks).
pub(crate) fn world_origin_pins() -> std::collections::HashMap<String, String> {
    use std::collections::HashMap;
    let mut pins: HashMap<String, String> = HashMap::new();
    let mut prefer_aur_abs = |bare: String, repo: String| match pins.get(&bare) {
        Some(have) if have == "aur" || have == "abs" => {}
        _ if repo == "aur" || repo == "abs" => {
            pins.insert(bare, repo);
        }
        None => {
            pins.insert(bare, repo);
        }
        Some(_) => {}
    };
    let Ok(file) = open_nofollow(std::path::Path::new(WORLD_SET_FILE)) else {
        return pins;
    };
    let lines: Vec<String> = io::BufReader::new(file)
        .lines()
        .map_while(io::Result::ok)
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    for t in &lines {
        if let Some(set) = t.strip_prefix('@') {
            if !valid_set_name(set) {
                continue;
            }
            if let Ok(pkgs) = read_custom_set(set) {
                for p in pkgs {
                    let (bare, repo) = world_atom_repo(&p);
                    if let Some(r) = repo {
                        prefer_aur_abs(bare, r);
                    }
                }
            }
            continue;
        }
        let (bare, repo) = world_atom_repo(t);
        if let Some(r) = repo {
            prefer_aur_abs(bare, r);
        }
    }
    pins
}

// ── custom sets (/etc/portage/sets/<name>[.set], invoked as @<name>) ──────────

/// Safe set name (becomes a filesystem path under sets/).
pub(crate) fn valid_set_name(name: &str) -> bool {
    !name.is_empty()
        && name != "world"
        && name != "preserved-rebuild"
        && name != "system"
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
}

/// Where `@<name>` lives: `sets/<name>` (Portage style) or
/// `sets/<name>.set`. Both existing at once is an error rather than a
/// silent pick -- `@game-kit` would otherwise mean different things

pub(crate) fn resolve_set_path(name: &str) -> Result<String> {
    resolve_set_path_in(SETS_DIR, name)
}

fn resolve_set_path_in(dir: &str, name: &str) -> Result<String> {
    let bare = format!("{}/{}", dir, name);
    let ext = format!("{}/{}.set", dir, name);
    // symlink_metadata: a symlink counts as "exists" so the nofollow
    // open later can refuse it with its usual message.
    let is_entry = |p: &str| {
        fs::symlink_metadata(p)
            .map(|m| !m.is_dir())
            .unwrap_or(false)
    };
    match (is_entry(&bare), is_entry(&ext)) {
        (true, true) => bail!(
            "set @{} is ambiguous: both {} and {} exist - remove or rename one",
            name,
            bare,
            ext
        ),
        (true, false) => Ok(bare),
        _ => Ok(ext),
    }
}

/// Read sets/<name> or sets/<name>.set (one atom/line, # comments;
/// validate_pkg each). Lines `@other` expand nested sets (cycle-safe).
pub(crate) fn read_custom_set(name: &str) -> Result<Vec<String>> {
    let mut seen = HashSet::new();
    read_custom_set_rec(name, &mut seen)
}

fn read_custom_set_rec(name: &str, seen: &mut HashSet<String>) -> Result<Vec<String>> {
    if !seen.insert(name.to_string()) {
        eprintln!(
            "{} nested set cycle involving @{} (skipped)",
            ">>> Warning:".t_yellow().bold(),
            name
        );
        return Ok(Vec::new());
    }
    let path = resolve_set_path(name)?;

    let file = match open_nofollow(std::path::Path::new(&path)) {
        Ok(f) => f,
        Err(e) if is_symlink_open_error(&e) => {
            bail!("{} is a symlink - refusing to read", path)
        }
        Err(e) => {
            return Err(e).with_context(|| {
                format!(
                    "no such set: @{} (expected {}/{} or {}/{}.set)",
                    name, SETS_DIR, name, SETS_DIR, name
                )
            });
        }
    };

    let mut pkgs = Vec::new();
    for line in io::BufReader::new(file).lines().map_while(io::Result::ok) {
        let l = line.trim().to_string();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        if let Some(nested) = l.strip_prefix('@') {
            let nested = nested.trim();
            if nested.is_empty() || !valid_set_name(nested) {
                eprintln!(
                    ">>> Warning: invalid nested set in @{} (skipped): {}",
                    name, l
                );
                continue;
            }
            match read_custom_set_rec(nested, seen) {
                Ok(mut inner) => pkgs.append(&mut inner),
                Err(e) => eprintln!(">>> Warning: nested @{} in @{}: {:#}", nested, name, e),
            }
            continue;
        }
        if validate_pkg(&l) {
            pkgs.push(l);
        } else {
            eprintln!(">>> Warning: invalid entry in @{} (skipped): {}", name, l);
        }
    }
    Ok(pkgs)
}

/// Bare package names protected because they appear in a set listed in
/// world as `@setname` (nested expansion applied).
pub(crate) fn world_set_member_bares() -> HashSet<String> {
    let mut out = HashSet::new();
    let Ok(file) = open_nofollow(std::path::Path::new(WORLD_SET_FILE)) else {
        return out;
    };
    for line in io::BufReader::new(file).lines().map_while(io::Result::ok) {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let Some(set) = t.strip_prefix('@') else {
            continue;
        };
        if !valid_set_name(set) {
            continue;
        }
        if let Ok(pkgs) = read_custom_set(set) {
            for p in pkgs {
                let bare = p.split('/').next_back().unwrap_or(&p).to_string();
                out.insert(bare);
            }
        }
    }
    out
}

/// Bare names that stay explicit: plain world entries, members of `@sets`
/// in world, and every `package.profile` entry.
pub(crate) fn keep_explicit_names() -> HashSet<String> {
    let mut keep = world_set_member_bares();
    keep.extend(crate::profile::package_names());
    if let Ok(file) = open_nofollow(std::path::Path::new(WORLD_SET_FILE)) {
        for line in io::BufReader::new(file).lines().map_while(io::Result::ok) {
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') || t.starts_with('@') {
                continue;
            }
            keep.insert(t.split('/').next_back().unwrap_or(t).to_string());
        }
    }
    keep
}

/// `--sync-explicit`: explicit packages that are not in world, a world set
/// or package.profile become dependencies, so depclean can see them.
/// `auto` = `FEATURES="sync-explicit"` after a merge: the user switched it
/// on in make.conf, so no list and no question, one summary line. Without
/// it the packages are listed and asked about (Enter = No), also without
/// `-a`. An empty world and profile is refused either way.
pub(crate) fn sync_explicit(pretend: bool, _ask: bool, auto: bool) -> bool {
    let keep = keep_explicit_names();
    if keep.is_empty() {
        eprintln!(
            "{} --sync-explicit: world and package.profile are empty - refusing to demote everything.",
            ">>> Warning:".t_yellow().bold()
        );
        return false;
    }
    let mut demote: Vec<String> = crate::alpm_db::explicit_names()
        .into_iter()
        .filter(|n| !keep.contains(n))
        .collect();
    demote.sort();
    demote.dedup();
    if demote.is_empty() {
        if !auto {
            println!(">>> Explicit packages already match world + package.profile.");
        }
        return true;
    }
    if !auto {
        println!(
            "{} {} explicit package(s) not in world or package.profile:",
            ">>>".t_green().bold(),
            demote.len()
        );
        for n in &demote {
            println!("    {}", n);
        }
        if pretend {
            println!(">>> --pretend: nothing changed.");
            return true;
        }
        if !crate::packages::confirm_destructive("demote") {
            return true;
        }
    }
    crate::mark_asdeps(&demote);
    println!(
        "{} Marked {} package(s) as dependencies (not in world or package.profile).",
        ">>>".t_green().bold(),
        demote.len()
    );
    true
}

/// `--regen-world-from-explicit`: explicit packages outside world, world
/// sets and package.profile go into world. `-p` lists only (no sudo).
pub(crate) fn regen_world_from_explicit(pretend: bool, ask: bool) -> Result<()> {
    println!(
        "{} Seeding world from explicitly installed packages...",
        ">>>".t_green().bold()
    );
    let explicit = crate::alpm_db::explicit_names();
    if explicit.is_empty() {
        println!(">>> No explicitly installed packages found.");
        return Ok(());
    }
    // Already covered (world / @set / profile) stays as is.
    let keep = keep_explicit_names();
    let mut missing: Vec<String> = explicit.into_iter().filter(|n| !keep.contains(n)).collect();
    missing.sort();
    missing.dedup();
    if missing.is_empty() {
        println!(">>> world already covers every explicit package.");
        return Ok(());
    }
    let repos = get_pkg_repos_batch(&missing);
    println!(
        "{} {} explicit package(s) to add to world:",
        ">>>".t_green().bold(),
        missing.len()
    );
    for n in &missing {
        println!("    {}", pkg_world_entry_from(n, None, &repos));
    }
    if pretend {
        println!(">>> --pretend: nothing changed.");
        return Ok(());
    }
    if !crate::confirm_action(ask, "add") {
        return Ok(());
    }
    add_to_world_set(&missing, None)
}

/// Where `name` is listed: `world` (plain entry) and every `@set` that
/// contains it (nested sets included). For conflict messages.
pub(crate) fn origins_of(name: &str) -> Vec<String> {
    let bare = |p: &str| p.split('/').next_back().unwrap_or(p).to_string();
    let want = bare(name);
    let mut out = Vec::new();
    if let Ok(file) = open_nofollow(std::path::Path::new(WORLD_SET_FILE)) {
        let listed = io::BufReader::new(file)
            .lines()
            .map_while(io::Result::ok)
            .map(|l| l.trim().to_string())
            .any(|t| !t.is_empty() && !t.starts_with(['#', '@']) && bare(&t) == want);
        if listed {
            out.push("world".to_string());
        }
    }
    for set in list_custom_sets() {
        if let Ok(pkgs) = read_custom_set(&set)
            && pkgs.iter().any(|p| bare(p) == want)
        {
            out.push(format!("@{}", set));
        }
    }
    out
}

/// Read a --batchinstall list (same format as a custom set, any path).
/// `@set` lines expand exactly like they do inside a set file --
/// recursive, cycle-safe -- so a batch file really is just a set on
/// disk: previously `@name` passed name validation and reached the
/// plan as a literal (never-existing) package name.
pub(crate) fn read_batch_file(path: &str) -> Result<Vec<String>> {
    let file = match open_nofollow(std::path::Path::new(path)) {
        Ok(f) => f,
        Err(e) if is_symlink_open_error(&e) => {
            bail!("{} is a symlink - refusing to read", path)
        }
        Err(e) => {
            return Err(e).with_context(|| format!("could not open batch file: {}", path));
        }
    };

    // One `seen` across the whole file: a set named twice in the list
    // expands once, and cycles through nested sets stay impossible.
    let mut seen: HashSet<String> = HashSet::new();
    let mut pkgs = Vec::new();
    for line in io::BufReader::new(file).lines().map_while(io::Result::ok) {
        let l = line.trim().to_string();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        if let Some(nested) = l.strip_prefix('@') {
            let nested = nested.trim();
            if nested.is_empty() || !valid_set_name(nested) {
                eprintln!(
                    ">>> Warning: invalid nested set in {} (skipped): {}",
                    path, l
                );
                continue;
            }
            match read_custom_set_rec(nested, &mut seen) {
                Ok(mut inner) => pkgs.append(&mut inner),
                Err(e) => eprintln!(">>> Warning: nested @{} in {}: {:#}", nested, path, e),
            }
            continue;
        }
        if validate_pkg(&l) {
            pkgs.push(l);
        } else {
            eprintln!(">>> Warning: invalid entry in {} (skipped): {}", path, l);
        }
    }

    Ok(pkgs)
}

/// Bare set names under SETS_DIR, sorted (--list-sets / completion).
/// `foo` and `foo.set` both list as `foo`; names that wouldn't be a
/// valid `@name` (dotfiles, `*.tmp`, editor backups) are skipped.
pub(crate) fn list_custom_sets() -> Vec<String> {
    let mut names = Vec::new();
    if let Ok(entries) = fs::read_dir(SETS_DIR) {
        for entry in entries.flatten() {
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(true) {
                continue;
            }
            let file = entry.file_name();
            let Some(file) = file.to_str() else { continue };
            let stem = file.strip_suffix(".set").unwrap_or(file);
            if valid_set_name(stem) {
                names.push(stem.to_string());
            }
        }
    }
    names.sort();
    names.dedup();
    names
}

// ── declarative provisioning from world (bare `emerge @world`) ─────────────

/// Splits a world-style atom into (bare name, repo prefix). `Err/` and
/// `@set` entries carry no usable repo, `aur/`/`abs/`/official repos do.
fn world_atom_repo(atom: &str) -> (String, Option<String>) {
    match atom.split_once('/') {
        Some(("Err", n)) => (n.to_string(), None),
        Some((r, n)) if !n.is_empty() && !n.contains('/') => (n.to_string(), Some(r.to_string())),
        _ => (atom.to_string(), None),
    }
}

/// Drops packages `--exclude`/the mask cover, recording each in `held`.
/// Provisioning shouldn't abort over one masked entry -- it should
/// skip it and say so.
///
/// The repo for mask matching comes from the entry's own prefix when
/// it has one (`extra/nano`), else from the caller's bucket (`aur`
/// missing, `abs` missing, ...). Uses [`crate::mask::is_blocked`] so
/// `package.unmask` exceptions are honored -- a bare `mask::find` here
/// silently re-masked unmasked packages.
fn hold_back(list: &mut Vec<String>, repo: Option<&str>, held: &mut Vec<String>) {
    list.retain(|entry| {
        let (name, entry_repo) = world_atom_repo(entry);
        let repo = entry_repo.as_deref().or(repo);
        if crate::runtime::is_excluded(&name) {
            held.push(format!("{} (--exclude)", name));
            return false;
        }
        if crate::mask::is_blocked(&name, repo) {
            let entry = crate::mask::find(&name, repo);
            held.push(match entry {
                Some(e) => format!("{} (masked by {})", name, e.describe()),
                None if crate::profile::is_masked(&name, repo) => {
                    format!("{} (masked by profile)", name)
                }
                None => format!("{} (masked)", name),
            });
            return false;
        }
        true
    });
}

/// world lines -> atoms: `@set` lines are replaced by the set's members
/// (nested sets too); duplicates dropped, order kept.
fn expand_world_sets(lines: impl Iterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for l in lines {
        if let Some(set) = l.strip_prefix('@') {
            let set = set.trim();
            if !valid_set_name(set) {
                eprintln!(">>> Warning: invalid set in world (skipped): {}", l);
                continue;
            }
            match read_custom_set(set) {
                Ok(members) => {
                    for m in members {
                        if seen.insert(m.clone()) {
                            out.push(m);
                        }
                    }
                }
                Err(e) => eprintln!(">>> Warning: set @{} in world: {:#}", set, e),
            }
        } else if seen.insert(l.clone()) {
            out.push(l);
        }
    }
    out
}

/// Provision missing packages from world (bare `@world`, no -u).
/// Prefix picks the source; `abs/` is listed only; bare always resolved;
/// `Err/` only with err_install. Fixes world prefixes on success.
pub(crate) fn provision_from_world_set(
    pretend: bool,
    ask: bool,
    _verbose: bool,
    err_install: bool,
    no_sandbox: bool,
    skip_srcinfo_regen: bool,
    unshare_net_build: bool,
) -> Result<bool> {
    println!(
        "{} Provisioning system from world...",
        ">>>".t_green().bold()
    );

    let entries: Vec<String> = match open_nofollow(std::path::Path::new(WORLD_SET_FILE)) {
        Err(e) if is_symlink_open_error(&e) => {
            bail!("{} is a symlink - refusing to read", WORLD_SET_FILE);
        }
        Ok(file) => expand_world_sets(
            io::BufReader::new(file)
                .lines()
                .map_while(io::Result::ok)
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty() && !l.starts_with('#')),
        ),
        Err(_) => {
            println!(">>> world not found - nothing to provision.");
            return Ok(true);
        }
    };

    if entries.is_empty() {
        println!(">>> world is empty - nothing to provision.");
        return Ok(true);
    }

    // Already installed  skip. A name an installed package provides counts
    // too (aura-emerge-git provides aura-emerge): no blocker, nothing to do.
    let mut installed: HashSet<String> = crate::alpm_db::installed_names();
    installed.extend(crate::alpm_db::installed_providers().into_keys());

    let mut official_missing: Vec<String> = Vec::new();
    let mut aur_missing: Vec<String> = Vec::new();
    let mut abs_missing: Vec<String> = Vec::new();
    // Err/: list only unless --err-install. Bare: always retry.
    let mut err_missing: Vec<String> = Vec::new();
    let mut bare_missing: Vec<String> = Vec::new();

    for entry in &entries {
        let mut parts = entry.splitn(2, '/');
        let first = parts.next().unwrap_or("");
        let rest = parts.next();
        let (prefix, bare) = match rest {
            Some(name) => (Some(first), name.to_string()),
            None => (None, first.to_string()),
        };

        if installed.contains(&bare) {
            continue;
        }

        match prefix {
            Some("aur") => aur_missing.push(bare),
            Some("abs") => abs_missing.push(bare),
            Some("Err") => err_missing.push(bare),
            // Official entries keep their full "repo/name" form: the
            // mask check in hold_back wants the repo, and repo_install
            // prefers the qualified atom.
            Some(_official_repo) => official_missing.push(entry.clone()),
            None => bare_missing.push(bare),
        }
    }

    // Applied per source so a repo-prefixed mask entry only fires
    // against that source, and before the plan is printed.
    let mut held: Vec<String> = Vec::new();
    hold_back(&mut official_missing, None, &mut held);
    hold_back(&mut aur_missing, Some("aur"), &mut held);
    hold_back(&mut abs_missing, Some("abs"), &mut held);
    hold_back(&mut bare_missing, None, &mut held);
    hold_back(&mut err_missing, None, &mut held);
    if !held.is_empty() {
        println!(
            ">>> {} world entry(ies) held back: {}",
            held.len(),
            held.join(", ")
        );
    }

    // Bare always resolved; Err/ only with --err-install.
    let mut to_resolve: Vec<String> = bare_missing.clone();
    if err_install {
        to_resolve.extend(err_missing.iter().cloned());
    }

    // Resolve bare/Err so the plan shows real sources.
    let mut resolved_official: Vec<String> = Vec::new();
    let mut resolved_aur: Vec<String> = Vec::new();
    if !to_resolve.is_empty() {
        let (found, missing) = probe_official_split(&to_resolve);
        resolved_official = found.into_iter().map(|p| p.name).collect();
        resolved_aur = missing;
    }

    let unresolved_listed: Vec<String> = if err_install {
        Vec::new()
    } else {
        err_missing.clone()
    };

    let total = official_missing.len()
        + aur_missing.len()
        + abs_missing.len()
        + unresolved_listed.len()
        + resolved_official.len()
        + resolved_aur.len();
    if total == 0 {
        println!(
            "{} Nothing to do - every world package is already installed.",
            ">>>".t_green().bold()
        );
        return Ok(true);
    }

    // Blockers before anything is touched: libalpm's own plan for the repo
    // part, the RPC data for the AUR part, and the two against each other.
    // Listed under the plan and asked once below.
    {
        let mut repo_targets: Vec<String> = official_missing.clone();
        repo_targets.extend(resolved_official.iter().cloned());
        crate::packages::note_repo_blockers(&repo_targets);
        let mut aur_targets: Vec<String> = aur_missing.clone();
        aur_targets.extend(resolved_aur.iter().cloned());
        crate::packages::note_aur_names(&aur_targets);
    }

    println!();
    println!(
        "{}",
        "These are the packages that would be merged, in order:"
            .t_green()
            .bold()
    );
    println!();
    crate::candy::calculating_deps_done();
    println!();
    for p in official_missing.iter().chain(aur_missing.iter()) {
        println!(
            "[{} {:<4}] {}",
            "ebuild".t_green(),
            "N".t_green().bold(),
            p.t_green().bold()
        );
    }
    for p in &resolved_official {
        println!(
            "[{} {:<4}] {} (source was unresolved - found in official repos)",
            "ebuild".t_green(),
            "N".t_green().bold(),
            p.t_green().bold()
        );
    }
    for p in &resolved_aur {
        println!(
            "[{} {:<4}] {} (source was unresolved - will try the AUR)",
            "ebuild".t_green(),
            "N".t_cyan().bold(),
            p.t_cyan().bold()
        );
    }
    for p in &abs_missing {
        println!(
            "[{} {:<4}] {} (built from ABS - needs `emerge {} --abs`)",
            "ebuild".t_green(),
            "N".t_yellow().bold(),
            p.t_yellow().bold(),
            p
        );
    }
    for p in &unresolved_listed {
        println!(
            "[{} {:<4}] {} (installed from an unknown source - retry with --err-install, or install manually)",
            "ebuild".t_green(),
            "N".t_red().bold(),
            p.t_red().bold()
        );
    }
    if let Some((pairs, incoming)) = crate::conflict::take_planned() {
        crate::conflict::print_planned(&pairs, &incoming, &crate::alpm_db::required_by);
    }
    println!();
    println!("{}: {} package(s)", "Total".bold(), total);
    println!();

    if pretend {
        return Ok(true);
    }

    // One question for the whole of world (Portage's --ask), and the one
    // about unmerging blockers: nothing is installed before both are answered.
    if !crate::packages::confirm_merge(ask) {
        return Ok(true);
    }

    let mut overall_ok = true;

    if !official_missing.is_empty() {
        println!(
            "{} Installing {} package(s) from official repos...",
            ">>>".t_green().bold(),
            official_missing.len()
        );
        let snapshot = world_installed_snapshot();
        let install_ok = crate::repo_install(&official_missing);
        reconcile_world_after_install(&snapshot);
        if !install_ok {
            overall_ok = false;
            eprintln!(">>> Warning: some official-repo package(s) failed to install.");
            if !crate::runtime::keep_going() {
                eprintln!(
                    ">>> Stopping here; pass --keep-going to continue with the rest of world."
                );
                return Ok(false);
            }
        }
    }

    if !aur_missing.is_empty() {
        println!(
            "{} Installing {} AUR package(s)...",
            ">>>".t_green().bold(),
            aur_missing.len()
        );
        // aur_install sets explicit on success; no mark_asexplicit needed.
        if !aur_install(
            &aur_missing,
            false,
            ask,
            false,
            false,
            false,
            no_sandbox,
            skip_srcinfo_regen,
            unshare_net_build,
            false,
        ) {
            overall_ok = false;
            eprintln!(">>> Warning: some AUR package(s) failed to install.");
            if !crate::runtime::keep_going() {
                eprintln!(
                    ">>> Stopping here; pass --keep-going to continue with the rest of world."
                );
                return Ok(false);
            }
        }
    }

    if !resolved_official.is_empty() {
        println!(
            "{} Installing {} previously-unresolved package(s) from official repos...",
            ">>>".t_green().bold(),
            resolved_official.len()
        );
        let snapshot = world_installed_snapshot();
        let install_ok = crate::repo_install(&resolved_official);
        reconcile_world_after_install(&snapshot);
        if install_ok {
            // Fix world prefix now that the real repo is known.
            if let Err(e) = add_to_world_set(&resolved_official, None) {
                eprintln!(
                    ">>> Warning: package(s) installed but world was not updated: {:#}",
                    e
                );
            }
        } else {
            overall_ok = false;
            eprintln!(
                ">>> Warning: some previously-unresolved package(s) failed to install from official repos."
            );
            if !crate::runtime::keep_going() {
                return Ok(false);
            }
        }
    }

    if !resolved_aur.is_empty() {
        println!(
            "{} Installing {} previously-unresolved package(s) via the AUR...",
            ">>>".t_green().bold(),
            resolved_aur.len()
        );
        if aur_install(
            &resolved_aur,
            false,
            ask,
            false,
            false,
            false,
            no_sandbox,
            skip_srcinfo_regen,
            unshare_net_build,
            false,
        ) {
            if let Err(e) = add_to_world_set(&resolved_aur, Some("aur")) {
                eprintln!(
                    ">>> Warning: package(s) installed but world was not updated: {:#}",
                    e
                );
            }
        } else {
            overall_ok = false;
            eprintln!(
                ">>> Warning: some previously-unresolved package(s) were not found anywhere \
                (neither official repos nor AUR) or failed to install."
            );
        }
    }

    if !abs_missing.is_empty() {
        eprintln!(
            "{} {} package(s) were built from ABS and can't be reproduced unattended - \
            install them yourself: `emerge <pkg> --abs`",
            " *".t_yellow().bold(),
            abs_missing.len()
        );
        for p in &abs_missing {
            eprintln!("     {}", p);
        }
    }
    if !unresolved_listed.is_empty() {
        eprintln!(
            "{} {} package(s) are installed from an unknown source - retry with \
            `--err-install` to attempt the normal official/AUR install path, or install manually.",
            " *".t_yellow().bold(),
            unresolved_listed.len()
        );
        for p in &unresolved_listed {
            eprintln!("     {}", p);
        }
    }

    Ok(overall_ok)
}

// ── world ─────────────────────────────────────────────────────────────────

/// Re-resolve repo prefixes for every world entry.
pub(crate) fn regen_world_set() -> Result<()> {
    // Read -> re-prefix -> publish must not race another run's world
    // update: the whole cycle runs under the cross-process lock.
    let _state_lock = lock_state();
    println!(
        "{} Regenerating world repository prefixes...",
        ">>>".t_green().bold()
    );

    let file = match open_nofollow(std::path::Path::new(WORLD_SET_FILE)) {
        Ok(f) => f,
        Err(e) if is_symlink_open_error(&e) => {
            bail!("{} is a symlink - refusing to modify", WORLD_SET_FILE);
        }
        Err(e) => {
            return Err(e).with_context(|| format!("cannot open {}", WORLD_SET_FILE));
        }
    };

    let entries: Vec<String> = io::BufReader::new(file)
        .lines()
        .map_while(io::Result::ok)
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();

    let bares: Vec<String> = entries
        .iter()
        .map(|e| e.split('/').next_back().unwrap_or(e).to_string())
        .collect();
    let repos = get_pkg_repos_batch(&bares);

    let mut updated: Vec<String> = Vec::new();
    let mut changed = 0usize;

    // Pins from @sets in world (e.g. design.set `aur/figcraft`) override a
    // bare/Err world line so regen cannot "promote" an AUR atom into a
    // binary repo that happens to ship the same version.
    let set_pins = world_origin_pins();
    for entry in &entries {
        let bare = entry.split('/').next_back().unwrap_or(entry);
        let old_prefix = entry
            .split_once('/')
            .map(|(r, _)| r)
            .filter(|r| *r != "Err" && !r.is_empty());
        let forced = set_pins.get(bare).map(|s| s.as_str()).or(old_prefix);
        let new_entry = pkg_world_entry_from(bare, forced, &repos);
        if &new_entry != entry {
            println!("  {} -> {}", entry, new_entry);
            changed += 1;
        }
        updated.push(new_entry);
    }

    if changed == 0 {
        println!("{} world is already up to date.", ">>>".t_green().bold());
        return Ok(());
    }

    updated.sort();
    write_world_set(&updated)?;
    println!(
        "{} world updated ({} entries changed).",
        ">>>".t_green().bold(),
        changed
    );
    Ok(())
}

/// Re-resolve prefixes in a custom set. sort=true also alphabetizes
/// (drops comments/blank-line grouping).
pub(crate) fn regen_set(name: &str, sort: bool) -> Result<()> {
    println!(
        "{} Regenerating prefixes for @{}...",
        ">>>".t_green().bold(),
        name
    );

    let path = resolve_set_path(name)?;
    let file = match open_nofollow(std::path::Path::new(&path)) {
        Ok(f) => f,
        Err(e) if is_symlink_open_error(&e) => {
            bail!("{} is a symlink - refusing to modify", path);
        }
        Err(e) => {
            return Err(e).with_context(|| {
                format!(
                    "no such set: @{} (expected {}/{} or {}/{}.set)",
                    name, SETS_DIR, name, SETS_DIR, name
                )
            });
        }
    };

    let raw_lines: Vec<String> = io::BufReader::new(file)
        .lines()
        .map_while(io::Result::ok)
        .collect();

    if raw_lines.iter().all(|l| l.trim().is_empty()) {
        println!(
            ">>> @{} is empty or does not exist ({}) - nothing to regenerate.",
            name, path
        );
        return Ok(());
    }

    // Batch-resolve every valid entry's repo up front -- one or two
    // calls for the whole set instead of one per line.
    let bares: Vec<String> = raw_lines
        .iter()
        .map(|l| l.trim())
        .filter(|t| !t.is_empty() && !t.starts_with('#') && validate_pkg(t))
        .map(|t| t.split('/').next_back().unwrap_or(t).to_string())
        .collect();
    let repos = get_pkg_repos_batch(&bares);

    let mut changed = 0usize;
    // sort=false: rewrite in place (keep comments/blanks).
    let mut rewritten: Vec<String> = Vec::new();
    // Package entries only (input for --regen-sort).
    let mut pkg_entries: Vec<String> = Vec::new();

    for raw in &raw_lines {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            rewritten.push(raw.clone());
            continue;
        }
        if !validate_pkg(trimmed) {
            eprintln!(
                ">>> Warning: invalid entry in @{} (left as-is): {}",
                name, trimmed
            );
            rewritten.push(raw.clone());
            continue;
        }

        let bare = trimmed.split('/').next_back().unwrap_or(trimmed);
        // Preserve intentional pins (aur/abs/official); same as regen_world_set.
        let old_prefix = trimmed
            .split_once('/')
            .map(|(r, _)| r)
            .filter(|r| *r != "Err" && !r.is_empty());
        let new_entry = pkg_world_entry_from(bare, old_prefix, &repos);
        if new_entry != trimmed {
            println!("  {} -> {}", trimmed, new_entry);
            changed += 1;
        }
        pkg_entries.push(new_entry.clone());
        rewritten.push(new_entry);
    }

    let out_lines: Vec<String> = if sort {
        let mut sorted = pkg_entries.clone();
        sorted.sort();
        sorted.dedup();
        let order_changed = sorted != pkg_entries;
        if changed == 0 && !order_changed {
            println!(
                "{} @{} is already up to date (sorted).",
                ">>>".t_green().bold(),
                name
            );
            return Ok(());
        }
        sorted
    } else {
        if changed == 0 {
            println!(
                "{} @{} is already up to date.",
                ">>>".t_green().bold(),
                name
            );
            return Ok(());
        }
        rewritten
    };

    let tmp = format!("{}.tmp", path);
    if !is_safe_path(&tmp) {
        bail!("{} is a symlink - refusing to write", tmp);
    }
    let _ = Command::new(SUDO_BIN).args([RM_BIN, "-f", &tmp]).status();

    let write_ok = {
        let child_proc = Command::new(SUDO_BIN)
            .arg(TEE_BIN)
            .arg(&tmp)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn();
        match child_proc {
            Ok(mut child) => {
                if let Some(mut stdin) = child.stdin.take() {
                    for line in &out_lines {
                        let _ = writeln!(stdin, "{}", line);
                    }
                }
                child.wait().map(|s| s.success()).unwrap_or(false)
            }
            Err(_) => false,
        }
    };
    if !write_ok {
        bail!("failed to write {} via sudo tee", tmp);
    }

    let status = Command::new(SUDO_BIN)
        .args([MV_BIN, &tmp, &path])
        .status()
        .context("sudo mv could not be spawned")?;
    if !status.success() {
        bail!("sudo mv failed when finalizing {}", path);
    }

    if sort {
        println!(
            "{} @{} updated ({} entries changed, re-sorted).",
            ">>>".t_green().bold(),
            name,
            changed
        );
    } else {
        println!(
            "{} @{} updated ({} entries changed).",
            ">>>".t_green().bold(),
            name,
            changed
        );
    }
    Ok(())
}

pub(crate) fn add_to_world_set(packages: &[String], forced_prefix: Option<&str>) -> Result<()> {
    if packages.is_empty() {
        return Ok(());
    }
    add_to_world_groups(&[(packages, forced_prefix)])
}

/// Record `@setname` lines in world so set members stay protected like
/// explicit world packages (nested expansion on read).
pub(crate) fn register_sets_in_world(set_names: &[String]) -> Result<()> {
    if set_names.is_empty() {
        return Ok(());
    }
    // Read -> insert -> publish under the cross-process lock.
    let _state_lock = lock_state();
    let mut current: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    match open_nofollow(std::path::Path::new(WORLD_SET_FILE)) {
        Err(e) if is_symlink_open_error(&e) => {
            bail!("{} is a symlink - refusing to read", WORLD_SET_FILE);
        }
        Ok(file) => {
            for line in io::BufReader::new(file).lines().map_while(Result::ok) {
                let trimmed = line.trim().to_string();
                if trimmed.is_empty() || !validate_pkg(&trimmed) {
                    continue;
                }
                let key = if trimmed.starts_with('@') {
                    trimmed.clone()
                } else {
                    trimmed
                        .split('/')
                        .next_back()
                        .unwrap_or(&trimmed)
                        .to_string()
                };
                current.insert(key, trimmed);
            }
        }
        Err(_) => {}
    }
    let mut changed = false;
    for name in set_names {
        let entry = if name.starts_with('@') {
            name.clone()
        } else {
            format!("@{}", name)
        };
        if !valid_set_name(entry.trim_start_matches('@')) {
            continue;
        }
        if current.insert(entry.clone(), entry).is_none() {
            changed = true;
        }
    }
    if !changed {
        return Ok(());
    }
    println!("{} Recording set(s) in world...", ">>>".t_green().bold());
    let mut sorted: Vec<String> = current.into_values().collect();
    sorted.sort();
    write_world_set(&sorted)
}

/// One read  apply every (packages, prefix) group  one write.
/// Single `>>> Adding to world...` line even when official + aur + abs
/// all need updating (avoids the double-print from sequential calls).
pub(crate) fn add_to_world_groups(groups: &[(&[String], Option<&str>)]) -> Result<()> {
    if groups.iter().all(|(pkgs, _)| pkgs.is_empty()) {
        return Ok(());
    }

    // Read -> merge -> publish under the cross-process lock: without it
    // two parallel runs each read world, add their own entries, and the
    // second publish drops the first run's writes (the helper's DB lock
    // only covers individual -S/-U requests, not this cycle).
    let _state_lock = lock_state();

    // bare name  full "repo/name" entry; `@set` lines keyed by full token
    let mut current_set: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    match open_nofollow(std::path::Path::new(WORLD_SET_FILE)) {
        Err(e) if is_symlink_open_error(&e) => {
            bail!("{} is a symlink - refusing to read", WORLD_SET_FILE);
        }
        Ok(file) => {
            for line in io::BufReader::new(file).lines().map_while(Result::ok) {
                let trimmed = line.trim().to_string();
                if trimmed.is_empty() || !validate_pkg(&trimmed) {
                    continue;
                }
                let key = if trimmed.starts_with('@') {
                    trimmed.clone()
                } else {
                    trimmed
                        .split('/')
                        .next_back()
                        .unwrap_or(&trimmed)
                        .to_string()
                };
                current_set.insert(key, trimmed);
            }
        }
        Err(_) => {}
    }

    let mut all_bares: Vec<String> = Vec::new();
    for (packages, _) in groups {
        for pkg in *packages {
            all_bares.push(pkg.split('/').next_back().unwrap_or(pkg).to_string());
        }
    }
    let repos = get_pkg_repos_batch(&all_bares);

    let mut changed = false;
    for (packages, forced_prefix) in groups {
        for pkg in *packages {
            let bare = pkg.split('/').next_back().unwrap_or(pkg).to_string();
            let entry = pkg_world_entry_from(&bare, *forced_prefix, &repos);
            // Overwrite so stale prefixes get corrected.
            let stale = current_set.get(&bare).map(|e| e != &entry).unwrap_or(true);
            if stale {
                current_set.insert(bare, entry);
                changed = true;
            }
        }
    }

    if !changed {
        return Ok(());
    }

    println!("{} Adding to world...", ">>>".t_green().bold());

    let mut sorted: Vec<String> = current_set.into_values().collect();
    sorted.sort();
    write_world_set(&sorted)
}

// Conflict-removal reconciliation
//
// Detection removes the package from world if it was removed while resolving a conflict.

fn installed_bare_names() -> HashSet<String> {
    crate::alpm_db::installed_names()
}

/// Call before a `-S` that might conflict-remove another
/// installed package. Cheap: two reads, no writes.
pub(crate) fn world_installed_snapshot() -> HashSet<String> {
    let world_bare: HashSet<String> = match open_nofollow(std::path::Path::new(WORLD_SET_FILE)) {
        Ok(file) => io::BufReader::new(file)
            .lines()
            .map_while(Result::ok)
            .map(|l| l.trim().split('/').next_back().unwrap_or("").to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        Err(_) => return HashSet::new(),
    };
    let installed = installed_bare_names();
    world_bare.intersection(&installed).cloned().collect()
}

/// Call after that same `-S` with the snapshot from before it.
/// Anything that was installed then and isn't now got removed by
/// the transaction, not us -- untrack it. Best-effort; never fails the caller.
pub(crate) fn reconcile_world_after_install(before: &HashSet<String>) {
    if before.is_empty() {
        return;
    }
    let installed_after = installed_bare_names();
    let vanished: Vec<String> = before
        .iter()
        .filter(|name| !installed_after.contains(*name))
        .cloned()
        .collect();
    if vanished.is_empty() {
        return;
    }
    println!(
        "{} removed {} as conflicting - dropping from world too: {}",
        ">>>".t_yellow().bold(),
        vanished.len(),
        vanished.join(", ")
    );
    if let Err(e) = remove_from_world_set(&vanished) {
        eprintln!(
            ">>> Warning: conflict-removed package(s) but world was not updated: {:#}",
            e
        );
    }
}

pub(crate) fn remove_from_world_set(packages: &[String]) -> Result<()> {
    println!(">>> Removing from world...");

    // Read -> remove -> publish under the cross-process lock (see
    // add_to_world_groups).
    let _state_lock = lock_state();

    let mut current_set: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    match open_nofollow(std::path::Path::new(WORLD_SET_FILE)) {
        Err(e) if is_symlink_open_error(&e) => {
            bail!("{} is a symlink - refusing to read", WORLD_SET_FILE);
        }
        Ok(file) => {
            for line in io::BufReader::new(file).lines().map_while(Result::ok) {
                let trimmed = line.trim().to_string();
                if !trimmed.is_empty() && validate_pkg(&trimmed) {
                    let bare = trimmed
                        .split('/')
                        .next_back()
                        .unwrap_or(&trimmed)
                        .to_string();
                    current_set.insert(bare, trimmed);
                }
            }
        }
        Err(_) => {}
    }

    let mut changed = false;
    for pkg in packages {
        let bare = pkg.split('/').next_back().unwrap_or(pkg).to_string();
        if current_set.remove(&bare).is_some() {
            changed = true;
        }
    }

    if !changed {
        return Ok(());
    }

    let mut sorted: Vec<String> = current_set.into_values().collect();
    sorted.sort();
    write_world_set(&sorted)
}

// --resume: argv of the last non-pretend install; cleared on success.

/// Save resume argv (best-effort; failure must not abort the real op).
pub(crate) fn save_resume_state(args: &[String]) {
    // Publishes through tmp+rename; the lock keeps two runs' saves from
    // interleaving their tmp files and mv steps.
    let _state_lock = lock_state();
    if !is_safe_path(RESUME_TMP) || !is_safe_path(RESUME_FILE) {
        eprintln!(">>> Warning: refusing to save resume state - symlink detected");
        return;
    }

    let _ = Command::new(SUDO_BIN)
        .args([RM_BIN, "-f", RESUME_TMP])
        .status();

    let child_proc = Command::new(SUDO_BIN)
        .arg(TEE_BIN)
        .arg(RESUME_TMP)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn();

    let write_ok = match child_proc {
        Ok(mut child) => {
            if let Some(mut stdin) = child.stdin.take() {
                for a in args {
                    let _ = writeln!(stdin, "{}", a);
                }
            }
            child.wait().map(|s| s.success()).unwrap_or(false)
        }
        Err(_) => false,
    };

    if !write_ok {
        eprintln!(">>> Warning: failed to save resume state");
        return;
    }

    let _ = Command::new(SUDO_BIN)
        .args([MV_BIN, RESUME_TMP, RESUME_FILE])
        .status();
}

/// Clear resume state after a fully successful operation.
pub(crate) fn clear_resume_state() {
    let _state_lock = lock_state();
    let _ = Command::new(SUDO_BIN)
        .args([RM_BIN, "-f", RESUME_FILE])
        .status();
}

/// Load resume argv, if any.
pub(crate) fn load_resume_state() -> Option<Vec<String>> {
    let file = match open_nofollow(std::path::Path::new(RESUME_FILE)) {
        Ok(f) => f,
        Err(_) => return None,
    };
    let lines: Vec<String> = io::BufReader::new(file)
        .lines()
        .map_while(io::Result::ok)
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() { None } else { Some(lines) }
}

// --undo: one step of install/unmerge history (no version snapshot for -u).

pub(crate) enum LastAction {
    Install,
    Unmerge,
    Update,
    /// `--depclean`: packages that went as unneeded dependencies.
    Depclean,
}

impl LastAction {
    fn tag(&self) -> &'static str {
        match self {
            LastAction::Install => "install",
            LastAction::Unmerge => "unmerge",
            LastAction::Update => "update",
            LastAction::Depclean => "depclean",
        }
    }
}

/// Save undo state (best-effort).
pub(crate) fn save_last_action(kind: LastAction, atoms: &[String]) {
    save_last_action_with(kind, atoms, &[]);
}

const CONFLICT_TAG: &str = "conflict:";
const CONFLICT_WORLD_TAG: &str = "conflict-world:";
/// `ver:<name> <version>`: what a depclean removed, for the undo report.
const VERSION_TAG: &str = "ver:";

/// Same, plus packages removed by conflict resolution (name, in world).
pub(crate) fn save_last_action_with(
    kind: LastAction,
    atoms: &[String],
    conflicts: &[(String, bool)],
) {
    save_state(kind, atoms, conflicts, &[]);
}

/// Same, plus the version each package had (name, version).
pub(crate) fn save_last_action_versions(
    kind: LastAction,
    atoms: &[String],
    versions: &[(String, String)],
) {
    save_state(kind, atoms, &[], versions);
}

fn save_state(
    kind: LastAction,
    atoms: &[String],
    conflicts: &[(String, bool)],
    versions: &[(String, String)],
) {
    if atoms.is_empty() {
        return;
    }
    // Same tmp+rename publish as the resume state -- same lock.
    let _state_lock = lock_state();
    if !is_safe_path(LASTACTION_TMP) || !is_safe_path(LASTACTION_FILE) {
        eprintln!(">>> Warning: refusing to save undo state - symlink detected");
        return;
    }

    let _ = Command::new(SUDO_BIN)
        .args([RM_BIN, "-f", LASTACTION_TMP])
        .status();

    let child_proc = Command::new(SUDO_BIN)
        .arg(TEE_BIN)
        .arg(LASTACTION_TMP)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn();

    let write_ok = match child_proc {
        Ok(mut child) => {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = writeln!(stdin, "{}", kind.tag());
                for a in atoms {
                    let _ = writeln!(stdin, "{}", a);
                }
                for (n, w) in conflicts {
                    let tag = if *w { CONFLICT_WORLD_TAG } else { CONFLICT_TAG };
                    let _ = writeln!(stdin, "{}{}", tag, n);
                }
                for (n, v) in versions {
                    let _ = writeln!(stdin, "{}{} {}", VERSION_TAG, n, v);
                }
            }
            child.wait().map(|s| s.success()).unwrap_or(false)
        }
        Err(_) => false,
    };

    if !write_ok {
        eprintln!(">>> Warning: failed to save undo state");
        return;
    }

    let _ = Command::new(SUDO_BIN)
        .args([MV_BIN, LASTACTION_TMP, LASTACTION_FILE])
        .status();
}

/// Clear undo state after --undo acts on it.
pub(crate) fn clear_last_action() {
    let _state_lock = lock_state();
    let _ = Command::new(SUDO_BIN)
        .args([RM_BIN, "-f", LASTACTION_FILE])
        .status();
}

/// What the state file holds.
struct SavedState {
    kind: String,
    atoms: Vec<String>,
    /// Removed by conflict resolution: (name, was in world).
    conflicts: Vec<(String, bool)>,
    /// (name, version) as recorded by `--depclean`.
    versions: Vec<(String, String)>,
}

fn parse_state(lines: impl Iterator<Item = String>) -> Option<SavedState> {
    let mut lines = lines
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty());
    let kind = lines.next()?;
    let mut st = SavedState {
        kind,
        atoms: Vec::new(),
        conflicts: Vec::new(),
        versions: Vec::new(),
    };
    for l in lines {
        if let Some(n) = l.strip_prefix(CONFLICT_WORLD_TAG) {
            st.conflicts.push((n.to_string(), true));
        } else if let Some(n) = l.strip_prefix(CONFLICT_TAG) {
            st.conflicts.push((n.to_string(), false));
        } else if let Some(rest) = l.strip_prefix(VERSION_TAG) {
            // No version after the name: dropped, never mistaken for an atom.
            st.versions.extend(
                rest.split_once(' ')
                    .map(|(n, v)| (n.to_string(), v.trim().to_string())),
            );
        } else {
            st.atoms.push(l);
        }
    }
    if st.atoms.is_empty() { None } else { Some(st) }
}

fn load_state() -> Option<SavedState> {
    let file = open_nofollow(std::path::Path::new(LASTACTION_FILE)).ok()?;
    parse_state(io::BufReader::new(file).lines().map_while(io::Result::ok))
}

/// Load undo state: (kind tag, atoms).
pub(crate) fn load_last_action() -> Option<(String, Vec<String>)> {
    load_state().map(|s| (s.kind, s.atoms))
}

/// Packages removed by conflict resolution in the saved install.
pub(crate) fn load_last_conflicts() -> Vec<(String, bool)> {
    load_state().map(|s| s.conflicts).unwrap_or_default()
}

/// (name, version) of what the saved `--depclean` removed.
pub(crate) fn load_last_versions() -> Vec<(String, String)> {
    load_state().map(|s| s.versions).unwrap_or_default()
}

pub(crate) fn write_world_set(packages: &[String]) -> Result<()> {
    if !is_safe_path(WORLD_SET_TMP) {
        bail!("Refusing to write: {} is a symlink", WORLD_SET_TMP);
    }
    if !is_safe_path(WORLD_SET_FILE) {
        bail!("Refusing to write: {} is a symlink", WORLD_SET_FILE);
    }

    let _ = Command::new(SUDO_BIN)
        .args([RM_BIN, "-f", WORLD_SET_TMP])
        .status();

    let write_ok = {
        let child_proc = Command::new(SUDO_BIN)
            .arg(TEE_BIN)
            .arg(WORLD_SET_TMP)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn();

        match child_proc {
            Ok(mut child) => {
                if let Some(mut stdin) = child.stdin.take() {
                    for pkg in packages {
                        if let Err(e) = writeln!(stdin, "{}", pkg) {
                            eprintln!(">>> Error writing to world pipeline: {}", e);
                        }
                    }
                }
                match child.wait() {
                    Ok(s) if s.success() => true,
                    Ok(_) => {
                        eprintln!(">>> Error: sudo tee exited with non-zero status.");
                        false
                    }
                    Err(e) => {
                        eprintln!(">>> Error waiting for sudo tee: {}", e);
                        false
                    }
                }
            }
            Err(e) => {
                eprintln!(">>> Error: Failed to spawn sudo tee: {}", e);
                false
            }
        }
    };

    if !write_ok {
        bail!("failed to write {} via sudo tee", WORLD_SET_TMP);
    }

    let status = Command::new(SUDO_BIN)
        .args([MV_BIN, WORLD_SET_TMP, WORLD_SET_FILE])
        .status()
        .context("sudo mv could not be spawned")?;

    if !status.success() {
        bail!("sudo mv failed when finalizing world");
    }

    println!("{} world updated.", ">>>".t_cyan().bold());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("ae-sets-test-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn set_path_accepts_bare_name_and_dot_set() {
        let dir = temp("either");
        let d = dir.to_str().unwrap();
        fs::write(dir.join("a"), "nano\n").unwrap();
        fs::write(dir.join("b.set"), "vim\n").unwrap();
        assert_eq!(resolve_set_path_in(d, "a").unwrap(), format!("{}/a", d));
        assert_eq!(resolve_set_path_in(d, "b").unwrap(), format!("{}/b.set", d));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn set_path_with_both_files_is_ambiguous() {
        let dir = temp("both");
        let d = dir.to_str().unwrap();
        fs::write(dir.join("cust-set"), "nano\n").unwrap();
        fs::write(dir.join("cust-set.set"), "vim\n").unwrap();
        let err = resolve_set_path_in(d, "cust-set").unwrap_err().to_string();
        assert!(err.contains("ambiguous"), "{err}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn set_path_for_missing_set_points_at_dot_set() {
        let dir = temp("none");
        let d = dir.to_str().unwrap();
        assert_eq!(
            resolve_set_path_in(d, "nope").unwrap(),
            format!("{}/nope.set", d)
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn batch_file_expands_set_lines_instead_of_leaking_them() {
        let dir = temp("batch");
        let f = dir.join("list.txt");
        fs::write(
            &f,
            "nano\n@ae-no-such-set-xyz\n# comment\n  vim  \nbad name!\n@bad name!\n",
        )
        .unwrap();
        let pkgs = read_batch_file(f.to_str().unwrap()).unwrap();
        // '@whatever' must never reach the plan as a literal package name.
        assert_eq!(pkgs, vec!["nano".to_string(), "vim".to_string()]);
        let _ = fs::remove_dir_all(dir);
    }

    fn lines(text: &str) -> impl Iterator<Item = String> {
        text.lines()
            .map(String::from)
            .collect::<Vec<_>>()
            .into_iter()
    }

    #[test]
    fn state_without_atoms_is_nothing() {
        assert!(parse_state(lines("depclean\n")).is_none());
        assert!(parse_state(lines("")).is_none());
    }

    #[test]
    fn world_atoms_split_into_bare_and_repo() {
        assert_eq!(
            world_atom_repo("extra/nano"),
            ("nano".to_string(), Some("extra".to_string()))
        );
        assert_eq!(
            world_atom_repo("aur/foo-git"),
            ("foo-git".to_string(), Some("aur".to_string()))
        );
        // Err/ is an unknown source, not a repo.
        assert_eq!(
            world_atom_repo("Err/local-thing"),
            ("local-thing".to_string(), None)
        );
        assert_eq!(world_atom_repo("nano"), ("nano".to_string(), None));
        // Set lines and odd atoms carry no repo either.
        assert_eq!(world_atom_repo("@world"), ("@world".to_string(), None));
    }

    #[test]
    fn depclean_state_keeps_atoms_and_versions_apart() {
        let st = parse_state(lines(
            "depclean\nextra/libfoo\nErr/bar-git\nver:libfoo 1.2-3\nver:bar-git r45.abc-1\n",
        ))
        .unwrap();
        assert_eq!(st.kind, "depclean");
        assert_eq!(st.atoms, vec!["extra/libfoo", "Err/bar-git"]);
        assert_eq!(
            st.versions,
            vec![
                ("libfoo".to_string(), "1.2-3".to_string()),
                ("bar-git".to_string(), "r45.abc-1".to_string())
            ]
        );
        assert!(st.conflicts.is_empty());
    }

    #[test]
    fn install_state_still_reads_conflicts() {
        let st = parse_state(lines(
            "install\npipewire-jack\nconflict-world:jack2\nconflict:jack\n",
        ))
        .unwrap();
        assert_eq!(st.atoms, vec!["pipewire-jack"]);
        assert_eq!(
            st.conflicts,
            vec![("jack2".to_string(), true), ("jack".to_string(), false)]
        );
        assert!(st.versions.is_empty());
    }

    #[test]
    fn a_version_line_without_a_version_is_skipped() {
        let st = parse_state(lines("depclean\nextra/a\nver:a\n")).unwrap();
        assert!(st.versions.is_empty());
        assert_eq!(st.atoms, vec!["extra/a"]);
    }

    #[test]
    fn a_directory_with_the_set_name_is_not_a_set() {
        let dir = temp("dir");
        let d = dir.to_str().unwrap();
        fs::create_dir(dir.join("x")).unwrap();
        fs::write(dir.join("x.set"), "nano\n").unwrap();
        assert_eq!(resolve_set_path_in(d, "x").unwrap(), format!("{}/x.set", d));
        let _ = fs::remove_dir_all(dir);
    }
}
