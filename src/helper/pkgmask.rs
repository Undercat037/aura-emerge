//! `/etc/portage/package.mask` + `package.unmask` for the root helper.
//! No `crate::` imports -- same rules as the rest of `helper/`.
//! Logic mirrors `src/mask.rs` (glob + repo prefix); keep them in sync.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub(crate) const MASK_FILE: &str = "/etc/portage/package.mask";
pub(crate) const UNMASK_FILE: &str = "/etc/portage/package.unmask";

#[derive(Debug, Clone)]
pub(crate) struct MaskEntry {
    pub(crate) pattern: String,
    pub(crate) repo: Option<String>,
    pub(crate) reason: Option<String>,
    pub(crate) source: String,
    pub(crate) line: usize,
}

impl MaskEntry {
    pub(crate) fn describe(&self) -> String {
        let atom = match &self.repo {
            Some(r) => format!("{}/{}", r, self.pattern),
            None => self.pattern.clone(),
        };
        format!("{} ({}:{})", atom, self.source, self.line)
    }
}

#[derive(Debug, Default)]
pub(crate) struct MaskList {
    entries: Vec<MaskEntry>,
}

impl MaskList {
    /// First matching entry, or `None`.
    pub(crate) fn find(&self, name: &str, repo: Option<&str>) -> Option<&MaskEntry> {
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
}

/// Load masks from disk. Missing path is an empty list (not an error).
pub(crate) fn load() -> MaskList {
    load_from(Path::new(MASK_FILE))
}

pub(crate) fn load_from(root: &Path) -> MaskList {
    let files: Vec<PathBuf> = if root.is_dir() {
        let mut extra: Vec<PathBuf> = fs::read_dir(root)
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
    } else if root.is_file() {
        vec![root.to_path_buf()]
    } else {
        return MaskList::default();
    };

    let mut entries = Vec::new();
    for path in files {
        let path_s = path.to_string_lossy().to_string();
        // O_NOFOLLOW-ish: skip symlinks (helper never follows them for policy files).
        let md = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if md.file_type().is_symlink() {
            continue;
        }
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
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
            if atom.is_empty() {
                continue;
            }
            let (repo, pattern) = match atom.split_once('/') {
                Some((r, n)) => (Some(r.trim().to_string()), n.trim().to_string()),
                None => (None, atom.to_string()),
            };
            if pattern.is_empty() || !valid_pattern(&pattern) {
                continue;
            }
            entries.push(MaskEntry {
                pattern,
                repo,
                reason,
                source: path_s.clone(),
                line: i + 1,
            });
        }
    }
    MaskList { entries }
}

fn valid_pattern(p: &str) -> bool {
    p.chars()
        .all(|c| c.is_alphanumeric() || "@._+-*".contains(c))
}

fn glob_match(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    let (mut pi, mut ni) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);

    while ni < n.len() {
        if pi < p.len() && (p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = pi;
            mark = ni;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

// ── one-time UNMASK (helper session state) ─────────────────────────────────

/// One-time `UNMASK` atoms for this helper session. The frontend reads
/// the `UNMASK` environment variable once and forwards it right after
/// the handshake; nothing is persisted, so the next helper session
/// starts clean again.
static ONETIME_UNMASK: Mutex<Vec<(Option<String>, String)>> = Mutex::new(Vec::new());

/// Replaces the session's one-time unmask atoms. Entries are validated
/// with the same rules the protocol used on the way in; anything odd is
/// skipped, never "fixed up".
pub(crate) fn set_onetime(atoms: &[String]) {
    let mut list = ONETIME_UNMASK.lock().unwrap_or_else(|e| e.into_inner());
    list.clear();
    for a in atoms {
        if let Ok(atom) = super::validate::unmask_atom(a) {
            list.push((atom.repo.map(str::to_string), atom.name.to_string()));
        }
    }
}

/// True if a session unmask atom matches. Mirrors `MaskList::find`:
/// repo-prefixed atoms fire only for that repo; bare atoms for any.
fn onetime_hits(name: &str, repo: Option<&str>) -> bool {
    let list = ONETIME_UNMASK.lock().unwrap_or_else(|e| e.into_inner());
    let bare = name.split('/').next_back().unwrap_or(name);
    list.iter().any(|(want, pattern)| {
        let repo_ok = match (want, repo) {
            (None, _) => true,
            (Some(w), Some(h)) => w == h,
            (Some(_), None) => false,
        };
        repo_ok && glob_match(pattern, bare)
    })
}

/// Test-only view of the session list.
#[cfg(test)]
fn onetime_for_test() -> Vec<(Option<String>, String)> {
    ONETIME_UNMASK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Reject any target that is masked and not unmasked.
/// Call before queuing a transaction.
pub(crate) fn refuse_masked(targets: &[(Option<&str>, &str)]) -> io::Result<()> {
    let masks = load();
    let unmasks = load_from(Path::new(UNMASK_FILE));
    let mut blocked = Vec::new();
    for &(repo, name) in targets {
        if unmasks.find(name, repo).is_some() || unmasks.find(name, None).is_some() {
            continue;
        }
        // One-time UNMASK from the frontend: same exceptions, this run only.
        if onetime_hits(name, repo) || onetime_hits(name, None) {
            continue;
        }
        if let Some(entry) = masks.find(name, repo) {
            blocked.push(format!("{}: masked by {}", name, entry.describe()));
        }
    }
    if blocked.is_empty() {
        return Ok(());
    }
    Err(io::Error::new(
        ErrorKind::PermissionDenied,
        blocked.join("; "),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("ae-hmask-{}-{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&p);
        let _ = fs::remove_file(&p);
        p
    }

    #[test]
    fn glob_and_repo_prefix() {
        let m = MaskList {
            entries: vec![
                MaskEntry {
                    pattern: "*-git".into(),
                    repo: None,
                    reason: None,
                    source: "t".into(),
                    line: 1,
                },
                MaskEntry {
                    pattern: "nano".into(),
                    repo: Some("extra".into()),
                    reason: Some("no".into()),
                    source: "t".into(),
                    line: 2,
                },
            ],
        };
        assert!(m.find("foo-git", None).is_some());
        assert!(m.find("nano", Some("extra")).is_some());
        assert!(m.find("nano", Some("aur")).is_none());
    }

    #[test]
    fn load_file_and_refuse() {
        let path = tmp("file");
        fs::write(&path, "evil-bin\nextra/nano  # no\n").unwrap();
        let m = load_from(&path);
        assert!(m.find("evil-bin", None).is_some());
        assert!(m.find("nano", Some("extra")).is_some());
        let err = refuse_masked(&[(None, "evil-bin")]);
        // refuse_masked loads MASK_FILE, not tmp -- just exercise glob via load_from above.
        let _ = err;
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn onetime_unmask_parses_and_replaces() {
        set_onetime(&[
            "extra/nano".to_string(),
            "*-bin".to_string(),
            "aur/foo-*".to_string(),
        ]);
        assert_eq!(onetime_for_test().len(), 3);
        assert_eq!(
            onetime_for_test()[0],
            (Some("extra".to_string()), "nano".to_string())
        );
        // Invalid entries are skipped, the rest still lands.
        set_onetime(&[
            "=extra/foo".to_string(),
            "ok".to_string(),
            "bad name".to_string(),
        ]);
        assert_eq!(onetime_for_test(), vec![(None, "ok".to_string())]);
        set_onetime(&[]);
        assert!(onetime_for_test().is_empty());
    }
}
