//! Init-system awareness for profiles and profile switching.
//!
//! The data lives in the profile tree (nothing is hardcoded here beyond
//! the init kind ids):
//!
//! ```text
//! /var/db/portage/profiles/1.0/openrc/base/
//!     make.defaults     INIT=openrc
//!     init.packages     openrc, sysvinit, eudev, dbus
//!     package.mask      systemd, runit, s6, dinit, 66 (rival stacks)
//!     services          NetworkManager = NetworkManager
//!                       cronie = cronie
//!     repos             system, world, galaxy, lib32
//!                       provision: artix-keyring artix-mirrorlist
//! ```
//!
//! Switching to a profile whose `INIT=` differs is not a symlink swap:
//! the rival init stack must be uninstalled *before* the new one is
//! installed (`systemd-libs` vs `eudev`/`elogind` conflict), services and
//! sockets must be moved from the old init to the new one, and old-init
//! packages may no longer sit in `world`. `set_profile()` builds a plan
//! table and asks once ("Plan+Yes"); a plain `y/N` refusal leaves the
//! system untouched.

use std::collections::HashSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::theme::Themed;
use colored::Colorize;

/// Name of the profile file listing the init stack of that profile.
pub(crate) const INIT_PACKAGES_FILE: &str = "init.packages";
/// Name of the profile file with the canonical service map.
pub(crate) const SERVICES_FILE: &str = "services";

// ── InitKind ──────────────────────────────────────────────────────────────────

/// An init system AE can put into a profile and switch between.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum InitKind {
    #[default]
    Systemd,
    Openrc,
    Runit,
    S6,
    Dinit,
}

impl InitKind {
    pub(crate) const ALL: [InitKind; 5] = [
        InitKind::Systemd,
        InitKind::Openrc,
        InitKind::Runit,
        InitKind::S6,
        InitKind::Dinit,
    ];

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            InitKind::Systemd => "systemd",
            InitKind::Openrc => "openrc",
            InitKind::Runit => "runit",
            InitKind::S6 => "s6",
            InitKind::Dinit => "dinit",
        }
    }

    /// Profile `INIT=` value (also accepts the `INIT=` value spellings
    /// Artix profiles might use).
    pub(crate) fn from_str(s: &str) -> Option<InitKind> {
        match s.trim().to_ascii_lowercase().as_str() {
            "systemd" => Some(InitKind::Systemd),
            "openrc" => Some(InitKind::Openrc),
            "runit" => Some(InitKind::Runit),
            "s6" | "s6-rc" => Some(InitKind::S6),
            "dinit" => Some(InitKind::Dinit),
            _ => None,
        }
    }

    /// Unit suffixes this init uses (systemd-style unit files only).
    fn unit_suffixes(self) -> &'static [&'static str] {
        match self {
            InitKind::Systemd => &[".service", ".socket", ".timer", ".target", ".path"],
            _ => &[""],
        }
    }

    /// Enabled-name set on this host (no root needed: all of them are
    /// plain filesystem listings under /etc). Best effort: an unknown
    /// layout yields an empty set, and the plan says so.
    fn scan_enabled(self) -> Vec<String> {
        let mut out = Vec::new();
        match self {
            InitKind::Systemd => {
                // <unit>.wants/<unit> and <unit>.requires/<unit> links.
                for dir in list_dirs(Path::new("/etc/systemd/system")) {
                    let name = dir.file_name().unwrap_or_default().to_string_lossy();
                    if name.ends_with(".wants") || name.ends_with(".requires") {
                        for u in list_symlink_names(&dir) {
                            out.push(u);
                        }
                    }
                }
            }
            InitKind::Openrc => {
                for rl in list_dirs(Path::new("/etc/runlevels")) {
                    out.extend(list_symlink_names(&rl));
                }
            }
            InitKind::Runit => {
                out.extend(list_symlink_names(Path::new("/etc/runit/runsvdir/default")));
            }
            InitKind::S6 => {
                // Artix s6-rc: enabled services sit in a bundle's
                // contents.d dir. Scan every bundle we can find.
                for b in list_dirs(Path::new("/etc/s6-rc/source")) {
                    out.extend(list_symlink_names(&b.join("contents.d")));
                }
            }
            InitKind::Dinit => {
                out.extend(list_symlink_names(Path::new("/etc/dinit.d/boot.d")));
            }
        }
        out.sort();
        out.dedup();
        out
    }
}

