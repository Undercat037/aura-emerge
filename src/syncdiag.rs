//! Human-readable diagnosis of a failed `emerge --sync`.
//!
//! The helper appends libalpm's own error lines to the failure
//! (`sync: failed to retrieve some files (line; line)`). This module splits
//! them out and maps them to causes and concrete fixes. Pure text in, text
//! out: printing and colours live in the caller.

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Hint {
    pub title: String,
    pub fixes: Vec<String>,
}

#[derive(Debug, Default)]
pub(crate) struct Diagnosis {
    /// The error without helper prefix and without the log tail.
    pub summary: String,
    /// libalpm log lines that came with the error.
    pub details: Vec<String>,
    pub hints: Vec<Hint>,
}

/// Split `"sync: boom (a; b; c)"` into (`"sync: boom"`, [a, b, c]).
fn split_tail(msg: &str) -> (String, Vec<String>) {
    let m = msg.trim();
    // The summary is short helper text; the log lines may contain " (" too
    // (signer names like "Kayan (BlackArch Developer)"), so cut at the first.
    if let Some(body) = m.strip_suffix(')')
        && let Some(i) = body.find(" (")
    {
        let lines: Vec<String> = body[i + 2..]
            .split("; ")
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
            .collect();
        if !lines.is_empty() {
            return (body[..i].to_string(), lines);
        }
    }
    (m.to_string(), Vec::new())
}

/// Text between `start` and the next `end` after it.
fn between<'a>(s: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let i = s.find(start)? + start.len();
    let j = s[i..].find(end)?;
    Some(&s[i..i + j])
}

/// Signer UIDs of `signature from "UID" is invalid` lines.
fn signer_uids(lines: &[String]) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    for l in lines {
        if let Some(u) = between(l, "signature from \"", "\"") {
            let u = u.to_string();
            if !v.contains(&u) {
                v.push(u);
            }
        }
    }
    v
}

/// Hosts of `failed retrieving file 'x' from HOST : reason` lines.
fn failed_hosts(lines: &[String]) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    for l in lines {
        if let Some(rest) = l.split(" from ").nth(1) {
            let host = rest.split([' ', ':']).next().unwrap_or("").to_string();
            if !host.is_empty() && !v.contains(&host) {
                v.push(host);
            }
        }
    }
    v
}

/// Keyring package that belongs to a signer / repo, when it is certain.
fn keyring_pkg(uid_or_repo: &str) -> Option<&'static str> {
    let s = uid_or_repo.to_lowercase();
    if s.contains("cachyos") {
        Some("cachyos-keyring")
    } else if s.contains("blackarch") || s.contains("nullsecurity") {
        Some("blackarch-keyring")
    } else if s.contains("archlinux.org") || s.contains("archlinux") {
        Some("archlinux-keyring")
    } else if s.contains("chaotic") || s.contains("pedrohlc") {
        Some("chaotic-keyring")
    } else {
        None
    }
}

/// `failed` = repos the helper reported as `failed`.
pub(crate) fn diagnose(raw: &str, failed: &[String], skip: &dyn Fn(&str) -> String) -> Diagnosis {
    let raw = raw.strip_prefix("helper refused: ").unwrap_or(raw);
    let (summary, details) = split_tail(raw);
    let all = format!("{} {}", summary, details.join(" ")).to_lowercase();
    let mut hints: Vec<Hint> = Vec::new();

    let sig = (all.contains("signature")
        && (all.contains("is invalid")
            || all.contains("unknown trust")
            || all.contains("marginal trust")
            || all.contains("is expired")
            || all.contains("is revoked")))
        || all.contains("key missing")
        || all.contains("is unknown");
    if sig {
        let uids = signer_uids(&details);
        let mut fixes: Vec<String> = Vec::new();
        let mut pkgs: Vec<&str> = Vec::new();
        for src in uids
            .iter()
            .map(String::as_str)
            .chain(failed.iter().map(String::as_str))
        {
            if let Some(p) = keyring_pkg(src)
                && !pkgs.contains(&p)
            {
                pkgs.push(p);
            }
        }
        if !pkgs.is_empty() {
            fixes.push(format!(
                "update the repository keyring first: emerge -1 {}",
                pkgs.join(" ")
            ));
        }
        fixes.push("re-import the packaged keys: pacman-key --populate".to_string());
        fixes.push(
            "or trust the signer by hand: pacman-key --recv-keys <KEYID> && pacman-key --lsign-key <KEYID>"
                .to_string(),
        );
        fixes.push(
            "check the system clock (timedatectl): a wrong date makes valid keys look expired"
                .to_string(),
        );
        fixes.push("then retry: emerge --sync".to_string());
        let who = if uids.is_empty() {
            String::new()
        } else {
            format!(" ({})", uids.join(", "))
        };
        hints.push(Hint {
            title: format!("Signature of a repository database is not trusted{}", who),
            fixes,
        });
    }

    let net = all.contains("failed retrieving file")
        || all.contains("failed to retrieve")
        || all.contains("timed out")
        || all.contains("could not resolve")
        || all.contains("connection refused")
        || all.contains("error: 404")
        || all.contains("returned error");
    if net && !sig {
        let hosts = failed_hosts(&details);
        let who = if !failed.is_empty() {
            format!(" for {}", failed.join(", "))
        } else if !hosts.is_empty() {
            format!(" from {}", hosts.join(", "))
        } else {
            String::new()
        };
        let mut fixes = vec![
            "check the network / DNS and retry: emerge --sync".to_string(),
            "the mirror may be down: pick another Server / Include in pacman.conf or repos.conf"
                .to_string(),
        ];
        if all.contains("404") {
            fixes.push("HTTP 404: the repository moved or its sync-uri is wrong".to_string());
        }
        if !failed.is_empty() {
            fixes.push(format!(
                "to skip an unreachable repository for now: {}",
                skip(&failed[0])
            ));
        }
        hints.push(Hint {
            title: format!("Could not download the database{}", who),
            fixes,
        });
    }

    if all.contains("unable to lock database") || all.contains("db lock") {
        hints.push(Hint {
            title: "The package database is locked".to_string(),
            fixes: vec![
                "make sure no other pacman/emerge is running: pgrep -a 'pacman|emerge'"
                    .to_string(),
                "if none is, the lock is stale: remove it with  sudo rm /var/lib/pacman/db.lck"
                    .to_string(),
            ],
        });
    }

    if all.contains("no space left") {
        hints.push(Hint {
            title: "No space left on the device".to_string(),
            fixes: vec![
                "free space under /var/lib/pacman, e.g.: eselect cache clean --all".to_string(),
            ],
        });
    }

    if all.contains("is not valid or could not be found") {
        hints.push(Hint {
            title: "A repository database is missing or corrupt".to_string(),
            fixes: vec!["force a full refresh: emerge --sync --refresh".to_string()],
        });
    }

    Diagnosis {
        summary,
        details,
        hints,
    }
}

