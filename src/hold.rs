//! `/etc/portage/package.protect` and `/etc/portage/package.freeze`.
//!
//! Same atom syntax as `package.mask` (`*`, optional `repo/` prefix, `#`
//! comments; file or directory of files).
//!
//! * **protect** — must not be removed (`-C`, `-c`, `--prune`, conflict
//!   unmerge). `--deselect` may still drop the name from world.
//! * **freeze** — must not be upgraded (`-u` / sysupgrade; also
//!   `EMERGE_FREEZE` in make.conf). Stricter than `IgnorePkg`.
//!
//! A one-time `UNFREEZE` variable (same atoms as one-time `UNMASK`)
//! lifts the freeze for a single run: `UNFREEZE='linux' emerge -u linux`.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::mask::{glob_match, valid_pattern};
use crate::theme::Themed;
use colored::Colorize;

pub(crate) const PROTECT_FILE: &str = "/etc/portage/package.protect";
pub(crate) const FREEZE_FILE: &str = "/etc/portage/package.freeze";
const FREEZE_CONF_KEY: &str = "EMERGE_FREEZE";

// ── shared entry ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub(crate) struct HoldEntry {
    pub(crate) pattern: String,
    pub(crate) repo: Option<String>,
    pub(crate) reason: Option<String>,
    pub(crate) source: String,
    pub(crate) line: usize,
}

impl HoldEntry {
    pub(crate) fn describe(&self) -> String {
        let atom = match &self.repo {
            Some(r) => format!("{}/{}", r, self.pattern),
            None => self.pattern.clone(),
        };
        format!("{} ({}:{})", atom, self.source, self.line)
    }
}

#[derive(Debug, Default)]
pub(crate) struct HoldList {
    entries: Vec<HoldEntry>,
}

impl HoldList {
    pub(crate) fn find(&self, name: &str, repo: Option<&str>) -> Option<&HoldEntry> {
        let bare = name.split('/').next_back().unwrap_or(name);
        self.entries.iter().find(|e| {
            let repo_ok = match (&e.repo, repo) {
                (None, _) => true,
                (Some(want), Some(have)) => want == have,
                (Some(_), None) => false,
            };
            repo_ok && glob_match(&e.pattern, bare)
        })
    }

    #[allow(dead_code)]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Exact (non-glob) patterns for libalpm `--ignore`.
    pub(crate) fn exact_ignore_names(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter(|e| !e.pattern.contains('*'))
            .map(|e| e.pattern.clone())
            .collect()
    }
}

fn push_entry(
    entries: &mut Vec<HoldEntry>,
    atom: &str,
    reason: Option<String>,
    source: &str,
    line: usize,
    kind: &str,
) {
    if atom.is_empty() {
        return;
    }
    // Same atom rules as package.mask: `=extra/foo` and friends used to
    // become a repo named "=extra" and silently never match.
    let (repo, pattern) = match crate::mask::split_repo_atom(atom) {
        Ok(pair) => pair,
        Err(why) => {
            eprintln!(
                "{} {}:{}: unusable {} entry '{}' ({} - skipped)",
                ">>> Warning:".t_yellow().bold(),
                source,
                line,
                kind,
                atom,
                why
            );
            return;
        }
    };
    if pattern.is_empty() || !valid_pattern(&pattern) {
        eprintln!(
            "{} {}:{}: invalid {} entry '{}' (skipped)",
            ">>> Warning:".t_yellow().bold(),
            source,
            line,
            kind,
            atom
        );
        return;
    }
    entries.push(HoldEntry {
        pattern,
        repo,
        reason,
        source: source.to_string(),
        line,
    });
}