/// Init the host currently runs (`/proc/1/comm`). Best effort: `init`
/// means a sysvinit-style PID 1 (openrc on Artix).
pub(crate) fn host_init() -> Option<InitKind> {
    let comm = std::fs::read_to_string("/proc/1/comm").ok()?;
    let comm = comm.trim().to_ascii_lowercase();
    match comm.as_str() {
        "systemd" => Some(InitKind::Systemd),
        "init" | "openrc-init" => Some(InitKind::Openrc),
        "runit" | "runit-init" => Some(InitKind::Runit),
        "s6-svscan" | "s6" => Some(InitKind::S6),
        "dinit" => Some(InitKind::Dinit),
        _ => None,
    }
}

// ── Profile data files ────────────────────────────────────────────────────────

/// One `services` line: canonical name -> units under this profile's init.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ServiceEntry {
    pub(crate) canonical: String,
    pub(crate) units: Vec<String>,
}

/// Parse a profile `services` file. Lines:
/// `# comment`, `name = unit [unit …]`. An invalid line is skipped with
/// a warning; a duplicate canonical name keeps the first one (leaf
/// profiles are merged later by `profile::load_dir`, which overrides).
pub(crate) fn load_services(dir: &Path) -> Vec<ServiceEntry> {
    let path = dir.join(SERVICES_FILE);
    let Ok(text) = crate::read_to_string_nofollow(&path) else {
        return Vec::new();
    };
    let mut out: Vec<ServiceEntry> = Vec::new();
    for (line_no, line) in text.lines().enumerate() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let Some((name, units)) = t.split_once('=') else {
            eprintln!(
                "{} profile {}:{}: services entry without '=' ('{}' - skipped)",
                ">>> Warning:".t_yellow().bold(),
                path.display(),
                line_no + 1,
                t
            );
            continue;
        };
        let name = name.trim();
        let units: Vec<String> = units.split_whitespace().map(str::to_string).collect();
        let unit_ok = |u: &str| crate::helper::validate::unit_name(u).is_ok();
        if crate::helper::validate::unit_name(name).is_err() || units.is_empty() || !units.iter().all(|u| unit_ok(u)) {
            eprintln!(
                "{} profile {}:{}: unusable services entry '{}' (skipped)",
                ">>> Warning:".t_yellow().bold(),
                path.display(),
                line_no + 1,
                t
            );
            continue;
        }
        if !out.iter().any(|e| e.canonical == name) {
            out.push(ServiceEntry {
                canonical: name.to_string(),
                units,
            });
        }
    }
    out
}

// ── Unit <-> enabled matching ─────────────────────────────────────────────────

/// True if `unit` is in `enabled`, either verbatim, by bare name
/// (`sshd.service` matches enabled `sshd.service` *and* `sshd`), or by
/// suffix (`sshd` matches enabled `sshd.service`). The last case covers
/// profile maps that spell units the way the init's tooling does while
/// the scan picked up a different spelling of the same service.
fn unit_enabled(unit: &str, enabled: &HashSet<String>) -> bool {
    if enabled.contains(unit) {
        return true;
    }
    if let Some(bare) = unit_suffix_bare(unit)
        && enabled.contains(bare)
    {
        return true;
    }
    if unit_suffix_bare(unit).is_none() {
        for suf in [".service", ".socket", ".timer"] {
            if enabled.contains(&format!("{unit}{suf}")) {
                return true;
            }
        }
    }
    false
}

/// Strip a systemd-style unit suffix; `None` when there is none.
fn unit_suffix_bare(unit: &str) -> Option<&str> {
    for kind in InitKind::ALL {
        for suf in kind.unit_suffixes() {
            if !suf.is_empty()
                && let Some(bare) = unit.strip_suffix(suf)
                && !bare.is_empty()
            {
                return Some(bare);
            }
        }
    }
    None
}

// ── Switch plan ───────────────────────────────────────────────────────────────

