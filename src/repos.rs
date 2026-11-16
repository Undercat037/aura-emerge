//! Portage-style repos.conf — frontend view (`--info`).
//! Parsing and libalpm registration: `helper::reposconf`.

pub(crate) use crate::helper::reposconf::{
    GENERATED_PACMAN_FRAGMENT, REPOS_CONF, apply_to_alpm, load_effective, read_mirrorlist,
};

use std::path::Path;

/// Show repos.conf problems (unknown keys, entries without servers, missing
/// mirrorlists) once per run on an interactive terminal. Until now they were
/// only visible in `emerge --info`, so a typo like `sync-url` stayed silent.
pub(crate) fn warn_once() {
    use colored::Colorize;
    use std::io::IsTerminal;
    use std::sync::atomic::{AtomicBool, Ordering};
    static DONE: AtomicBool = AtomicBool::new(false);
    if DONE.swap(true, Ordering::Relaxed) {
        return;
    }
    if !std::io::stderr().is_terminal()
        || !crate::helper::reposconf::feature_enabled("repos")
        || !Path::new(REPOS_CONF).exists()
    {
        return;
    }
    let cfg = load_effective(crate::helper::reposconf::feature_enabled("localrepo"));
    for w in &cfg.warnings {
        // Shared priorities are a normal way to group repos (the tie is
        // broken by declaration order); they stay visible in `--info`.
        if w.contains("declaration order breaks the tie") {
            continue;
        }
        eprintln!("{} repos.conf: {}", ">>> Warning:".yellow().bold(), w);
    }
}

/// Print the repos.conf view for `emerge --info`.
pub(crate) fn print_info(localrepo: bool) {
    let cfg = load_effective(localrepo);
    println!("repos.conf: {}", REPOS_CONF);
    if !Path::new(REPOS_CONF).exists() {
        println!("    (not present — using pacman.conf only unless FEATURES=repos)");
        return;
    }
    for w in &cfg.warnings {
        println!("    warning: {}", w);
    }
    if cfg.entries.is_empty() {
        println!("    (no repository sections)");
        return;
    }
    println!();
    for (i, e) in cfg.entries.iter().enumerate() {
        println!("{}", e.name);
        println!(
            "    priority: {} (effective order {}, from {}:{})",
            e.priority,
            i + 1,
            e.source,
            e.line
        );
        if let Some(ref sig) = e.verify_signature {
            // Same key name as in repos.conf (not pacman's SigLevel).
            println!("    verify-signature = {}", sig);
        }
        if let Some(ref loc) = e.location {
            println!("    location = {}  (CacheDir)", loc);
        }
        if e.auto_sync {
            println!("    auto-sync = true");
        }
        if e.sync_type != crate::helper::reposconf::SyncType::Sync {
            println!("    sync-type = refresh");
        }
        for u in &e.sync_uris {
            println!("    Server = {}", u);
        }
        for inc in &e.includes {
            println!("    Include = {}", inc.display());
            match read_mirrorlist(inc) {
                Ok(urls) => {
                    for (j, u) in urls.iter().enumerate() {
                        if j < 3 {
                            println!("        Server = {}", u);
                        } else if j == 3 {
                            println!("        … {} more from mirrorlist", urls.len() - 3);
                            break;
                        }
                    }
                    if urls.is_empty() {
                        println!("        (mirrorlist empty or unreadable servers)");
                    }
                }
                Err(err) => println!("        ({} )", err),
            }
        }
        println!();
    }
    let frag = Path::new(GENERATED_PACMAN_FRAGMENT);
    if frag.is_file() {
        println!(
            "    pacman fragment: {} (present; Include from pacman.conf)",
            GENERATED_PACMAN_FRAGMENT
        );
    } else {
        println!(
            "    pacman fragment: {} (missing — regenerated on `emerge --sync`)",
            GENERATED_PACMAN_FRAGMENT
        );
    }
}