fn load_path_entries(root: &Path, kind: &str, entries: &mut Vec<HoldEntry>) {
    let files: Vec<PathBuf> = if root.is_dir() {
        let mut extra: Vec<PathBuf> = std::fs::read_dir(root)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file())
            .filter(|p| {
                !p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with('.'))
                    .unwrap_or(true)
            })
            .collect();
        extra.sort();
        extra
    } else {
        vec![root.to_path_buf()]
    };

    for path in files {
        if !path.is_file() {
            continue;
        }
        let path_s = path.to_string_lossy().to_string();
        let text = match crate::read_to_string_nofollow(&path) {
            Ok(t) => t,
            Err(e) if crate::is_symlink_open_error(&e) => {
                eprintln!(
                    "{} {} is a symlink - refusing to read",
                    ">>> Warning:".t_yellow().bold(),
                    path_s
                );
                continue;
            }
            Err(_) => continue,
        };
        for (i, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (atom, reason) = match line.split_once('#') {
                Some((a, r)) => (
                    a.trim(),
                    Some(r.trim().to_string()).filter(|s| !s.is_empty()),
                ),
                None => (line, None),
            };
            push_entry(entries, atom, reason, &path_s, i + 1, kind);
        }
    }
}

fn report_held(held: &[(String, &HoldEntry)], verb: &str) {
    if held.is_empty() {
        return;
    }
    eprintln!(
        "{} {} package(s) {}:",
        ">>>".t_yellow().bold(),
        held.len(),
        verb
    );
    for (name, e) in held {
        let why = e.reason.as_deref().unwrap_or("");
        if why.is_empty() {
            eprintln!("    {}  [{}]", name, e.describe());
        } else {
            eprintln!("    {}  [{}] {}", name, e.describe(), why);
        }
    }
}

// ── protect ──────────────────────────────────────────────────────────────────

static PROTECT: OnceLock<HoldList> = OnceLock::new();

fn load_protect() -> HoldList {
    let mut entries = Vec::new();
    load_path_entries(Path::new(PROTECT_FILE), "protect", &mut entries);
    // Profile `package.protect` (parents first); user file is listed first.
    for dir in crate::profile::chain_dirs() {
        load_path_entries(&dir.join("package.protect"), "protect", &mut entries);
    }
    HoldList { entries }
}

pub(crate) fn protect_list() -> &'static HoldList {
    PROTECT.get_or_init(load_protect)
}

pub(crate) fn find_protect(name: &str, repo: Option<&str>) -> Option<&'static HoldEntry> {
    protect_list().find(name, repo)
}

pub(crate) fn is_protected(name: &str) -> bool {
    // The atom may carry its own repo prefix (world entries do); use it
    // so a repo-prefixed protect entry fires for the package it was
    // written for instead of only ever matching repo-less lookups.
    let (bare, repo) = crate::mask::atom_repo(name);
    if find_protect(&bare, repo.as_deref()).is_some() {
        return true;
    }
    // package.profile entries (incl. @system) are never depcleaned/unmerged by accident.
    crate::profile::package_names().contains(bare.as_str())
}

pub(crate) fn split_protected(pkgs: &[String]) -> (Vec<String>, Vec<(String, &'static HoldEntry)>) {
    let mut ok = Vec::new();
    let mut held = Vec::new();
    for p in pkgs {
        let (bare, repo) = crate::mask::atom_repo(p);
        match find_protect(&bare, repo.as_deref()) {
            Some(e) => held.push((p.clone(), e)),
            None => ok.push(p.clone()),
        }
    }
    (ok, held)
}

pub(crate) fn report_protected(held: &[(String, &HoldEntry)]) {
    report_held(held, "protected from removal");
}

// ── HoldPkg (pacman.conf) ────────────────────────────────────────────────────

static HOLDPKG: OnceLock<Vec<String>> = OnceLock::new();

/// `HoldPkg` of pacman.conf. pacman matches exact names, so do we.
pub(crate) fn hold_pkgs() -> &'static [String] {
    HOLDPKG.get_or_init(|| {
        alpm_utils::config::Config::new()
            .map(|c| c.hold_pkg)
            .unwrap_or_default()
    })
}

/// Which of `names` (atoms with a repo prefix are fine) are in `hold`.
fn held_among(hold: &[String], names: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for n in names {
        let (bare, _) = crate::mask::atom_repo(n);
        if hold.contains(&bare) && !out.contains(&bare) {
            out.push(bare);
        }
    }
    out
}