/// System-level services that whichever init stack is installed re-provides
/// on its own (udev/dbus/logind plumbing). Never reported as manual work.
const STACK_SVCS: [&str; 8] = [
    "dbus",
    "udev",
    "udevd",
    "udev-trigger",
    "udev-settle",
    "udev-monitor",
    "elogind",
    "systemd-logind",
];

/// What switching between two init profiles will do.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct SwitchPlan {
    pub(crate) old_init: InitKind,
    pub(crate) new_init: InitKind,
    /// Old-profile leaf dir (for the summary).
    pub(crate) old_leaf: PathBuf,
    /// New-profile leaf dir (the symlink target).
    pub(crate) new_leaf: PathBuf,
    /// Old-init stack packages to uninstall (installed, not part of the
    /// new profile, not frozen/protected).
    pub(crate) remove_pkgs: Vec<String>,
    /// New-init stack packages missing from the system (installed as
    /// dependencies of the profile, never written to world).
    pub(crate) install_pkgs: Vec<String>,
    /// (canonical, old units) to disable under the old init.
    pub(crate) svc_off: Vec<(String, Vec<String>)>,
    /// (canonical, new units) to enable under the new init.
    pub(crate) svc_on: Vec<(String, Vec<String>)>,
    /// Enabled services the profile map does not know: reported for
    /// manual migration, never touched automatically.
    pub(crate) svc_manual: Vec<String>,
    /// Repos the new profile expects that the old one did not list
    /// (from `repos` profile files): check repos.conf / pacman.conf.
    pub(crate) repos_add: Vec<String>,
    /// Repos the old profile listed that the new one does not: likely
    /// stale init-service repos after the switch.
    pub(crate) repos_drop: Vec<String>,
    /// Repo provision packages (keyrings, mirrorlists) missing from the
    /// system: installed best-effort during the switch, warning only.
    pub(crate) provision_missing: Vec<String>,
    /// True when the enabled-services scan came back empty (unknown
    /// layout): nothing will be migrated automatically.
    pub(crate) enabled_unknown: bool,
}