/// Fixes for a database configuration that libalpm cannot read.
pub(crate) fn config_hints(msg: &str) -> Vec<String> {
    let mut v = Vec::new();
    if let Some(path) = between(msg, "config file ", " could not be read") {
        v.push(format!("{} is Included but missing", path));
        if path.contains("mirrorlist") {
            v.push(format!(
                "reinstall the repository's mirrorlist package, or create {} with a `Server = <url>` line",
                path
            ));
        }
        v.push("or remove / fix the Include line in /etc/pacman.conf".to_string());
    } else if msg.to_lowercase().contains("error parsing") {
        v.push("check /etc/pacman.conf (and its Include files) with: pacman-conf".to_string());
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skip_eselect(r: &str) -> String {
        format!("eselect repository disable {}", r)
    }

    #[test]
    fn splits_log_tail() {
        let (s, d) = split_tail("sync: failed to retrieve some files (a b; c d)");
        assert_eq!(s, "sync: failed to retrieve some files");
        assert_eq!(d, vec!["a b", "c d"]);
        let (s, d) = split_tail("plain error");
        assert_eq!(s, "plain error");
        assert!(d.is_empty());
    }

    #[test]
    fn parentheses_inside_a_log_line_do_not_split_early() {
        let (s, d) = split_tail("sync: boom (x: signer \"A (Dev)\" is invalid; y: ok)");
        assert_eq!(s, "sync: boom");
        assert_eq!(d, vec!["x: signer \"A (Dev)\" is invalid", "y: ok"]);
    }

    #[test]
    fn signature_problem_gets_keyring_fix() {
        let raw = "helper refused: sync: failed to retrieve some files (cachyos: signature from \"CachyOS <admin@cachyos.org>\" is invalid; blackarch: signature from \"Levon 'noptrix' Kayan (BlackArch Developer) <noptrix@nullsecurity.net>\" is invalid)";
        let d = diagnose(raw, &["blackarch".to_string()], &skip_eselect);
        assert_eq!(d.details.len(), 2);
        let h = &d.hints[0];
        assert!(h.title.contains("not trusted"));
        let text = h.fixes.join("\n");
        assert!(text.contains("cachyos-keyring"));
        assert!(text.contains("blackarch-keyring"));
        assert!(text.contains("pacman-key --populate"));
        // not also reported as a network problem
        assert_eq!(d.hints.len(), 1);
    }

    #[test]
    fn timeout_is_a_network_hint() {
        let raw = "sync: failed to retrieve some files (failed retrieving file 'blackarch.db' from ftp.halifax.rwth-aachen.de : Connection timed out after 10001 milliseconds)";
        let d = diagnose(raw, &["blackarch".to_string()], &skip_eselect);
        assert_eq!(d.hints.len(), 1);
        assert!(d.hints[0].title.contains("blackarch"));
        assert!(
            d.hints[0]
                .fixes
                .iter()
                .any(|f| f.contains("eselect repository disable blackarch"))
        );
        assert_eq!(failed_hosts(&d.details), vec!["ftp.halifax.rwth-aachen.de"]);
    }

    #[test]
    fn lock_hint() {
        let d = diagnose("db lock: unable to lock database", &[], &skip_eselect);
        assert!(d.hints.iter().any(|h| h.title.contains("locked")));
    }

    #[test]
    fn missing_include_hint() {
        let h = config_hints(
            "pacman.conf: error: config file /etc/pacman.d/blackarch-mirrorlist could not be read: No such file or directory",
        );
        assert!(h[0].contains("/etc/pacman.d/blackarch-mirrorlist"));
        assert!(h.iter().any(|x| x.contains("mirrorlist package")));
        assert!(config_hints("something else").is_empty());
    }
}