/// A removal that contains a HoldPkg package goes ahead only when the
/// user types that package's name. End of input or anything else refuses
/// the whole removal.
pub(crate) fn confirm_holdpkg(names: &[String]) -> Result<(), String> {
    let held = held_among(hold_pkgs(), names);
    if held.is_empty() {
        return Ok(());
    }
    eprintln!(
        "{} HoldPkg (pacman.conf): removing {} can leave the system unusable.",
        ">>> Warning:".t_yellow().bold(),
        held.join(", ")
    );
    for h in &held {
        eprint!("    Type the package name to confirm ({}): ", h);
        let _ = std::io::Write::flush(&mut std::io::stderr());
        if crate::read_line_raw().trim() != h {
            return Err(format!("{}: HoldPkg - removal not confirmed", h));
        }
    }
    Ok(())
}

// ── freeze ───────────────────────────────────────────────────────────────────

static FREEZE: OnceLock<HoldList> = OnceLock::new();

fn load_freeze() -> HoldList {
    let mut entries = Vec::new();

    // make.conf EMERGE_FREEZE="a b *-git"
    if let Ok(text) = crate::read_to_string_nofollow(Path::new(crate::config::SYSTEM_CONF)) {
        for (i, line) in text.lines().enumerate() {
            let t = line.trim();
            if t.starts_with('#') {
                continue;
            }
            let Some(rest) = t
                .strip_prefix(FREEZE_CONF_KEY)
                .and_then(|s| s.trim().strip_prefix('='))
            else {
                continue;
            };
            let rest = rest.trim().trim_matches('"').trim_matches('\'');
            for tok in rest.split_whitespace() {
                push_entry(
                    &mut entries,
                    tok,
                    None,
                    "make.conf EMERGE_FREEZE",
                    i + 1,
                    "freeze",
                );
            }
        }
    }

    load_path_entries(Path::new(FREEZE_FILE), "freeze", &mut entries);
    HoldList { entries }
}

pub(crate) fn freeze_list() -> &'static HoldList {
    FREEZE.get_or_init(load_freeze)
}

pub(crate) fn is_frozen(name: &str) -> bool {
    // Repo prefixes in the atom participate (see is_protected).
    let (bare, repo) = crate::mask::atom_repo(name);
    find_freeze(&bare, repo.as_deref()).is_some()
}

pub(crate) fn split_frozen(pkgs: &[String]) -> (Vec<String>, Vec<(String, &'static HoldEntry)>) {
    let mut ok = Vec::new();
    let mut held = Vec::new();
    for p in pkgs {
        let (bare, repo) = crate::mask::atom_repo(p);
        match find_freeze(&bare, repo.as_deref()) {
            Some(e) => held.push((p.clone(), e)),
            None => ok.push(p.clone()),
        }
    }
    (ok, held)
}

pub(crate) fn report_frozen(held: &[(String, &HoldEntry)]) {
    report_held(held, "frozen (not upgraded)");
}

// ── one-time UNFREEZE ────────────────────────────────────────────────────────

static ENV_UNFREEZE: OnceLock<Vec<(Option<String>, String)>> = OnceLock::new();

/// The one-time `UNFREEZE` variable, parsed like one-time `UNMASK`
/// (whitespace-separated atoms, optional repo prefix, `*` glob, no
/// version operators). Nothing is written to disk; it only widens this
/// run's freeze decisions.
pub(crate) fn env_unfreeze_entries() -> &'static Vec<(Option<String>, String)> {
    ENV_UNFREEZE.get_or_init(|| match std::env::var("UNFREEZE") {
        Ok(raw) => crate::mask::parse_env_unmask(&raw),
        Err(_) => Vec::new(),
    })
}

/// Pure core behind [`find_freeze`]: the freeze for this package is
/// lifted when it is actually frozen **and** the one-time `UNFREEZE`
/// atoms match it (a repo-pinned atom fires for its repo, a bare atom
/// for any repo — same rules as `package.unmask`).
fn freeze_lifted_by(
    entries: &[(Option<String>, String)],
    freeze: &HoldList,
    name: &str,
    repo: Option<&str>,
) -> bool {
    let bare = name.split('/').next_back().unwrap_or(name);
    freeze.find(bare, repo).is_some() && crate::mask::unmask_hit(entries, bare, repo)
}