/// Build the plan for `old -> new`. `installed` / `enabled` come from
/// the caller so the plan stays testable. `None` = nothing to migrate
/// (same init or a profile without `INIT=`).
pub(crate) fn plan_switch(
    old: &crate::profile::Profile,
    new: &crate::profile::Profile,
    installed: &[String],
    enabled: &[String],
) -> Option<SwitchPlan> {
    let (old_init, new_init) = match (old.init, new.init) {
        (Some(o), Some(n)) if o != n => (o, n),
        _ => return None,
    };
    let old_leaf = old
        .chain
        .last()
        .cloned()
        .unwrap_or_else(|| PathBuf::from("<unknown>"));
    let new_leaf = new
        .chain
        .last()
        .cloned()
        .unwrap_or_else(|| PathBuf::from("<unknown>"));

    let installed: HashSet<&String> = installed.iter().collect();
    let frozen: HashSet<String> = crate::hold::freeze_list()
        .exact_ignore_names()
        .into_iter()
        .collect();
    let new_bares: HashSet<String> = new
        .packages
        .iter()
        .cloned()
        .chain(new.init_packages.iter().cloned())
        .collect();

    // Old init stack: drop what is installed, not kept by the new
    // profile and not frozen (protected already follows the NEW profile
    // once the symlink is swapped, and old-init packages are not in it).
    let remove_pkgs: Vec<String> = old
        .init_packages
        .iter()
        .filter(|n| installed.contains(n))
        .filter(|n| !new_bares.contains(*n))
        .filter(|n| !frozen.contains(*n))
        .cloned()
        .collect();

    let install_pkgs: Vec<String> = new
        .init_packages
        .iter()
        .filter(|n| !installed.contains(*n))
        .cloned()
        .collect();

    let enabled_set: HashSet<String> = enabled.iter().cloned().collect();

    // Old units that are actually enabled right now.
    let mut svc_off: Vec<(String, Vec<String>)> = Vec::new();
    let mut covered: HashSet<String> = HashSet::new();
    for e in &old.services {
        let on: Vec<String> = e
            .units
            .iter()
            .filter(|u| unit_enabled(u, &enabled_set))
            .cloned()
            .collect();
        for u in &on {
            covered.insert(u.clone());
            if let Some(bare) = unit_suffix_bare(u) {
                covered.insert(bare.to_string());
            }
        }
        if !on.is_empty() {
            svc_off.push((e.canonical.clone(), on));
        }
    }

    // Same canonical names enabled under the new init (units may differ).
    let mut svc_on: Vec<(String, Vec<String>)> = Vec::new();
    for (canonical, _old_units) in &svc_off {
        if let Some(ne) = new.services.iter().find(|e| &e.canonical == canonical) {
            svc_on.push((canonical.clone(), ne.units.clone()));
        }
    }

    // Enabled services the map does not know: the user decides. Init
    // stack plumbing (udev, dbus, elogind...) is re-provided by the new
    // stack and is not listed as manual work.
    let stack: HashSet<String> = old
        .init_packages
        .iter()
        .cloned()
        .chain(new.init_packages.iter().cloned())
        .collect();
    let svc_manual: Vec<String> = enabled
        .iter()
        .filter(|n| !covered.contains(*n))
        .filter(|n| !stack.contains(*n) && !STACK_SVCS.contains(&n.as_str()))
        .cloned()
        .collect();

    // Repo layer: rival init stacks often live in different repos (and
    // come with their own keyrings/mirrorlists). The plan only reports
    // and best-effort-installs provision packages; repo config itself is
    // never rewritten behind the user's back.
    let repos_add: Vec<String> = new
        .repos
        .iter()
        .filter(|r| !old.repos.contains(*r))
        .cloned()
        .collect();
    let repos_drop: Vec<String> = old
        .repos
        .iter()
        .filter(|r| !new.repos.contains(*r))
        .cloned()
        .collect();
    let provision_missing: Vec<String> = new
        .provision_pkgs
        .iter()
        .filter(|p| !installed.contains(*p))
        .cloned()
        .collect();

    Some(SwitchPlan {
        old_init,
        new_init,
        old_leaf,
        new_leaf,
        remove_pkgs,
        install_pkgs,
        svc_off,
        svc_on,
        svc_manual,
        repos_add,
        repos_drop,
        provision_missing,
        enabled_unknown: enabled.is_empty(),
    })
}

// ── Plan output + execution ──────────────────────────────────────────────────

fn units_str(units: &[String]) -> String {
    units.join(" ")
}

/// Print the plan table (Portage-style `>>>` blocks).
fn print_plan(plan: &SwitchPlan) {
    println!(
        "{} profile switch: {} -> {}  (init: {} -> {})",
        ">>>".t_green().bold(),
        plan.old_leaf.display(),
        plan.new_leaf.display(),
        plan.old_init.as_str(),
        plan.new_init.as_str()
    );
    if plan.enabled_unknown {
        println!(
            "  {} no enabled services found for {} - service migration is on you",
            "Warning:".t_yellow().bold(),
            plan.old_init.as_str()
        );
    }
    if let Some(host) = host_init()
        && host != plan.new_init
    {
        println!(
            "  note: the host runs {} right now - new services are enabled at boot level only",
            host.as_str()
        );
    }
    if plan.remove_pkgs.is_empty() {
        println!("  1. uninstall old-init packages: none");
    } else {
        println!(
            "  1. uninstall old-init packages ({}): {}",
            plan.remove_pkgs.len(),
            plan.remove_pkgs.join(" ")
        );
    }
    if plan.install_pkgs.is_empty() {
        println!("  2. install new-init packages: none");
    } else {
        println!(
            "  2. install new-init packages ({}): {}",
            plan.install_pkgs.len(),
            plan.install_pkgs.join(" ")
        );
    }
    if plan.svc_off.is_empty() {
        println!("  3. disable old services: none");
    } else {
        println!("  3. disable old services ({}):", plan.svc_off.len());
        for (canonical, units) in &plan.svc_off {
            println!("     {} <- {}", units_str(units), canonical);
        }
    }
    if plan.svc_on.is_empty() {
        println!("  4. enable new services: none");
    } else {
        println!("  4. enable new services ({}):", plan.svc_on.len());
        for (canonical, units) in &plan.svc_on {
            println!("     {} -> {}", canonical, units_str(units));
        }
    }
    if !plan.svc_manual.is_empty() {
        println!(
            "     {}: migrate by hand (not in the profile services map)",
            plan.svc_manual.join(", ")
        );
    }
    if !plan.repos_add.is_empty() || !plan.repos_drop.is_empty() {
        let mut parts = Vec::new();
        if !plan.repos_add.is_empty() {
            parts.push(format!("enter: {}", plan.repos_add.join(" ")));
        }
        if !plan.repos_drop.is_empty() {
            parts.push(format!("retire: {}", plan.repos_drop.join(" ")));
        }
        println!(
            "  5. repos ({}) - check /etc/portage/repos.conf and pacman.conf, keys + mirrorlists go with them",
            parts.join(", ")
        );
    } else {
        println!("  5. repos: unchanged (verify keys/mirrorlists are current)");
    }
    if plan.provision_missing.is_empty() {
        println!("     repo provision packages: all present");
    } else {
        println!(
            "     repo provision missing (installed best-effort): {}",
            plan.provision_missing.join(" ")
        );
    }
    println!("  6. repoint {} at the new profile", crate::profile::MAKE_PROFILE);
    println!(
        "  note: the rest of the new @system comes with `emerge -u @world`"
    );
}

/// One confirmation for the whole plan (default No: a profile switch
/// rebuilds the init stack and must never happen by accident).
fn confirm() -> bool {
    print!(">>> Proceed with the profile switch? [y/N] ");
    std::io::stdout().flush().ok();
    matches!(
        crate::read_line_raw().trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    )
}

/// Execute an approved plan. The symlink is swapped first so masks and
/// protection follow the NEW profile for the package operations.
fn execute(plan: &SwitchPlan) -> Result<(), String> {
    crate::profile::apply_leaf(&plan.new_leaf)?;

    // 1. Old services off (they belong to packages we are about to remove).
    for (_canonical, units) in &plan.svc_off {
        if let Err(e) = crate::rootops::service_ctl(false, plan.old_init.as_str(), units) {
            eprintln!(
                "{} disabling {} ({}): {}",
                ">>> Warning:".t_yellow().bold(),
                plan.old_init.as_str(),
                units_str(units),
                e
            );
        }
    }

    // 2. Old init stack out. Plain remove: refuses while anything still
    // needs a package, which is exactly the safety we want here.
    if !plan.remove_pkgs.is_empty() {
        if let Err(e) = crate::rootops::remove(
            crate::helper::validate::RemoveMode::Plain,
            &plan.remove_pkgs,
            &mut |_| {},
        ) {
            return Err(format!(
                "removing the old init stack failed ({}): {} - the profile symlink is already switched; fix and rerun, or use --depclean",
                plan.remove_pkgs.join(" "),
                e
            ));
        }
        // Old-init packages may still sit in world: they would be
        // reinstalled by the next `-u @world` behind our back.
        if let Err(e) = crate::world_set::remove_from_world_set(&plan.remove_pkgs) {
            eprintln!(
                "{} dropping old-init packages from world: {}",
                ">>> Warning:".t_yellow().bold(),
                e
            );
        }
    }

    // 3. New init stack in, as dependencies of the profile.
    if !plan.install_pkgs.is_empty() {
        if let Err(e) = crate::rootops::install(&plan.install_pkgs, true, &mut |_| {}) {
            return Err(format!(
                "installing the new init stack failed ({}): {} - fix and rerun `emerge -u @world`",
                plan.install_pkgs.join(" "),
                e
            ));
        }
    }

    // 4. Repo provision (keyrings, mirrorlists): best effort, a failure
    // (e.g. a blocker like pacman-mirrorlist vs artix-mirrorlist) never
    // aborts the switch - it is reported and left to the user.
    if !plan.provision_missing.is_empty() {
        if let Err(e) = crate::rootops::install(&plan.provision_missing, true, &mut |_| {}) {
            eprintln!(
                "{} installing repo provision packages ({}): {} - install them by hand before the first sync on the new repos",
                ">>> Warning:".t_yellow().bold(),
                plan.provision_missing.join(" "),
                e
            );
        }
    }

    // 5. New services/sockets on.
    for (_canonical, units) in &plan.svc_on {
        if let Err(e) = crate::rootops::service_ctl(true, plan.new_init.as_str(), units) {
            eprintln!(
                "{} enabling {} ({}): {}",
                ">>> Warning:".t_yellow().bold(),
                plan.new_init.as_str(),
                units_str(units),
                e
            );
        }
    }

    println!(
        "{} switched to {} (init: {})",
        ">>>".t_green().bold(),
        plan.new_leaf.display(),
        plan.new_init.as_str()
    );
    Ok(())
}