/// True if the one-time `UNFREEZE` variable matches this package.
pub(crate) fn env_unfreeze_matches(name: &str, repo: Option<&str>) -> bool {
    crate::mask::unmask_hit(env_unfreeze_entries(), name, repo)
}

pub(crate) fn find_freeze(name: &str, repo: Option<&str>) -> Option<&'static HoldEntry> {
    if freeze_lifted_by(env_unfreeze_entries(), freeze_list(), name, repo) {
        return None;
    }
    freeze_list().find(name, repo)
}

/// Names of `pkgs` whose freeze is lifted by the one-time `UNFREEZE`
/// (they are frozen and match an atom); printed once, if any.
pub(crate) fn report_unfrozen<'a, I>(pkgs: I)
where
    I: IntoIterator<Item = &'a String>,
{
    let lifted: Vec<String> = pkgs
        .into_iter()
        .filter(|p| {
            let (bare, repo) = crate::mask::atom_repo(p);
            freeze_lifted_by(env_unfreeze_entries(), freeze_list(), &bare, repo.as_deref())
        })
        .cloned()
        .collect();
    if lifted.is_empty() {
        return;
    }
    eprintln!(
        "{} one-time UNFREEZE lifts the freeze for: {}",
        ">>>".t_cyan().bold(),
        lifted.join(", ")
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hold_entry_describe_with_repo() {
        let e = HoldEntry {
            pattern: "linux".into(),
            repo: Some("extra".into()),
            reason: Some("pin".into()),
            source: "test".into(),
            line: 1,
        };
        let d = e.describe();
        assert!(d.contains("extra/linux"));
        assert!(d.contains("test:1"));
    }

    #[test]
    fn holdpkg_matches_exact_bare_names() {
        let hold = vec!["pacman".to_string(), "glibc".to_string()];
        let names = vec![
            "core/glibc".to_string(),
            "glibc".to_string(),
            "pacman-contrib".to_string(),
            "vim".to_string(),
        ];
        assert_eq!(held_among(&hold, &names), vec!["glibc".to_string()]);
        assert!(held_among(&[], &names).is_empty());
    }

    #[test]
    fn exact_ignore_skips_globs() {
        let list = HoldList {
            entries: vec![
                HoldEntry {
                    pattern: "foo".into(),
                    repo: None,
                    reason: None,
                    source: "t".into(),
                    line: 1,
                },
                HoldEntry {
                    pattern: "*-git".into(),
                    repo: None,
                    reason: None,
                    source: "t".into(),
                    line: 2,
                },
            ],
        };
        let names = list.exact_ignore_names();
        assert_eq!(names, vec!["foo".to_string()]);
    }

    #[test]
    fn unfreeze_lifts_only_matching_frozen_entries() {
        let freeze = HoldList {
            entries: vec![
                HoldEntry {
                    pattern: "linux".into(),
                    repo: None,
                    reason: None,
                    source: "t".into(),
                    line: 1,
                },
                HoldEntry {
                    pattern: "*-git".into(),
                    repo: Some("aur".into()),
                    reason: None,
                    source: "t".into(),
                    line: 2,
                },
            ],
        };
        let lift = |atoms: &str, name: &str, repo: Option<&str>| {
            freeze_lifted_by(&crate::mask::parse_env_unmask(atoms), &freeze, name, repo)
        };
        // Frozen by a bare entry; a bare atom lifts it for every repo.
        assert!(lift("linux", "linux", None));
        assert!(lift("linux", "linux", Some("extra")));
        // A repo-pinned atom lifts only its repo (and needs a known one).
        assert!(lift("extra/linux", "linux", Some("extra")));
        assert!(!lift("extra/linux", "linux", None));
        assert!(!lift("aur/linux", "linux", Some("extra")));
        // Glob atoms work like in one-time UNMASK.
        assert!(lift("aur/foo-git", "foo-git", Some("aur")));
        assert!(!lift("aur/foo-git", "foo-git", None));
        // Not frozen -> nothing to lift, even if the atom matches.
        assert!(!lift("linux other", "other", None));
        // An unrelated atom does not lift a frozen package.
        assert!(!lift("other", "linux", None));
    }
}