/// `--set-profile` / `eselect profile set` entry point: resolves the
/// spec, previews the target profile, and (when the init system
/// changes) shows the migration plan and asks once. `pretend` = plan
/// only, nothing is touched.
pub(crate) fn set_profile(spec: &str, pretend: bool) -> Result<(), String> {
    let target = crate::profile::resolve_set_spec(spec)?;
    let new = crate::profile::load_dir(&target).ok_or_else(|| {
        format!(
            "cannot load target profile {} (no parent chain?)",
            target.display()
        )
    })?;

    let old = match crate::profile::current() {
        Some(p) => p,
        // Nothing to migrate from: behave like the plain swap.
        None => {
            if pretend {
                return Ok(());
            }
            return crate::profile::apply_leaf(&target);
        }
    };

    let installed: Vec<String> = crate::alpm_db::installed_names().into_iter().collect();
    let enabled = old
        .init
        .map(|k| k.scan_enabled())
        .unwrap_or_default();

    let Some(plan) = plan_switch(old, &new, &installed, &enabled) else {
        if pretend {
            return Ok(());
        }
        // Same init (or profiles without INIT=): plain swap.
        return crate::profile::apply_leaf(&target);
    };

    print_plan(&plan);
    if pretend {
        println!(">>> Pretend only: nothing done.");
        return Ok(());
    }
    if !confirm() {
        return Err("profile switch aborted - make.profile unchanged".to_string());
    }
    execute(&plan)
}

// ── filesystem helpers ────────────────────────────────────────────────────────

fn list_dirs(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                out.push(e.path());
            }
        }
    }
    out.sort();
    out
}

/// Names of symlink entries directly inside `dir` (missing dir = none).
fn list_symlink_names(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.file_type()
                .map(|t| t.is_symlink())
                .unwrap_or(false)
            {
                out.push(e.file_name().to_string_lossy().into_owned());
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

// ── tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::Profile;

    fn prof(
        init: Option<InitKind>,
        init_packages: &[&str],
        packages: &[&str],
        services: Vec<ServiceEntry>,
        leaf: &str,
    ) -> Profile {
        Profile {
            chain: vec![PathBuf::from(leaf)],
            system: packages.iter().map(|s| s.to_string()).collect(),
            packages: packages.iter().map(|s| s.to_string()).collect(),
            masks: Vec::new(),
            defaults: Vec::new(),
            init,
            init_packages: init_packages.iter().map(|s| s.to_string()).collect(),
            services,
            repos: Vec::new(),
            provision_pkgs: Vec::new(),
        }
    }

    fn svc(canonical: &str, units: &[&str]) -> ServiceEntry {
        ServiceEntry {
            canonical: canonical.to_string(),
            units: units.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn init_kind_roundtrip() {
        for k in InitKind::ALL {
            assert_eq!(InitKind::from_str(k.as_str()), Some(k));
        }
        assert_eq!(InitKind::from_str("s6-rc"), Some(InitKind::S6));
        assert_eq!(InitKind::from_str("SystemD"), Some(InitKind::Systemd));
        assert_eq!(InitKind::from_str("sysvinit"), None);
    }

    #[test]
    fn services_file_parses() {
        let dir = std::env::temp_dir().join(format!("ae-init-svc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(SERVICES_FILE),
            "# map\nNetworkManager = NetworkManager.service\ncronie = cronie.service cronie.socket\n\nbad line\nx = ../evil\n",
        )
        .unwrap();
        let sv = load_services(&dir);
        assert_eq!(sv.len(), 2);
        assert_eq!(sv[0].canonical, "NetworkManager");
        assert_eq!(sv[0].units, vec!["NetworkManager.service"]);
        assert_eq!(
            sv[1].units,
            vec!["cronie.service".to_string(), "cronie.socket".to_string()]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unit_enabled_matches_bare_and_full() {
        let en: HashSet<String> = ["sshd.service".to_string(), "cronie".to_string()]
            .into_iter()
            .collect();
        assert!(unit_enabled("sshd.service", &en));
        assert!(unit_enabled("sshd", &en));
        assert!(unit_enabled("cronie", &en));
        assert!(unit_enabled("cronie.service", &en));
        assert!(!unit_enabled("sshd.socket", &en));
        assert!(!unit_enabled("cups.service", &en));
    }

    #[test]
    fn plan_is_none_for_same_init_or_missing() {
        let a = prof(Some(InitKind::Openrc), &["openrc"], &["openrc"], vec![], "a");
        let b = prof(Some(InitKind::Openrc), &["openrc"], &["openrc"], vec![], "b");
        let none = prof(None, &[], &[], vec![], "n");
        assert!(plan_switch(&a, &b, &[], &[]).is_none());
        assert!(plan_switch(&a, &none, &[], &[]).is_none());
        assert!(plan_switch(&none, &a, &[], &[]).is_none());
    }

    #[test]
    fn plan_full_openrc_to_systemd() {
        let old = prof(
            Some(InitKind::Openrc),
            &["openrc", "sysvinit", "eudev", "dbus"],
            &["openrc", "sysvinit", "eudev", "dbus", "bash"],
            vec![
                svc("sshd", &["sshd"]),
                svc("cronie", &["cronie"]),
                svc("dbus", &["dbus"]),
            ],
            "old",
        );
        let new = prof(
            Some(InitKind::Systemd),
            &["systemd", "systemd-libs", "systemd-sysvcompat", "dbus"],
            &["systemd", "systemd-libs", "systemd-sysvcompat", "dbus", "bash"],
            vec![
                svc("sshd", &["sshd.service"]),
                svc("cronie", &["cronie.service", "cronie.socket"]),
                svc("dbus", &["dbus.service", "dbus.socket"]),
            ],
            "new",
        );
        let installed = vec![
            "openrc".to_string(),
            "sysvinit".to_string(),
            "eudev".to_string(),
            "dbus".to_string(),
            "bash".to_string(),
        ];
        let enabled = vec!["sshd".to_string(), "cronie".to_string(), "udev".to_string()];

        let p = plan_switch(&old, &new, &installed, &enabled).expect("plan");
        // dbus is shared: not removed, not installed.
        assert_eq!(p.remove_pkgs, vec!["openrc", "sysvinit", "eudev"]);
        assert_eq!(
            p.install_pkgs,
            vec!["systemd", "systemd-libs", "systemd-sysvcompat"]
        );
        assert_eq!(
            p.svc_off,
            vec![
                ("sshd".to_string(), vec!["sshd".to_string()]),
                ("cronie".to_string(), vec!["cronie".to_string()])
            ]
        );
        assert_eq!(
            p.svc_on,
            vec![
                ("sshd".to_string(), vec!["sshd.service".to_string()]),
                (
                    "cronie".to_string(),
                    vec![
                        "cronie.service".to_string(),
                        "cronie.socket".to_string()
                    ]
                )
            ]
        );
        // udev belongs to the old init stack, not manual work.
        assert_eq!(p.svc_manual, Vec::<String>::new());
    }

    #[test]
    fn plan_keeps_frozen_and_unknown_services() {
        let old = prof(
            Some(InitKind::Openrc),
            &["openrc", "eudev"],
            &["openrc", "eudev"],
            vec![svc("sshd", &["sshd"])],
            "old",
        );
        let new = prof(
            Some(InitKind::Systemd),
            &["systemd", "dbus"],
            &["systemd", "dbus"],
            vec![svc("sshd", &["sshd.service"])],
            "new",
        );
        let installed = vec!["openrc".to_string(), "eudev".to_string()];
        let enabled = vec!["sshd".to_string(), "mysvc".to_string()];

        let p = plan_switch(&old, &new, &installed, &enabled).expect("plan");
        assert_eq!(p.remove_pkgs, vec!["openrc", "eudev"]);
        assert_eq!(p.svc_manual, vec!["mysvc".to_string()]);
    }

    #[test]
    fn plan_skips_absent_packages() {
        let old = prof(
            Some(InitKind::Openrc),
            &["openrc", "sysvinit"],
            &["openrc"],
            vec![],
            "old",
        );
        let new = prof(
            Some(InitKind::Runit),
            &["runit", "eudev"],
            &["runit", "eudev"],
            vec![],
            "new",
        );
        // sysvinit not installed -> nothing to remove for it; openrc is
        // installed and leaves; runit+eudev are installed.
        let installed = vec!["openrc".to_string()];
        let p = plan_switch(&old, &new, &installed, &[]).expect("plan");
        assert_eq!(p.remove_pkgs, vec!["openrc"]);
        assert_eq!(p.install_pkgs, vec!["runit", "eudev"]);
        assert!(p.enabled_unknown);
    }

    #[test]
    fn plan_reports_repo_changes_and_provision() {
        let mut old = prof(
            Some(InitKind::Openrc),
            &["openrc", "eudev"],
            &["openrc"],
            vec![],
            "old",
        );
        old.repos = vec![
            "system".to_string(),
            "world-openrc".to_string(),
            "galaxy".to_string(),
        ];
        old.provision_pkgs = vec!["artix-keyring".to_string()];
        let mut new = prof(
            Some(InitKind::Systemd),
            &["systemd", "dbus"],
            &["systemd"],
            vec![],
            "new",
        );
        new.repos = vec!["system".to_string(), "world".to_string(), "galaxy".to_string()];
        new.provision_pkgs = vec!["artix-keyring".to_string(), "artix-mirrorlist".to_string()];

        let installed = vec!["openrc".to_string(), "artix-keyring".to_string()];
        let p = plan_switch(&old, &new, &installed, &[]).expect("plan");
        assert_eq!(p.repos_add, vec!["world".to_string()]);
        assert_eq!(p.repos_drop, vec!["world-openrc".to_string()]);
        assert_eq!(p.provision_missing, vec!["artix-mirrorlist".to_string()]);
    }

    #[test]
    fn init_packages_profile_file_roundtrip() {
        // profile::load_init_packages is exercised through load_dir.
        let base = std::env::temp_dir().join(format!("ae-init-prof-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let leaf = base.join("leaf");
        std::fs::create_dir_all(&leaf).unwrap();
        std::fs::write(
            leaf.join(crate::init::INIT_PACKAGES_FILE),
            "openrc\nsysvinit\ncat/pkg-dup\n# comment\ncat/pkg-dup\n",
        )
        .unwrap();
        std::fs::write(leaf.join("make.defaults"), "INIT=openrc\nARCH=amd64\n").unwrap();
        let p = crate::profile::load_dir(&leaf).expect("profile");
        assert_eq!(p.init, Some(InitKind::Openrc));
        assert_eq!(
            p.init_packages,
            vec!["openrc".to_string(), "sysvinit".to_string(), "pkg-dup".to_string()]
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn leaf_services_override_parents() {
        let base = std::env::temp_dir().join(format!("ae-init-merge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let parent = base.join("parent");
        let leaf = base.join("leaf");
        std::fs::create_dir_all(&parent).unwrap();
        std::fs::create_dir_all(&leaf).unwrap();
        std::fs::write(
            parent.join(SERVICES_FILE),
            "sshd = sshd\ncups = cupsd\n",
        )
        .unwrap();
        std::fs::write(leaf.join("parent"), "../parent\n").unwrap();
        std::fs::write(leaf.join("packages"), "*bash\n").unwrap();
        std::fs::write(leaf.join(SERVICES_FILE), "sshd = sshd.socket\n").unwrap();
        let p = crate::profile::load_dir(&leaf).expect("profile");
        assert_eq!(p.services.len(), 2);
        let sshd = p.services.iter().find(|e| e.canonical == "sshd").unwrap();
        assert_eq!(sshd.units, vec!["sshd.socket"]);
        assert!(p.services.iter().any(|e| e.canonical == "cups"));
        let _ = std::fs::remove_dir_all(&base);
    }
}
