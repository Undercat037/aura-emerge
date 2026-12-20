/*
Copyright (C) 2026 Undercat037
This program is free software: you can redistribute it and/or modify
it under the terms of the GNU General Public License as published by
the Free Software Foundation, version 3 of the License

aura-emerge: A standalone Gentoo-style emerge package manager
for Arch Linux - installs from official repos, the AUR, and ABS;
scans PKGBUILDs for supply-chain attack patterns before building;
and runs untrusted build steps inside a bwrap sandbox.
*/

mod aefiles;
mod alpm_db;
mod aur;
mod bash_ast;
mod candy;
mod ccache;
mod config;
mod conflict;
mod helper;
mod hold;
mod init;
mod logbook;
mod mask;
mod news;
mod package_env;
mod packages;
mod privdrop;
mod profile;
mod progress;
mod repos;
mod revdep;
mod rootops;
mod runtime;
mod sandbox;
mod security;
mod syncdiag;
mod sysinfo;
mod theme;
mod world_set;

/// Shared blocking HTTP GET (replaces curl subprocesses). None on any failure.
mod http {
    use std::time::Duration;

    /// GET body as text, or None (non-2xx / timeout / network).
    pub(crate) fn get(url: &str, timeout_secs: u64) -> Option<String> {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(timeout_secs)))
            .build()
            .into();
        agent.get(url).call().ok()?.body_mut().read_to_string().ok()
    }
}

use crate::theme::Themed;
use clap::Parser;
use clap_complete::Shell;
use colored::Colorize;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, Write};
use std::process::{Command, Stdio};

use packages::*;
use security::*;
use world_set::*;

// ── Binary paths ───────────────────────────────────────────────────────

pub(crate) const PACMAN_BIN: &str = "/usr/bin/pacman";
pub(crate) const SUDO_BIN: &str = "/usr/bin/sudo";
pub(crate) const TEE_BIN: &str = "/usr/bin/tee";
pub(crate) const MV_BIN: &str = "/usr/bin/mv";
pub(crate) const RM_BIN: &str = "/usr/bin/rm";
pub(crate) const MAKEPKG_BIN: &str = "/usr/bin/makepkg";
pub(crate) const PKGCTL_BIN: &str = "/usr/bin/pkgctl";
pub(crate) const GPG_BIN: &str = "/usr/bin/gpg";
pub(crate) const PGP_KEYSERVER: &str = "keyserver.ubuntu.com";
pub(crate) const ABS_GITLAB_BASE: &str =
    "https://gitlab.archlinux.org/archlinux/packaging/packages";

// ── Files ─────────────────────────────────────────────────────────────────────

pub(crate) const WORLD_SET_FILE: &str = "/etc/portage/world";
/// Custom sets: /etc/portage/sets/<name> or <name>.set → `@<name>`.
pub(crate) const SETS_DIR: &str = "/etc/portage/sets";
// AUR/ABS build roots: packages::aur_build_base()/abs_build_base().
pub(crate) const WORLD_SET_TMP: &str = "/etc/portage/world.tmp";
/// Never-install list; see `mask.rs`.
pub(crate) const MASK_FILE: &str = mask::MASK_FILE;
pub(crate) const RESUME_FILE: &str = "/etc/portage/resume.state";
pub(crate) const RESUME_TMP: &str = "/etc/portage/resume.state.tmp";
pub(crate) const LASTACTION_FILE: &str = "/etc/portage/lastaction.state";
pub(crate) const LASTACTION_TMP: &str = "/etc/portage/lastaction.state.tmp";
pub(crate) const PACMAN_CONF: &str = "/etc/pacman.conf";
pub(crate) const MAKEPKG_CONF_SYSTEM: &str = "/etc/makepkg.conf";
pub(crate) const BASH_BIN: &str = "/usr/bin/bash";
pub(crate) const UNAME_BIN: &str = "/usr/bin/uname";

// ── CLI ───────────────────────────────────────────────────────────────────────

/// Longer DESCRIPTION section for the man page (clap_mangen) - the plain
/// `///` doc comment on `Cli` below is used for the one-line NAME/about.
const LONG_ABOUT: &str = "\
aura-emerge is a standalone Gentoo-style emerge front end for Arch Linux: it drives \
libalpm directly for official-repo packages, and builds AUR and ABS packages itself \
(git clone/checkout, a PKGBUILD supply-chain scan, then a bwrap-sandboxed build) \
rather than shelling out to another AUR helper. \
It tracks every explicitly requested package in /etc/portage/world, independent \
of whatever the package db's own dependency graph currently looks like.\n\n\
libalpm runs the normal package hooks (depmod, DKMS, dracut/mkinitcpio, \
grub-mkconfig, …) on every install, remove, -U and -Su. Hook directories are \
/usr/share/libalpm/hooks/, /etc/pacman.d/hooks/, and /etc/portage/hooks/ \
(see FILES).\n\n\
The frontend never works as root: libalpm work (install, remove, sync, upgrade, \
-U, signature checks) goes through a small root helper that validates every \
request and enforces package.mask itself, while the resolver, AUR/ABS builds, \
the sandbox and all caches run as your user.\n\n\
Three operations that look similar are kept deliberately distinct: refreshing the \
package databases (--sync), upgrading everything already installed (-u / -u @world), \
and making sure this machine actually has everything world says it should \
(bare @world).";

/// EXTRA section appended after OPTIONS in the man page - worked examples and
/// the @world / custom-sets explanation that doesn't fit as a single flag's help.
const AFTER_HELP: &str = "\
WORLD.SET AND @world
    Every package installed through the normal install path is recorded in
    world as repo/name (e.g. extra/firefox, aur/ayugram-desktop-bin,
    abs/nano-custom). @world has two distinct meanings:

    emerge @world (bare, no -u) -- provision. Installs whatever world
    lists that isn't already on this system; nothing already installed is
    touched. Point world at a synced dotfiles repo and run this on a
    freshly installed machine to pull in the whole package set in one shot.

    emerge -u @world -- upgrade. Upgrades everything already installed
    (official repos + AUR). Does not read world. A bare `emerge -u` names
    nothing to upgrade and prints this usage, as Portage does.

    emerge --sync -- just refreshes the databases, independent of the above.

CUSTOM SETS
    A file /etc/portage/sets/<name> or <name>.set (one package atom per
    line, '#' comments allowed; having both is an error) is invoked as
    @<name>, and can be combined with other
    sets and plain package names in the same command. A set file may name
    other sets as @other (expanded recursively, cycle-safe); installing
    @name records @name in world, so its members stay depclean-protected
    until removed from the set file. --list-sets prints
    every set currently available. --regen-sets @<name> re-resolves and
    rewrites the repository prefix on every entry in that set file (same
    idea as --regen-world, but for a custom set instead of world).
    By default this only patches prefixes in place -- line order, '#'
    comments, and blank-line grouping are all preserved. Add --regen-sort
    to also alphabetically re-sort the file (this drops comments and
    blank-line grouping, since a sorted flat list can't keep them
    meaningfully attached to anything). --regen-sort is a modifier, not a
    standalone action -- it only does something alongside --regen-sets.

UNRESOLVED (Err/) PACKAGES AND --err-install
    An entry can end up in world (or get written back by --regen-world
    / --regen-sets) as Err/<name> when it's installed locally but its
    source repo couldn't be determined, or as a bare <name> with no prefix
    at all when it isn't installed and no repo could be found for it
    either. During provisioning (emerge @world / emerge @<name>), a bare
    <name> entry is always resolved the normal way (official repos first,
    AUR on a miss) since there's nothing to lose by trying. An Err/<name>
    entry is more suspect -- it was already installed from *somewhere*
    unknown -- so by default it's only listed, not touched. Pass --err-install
    to have those installed the normal way too.

SOURCE PREFIXES
    A package may carry a prefix that picks its source: aur/<name>,
    abs/<name>, or <repo>/<name> (extra/nano, chaotic-aur/foo). They work
    in install commands, in world and set files, and in -s:
    emerge -s abs/nano searches ABS only, emerge -s emacs --repos searches
    official repos only. Masked hits are tagged [ Masked ]; -sv adds
    version, maintainer, votes, popularity and license for AUR packages.

PARALLEL JOBS
    --jobs=N runs up to N official-repo installs at once, --jobsa=N up to
    N AUR/ABS builds (both default to 1).
    Keep defaults in EMERGE_DEFAULT_OPTS. --load-average=X holds new builds
    back while the 1-minute load is above X. Progress is shown as
    '>>> Emerging (k of n, p%)' lines and a live Jobs footer
    ('>>> Jobs: N of M complete'). Quiet builds print a heartbeat every
    30s (pid, RSS); a build killed by a signal (OOM) is reported as such.
    If the helper refuses one package of a batch, the batch is retried one
    package at a time. --keep-going collects failures; --resume retries
    just those. Use --debug (or AE_DEBUG=1) for live compiler output.

REMOVING PACKAGES
    -C removes the named packages, -c removes orphans, --prune removes
    everything not in world. -C and -c wait 5 seconds (Ctrl-C aborts)
    unless -a or -p is given. -c never removes world entries, members of
    sets recorded in world, package.protect entries or profile packages;
    --show-protected lists them. With package arguments, -c is a
    dependency-aware unmerge: only packages that nothing else requires
    are removed (-cv lists reverse dependencies that block removal).

PROTECT AND FREEZE
    package.protect lists packages that must never be removed (-C, -c,
    --prune, conflict removals). package.freeze (and EMERGE_FREEZE in
    make.conf) holds packages at the installed version during -u, AUR/ABS
    rebuilds included. Syntax is that of package.mask. A one-time
    exemption: UNFREEZE='atom' emerge -u pkg lifts the freeze for that
    run only, the same way UNMASK='atom' overrides package.mask.

PROFILES
    /etc/portage/make.profile points at a profile directory (Portage
    layout: parent, packages, package.mask, package.protect,
    make.defaults). Profile package.mask supports -atom / !atom to drop
    a parent mask. --list-profiles lists them, --set-profile <N|PATH>
    selects one, @system installs the profile's * packages. Without the
    ae-eselect package, a built-in shim answers 'eselect profile
    list|set|show' (/usr/local/bin/eselect -> emerge).

AE FORCE
    When an install would overwrite a file no package owns, emerge asks
    whether to keep yours and save the package's copy as <file>.aenew.
    --aeforce moves your file to <file>.aeforce instead, --noaefile leaves
    no .ae* files. <file>.aepark is left by an interrupted install.
    --aelist lists these files, --aeclean [new|old|park|all] removes them.

LOCAL REPOS
    With FEATURES=localrepo in make.conf, every package built from the AUR,
    ABS or a local PKGBUILD (or taken from a --usepkg archive) is, after
    the audit and install, filed under /var/lib/aura-emerge/repos/ and that
    repo's database is refreshed: ae-aur (AUR), ae-abs (--abs), ae-local
    (--usepkgbuild, --usepkg). The directories are root-owned. A bare AUR
    install whose version is already in ae-aur is installed from there, with
    no clone or build (--edit and --pkgbuild-view force a rebuild; -B and -F
    never use local binaries). -C, -c and --prune also drop what they remove
    from the repos; --localrepo-clean drops entries that are no longer
    installed (-p lists, -a asks).
    To let pacman see the repos, list them in /etc/pacman.conf after the
    official repos, either with
        Include = /etc/portage/ae-repos.conf
    or with [ae-aur], [ae-abs] and [ae-local] sections, each with
    SigLevel = Never and Server = file:///var/lib/aura-emerge/repos/<name>.
    FEATURES is AE-only (never mapped to makepkg); tokens: localrepo, repos.

SCANNER
    Before an AUR/ABS build the PKGBUILD and .install are scanned (bash
    AST plus line heuristics, known-IOC list). When the checkout is on
    disk, every Makefile, patch and shell script in the package directory
    is scanned too (added lines of patches, patch headers, line
    continuations, odd bytes and hidden characters included). The built package is audited again before -U. --scan audits only
    and exits non-zero on any finding.

NEWS
    emerge --news fetches https://archlinux.org/feeds/news/ and lists the
    most recent items, marking unread ones. emerge --news <N> shows item N
    in full and marks it read; emerge --news all dismisses everything
    currently listed. Read/unread state lives in
    ~/.cache/aura-emerge/news.state (per-user, no root required).

EXAMPLES
    emerge neovim                   Install (official repos, falls back to AUR)
    emerge neovim-git --aur         Install explicitly from the AUR (the
                                     named package(s) plus any AUR-only
                                     dependencies, resolved recursively)
    emerge -apt neovim-git --aur    Preview as a dependency tree before
                                     building (-p exits before anything
                                     installs; -a is just muscle memory
                                     here). Add --deep to nest beyond
                                     direct dependencies
    emerge ayugram-desktop-bin --pkgbuild-view  Review the PKGBUILD (diff
                                     on rebuilds) and confirm before it's
                                     built
    emerge ayugram-desktop-bin --scan  Audit the PKGBUILD/.install only -
                                     no build, no install, exits non-zero
                                     on any finding
    emerge --usepkgbuild ./pkg  Build+install a local PKGBUILD checkout
                                     through the normal scanner+sandbox path
    emerge --batchinstall list.txt  Install every package atom listed in
                                     list.txt, one per line
    emerge -u @world --exclude linux --keep-going
                                     Upgrade everything except one package,
                                     without stopping the batch on the first
                                     build failure
    emerge --revdep-rebuild         Find + fix binaries linking against a
                                     library that no longer exists
    emerge -u @world --devel        Upgrade, and also rebuild installed
                                     -git/-hg/-svn/-bzr packages whose
                                     upstream has moved
    emerge --check-devel            Report which -git/-hg/-svn/-bzr
                                     packages are behind upstream, without
                                     rebuilding anything
    emerge @world                   Provision this machine from world
    emerge -u @world                Upgrade the whole system
    emerge @game-kit                Install a custom set
    emerge --prune                  Remove anything not tracked in world
    emerge -uat @world --sync       Sync, then upgrade (asks first)
    emerge -at aur/foo abs/nano @fonts --jobs=7 --jobsa=2
                                     Mixed sources and sets, parallel jobs
    emerge -pt pkg --deep --keep-going  Dependency tree, full depth
    emerge -s abs/nano              Search ABS only
    emerge -s cachyos-v3/nano       Search one repo, cut the rest off
    emerge -cp --show-protected     Preview orphans, list the protected ones
    emerge -C linux-zen             Remove a package (5s countdown)
    emerge @preserved-rebuild -a    Reinstall missing declared dependencies
    emerge --list-profiles          List profiles
    emerge --set-profile 12         Select profile number 12
    emerge --aelist                 List files left by AE Force
    emerge --localrepo-clean -p     List local-repo entries that are no longer installed
    emerge --info                   System, repos, make.conf and log stats
    emerge --news                  List Arch Linux news, newest first
    emerge --news 3                 Read news item 3 in full
    emerge --news all               Dismiss all news notifications

ALPM HOOKS
    libalpm executes every matching *.hook during trans_commit (install,
    remove, -U, -Su) — the usual libalpm mechanism. Search order:

        /usr/share/libalpm/hooks/           Package-shipped hooks
        /etc/pacman.d/hooks/                Admin hooks (HookDir in pacman.conf)
        /etc/portage/hooks/                 aura-emerge user hooks (same format)

    Earlier directories win on name collisions. Format: alpm-hooks(5).
    All three are registered even if pacman.conf sets no HookDir. Progress
    is printed as '>>> Running pre-transaction hooks...'.

FILES
    /etc/portage/world                      Explicitly-installed packages
    /etc/portage/sets/*                     Custom package sets (<name> or <name>.set)
    /etc/portage/make.conf                  Default flags (EMERGE_DEFAULT_OPTS) and
                                            build-env overrides (CFLAGS, MAKEFLAGS, ...);
                                            system path only (no per-user file)
    /etc/portage/package.mask               Never-install list (file, or a directory of files)
    /etc/portage/package.unmask             Exceptions to package.mask (and profile masks);
                                            one-time via UNMASK='atom' emerge …
    /etc/portage/package.protect            Never-remove list (-C/-c/--prune/conflicts)
    /etc/portage/package.freeze             Never-upgrade list (-u; EMERGE_FREEZE in
                                            make.conf; one-time via UNFREEZE='atom' emerge …)
    /etc/portage/make.profile               Symlink to active profile (packages, package.mask)
    /etc/portage/ae-repos.conf              Pacman Include for the local repos ae-aur/ae-abs/ae-local
                                            (FEATURES=localrepo; see LOCAL REPOS)
    /var/lib/aura-emerge/repos/<repo>/      Root-owned local repos (ae-aur, ae-abs, ae-local)
    /etc/portage/package.env                Per-package build-env overrides: `atom env...`
                                            (file, or a directory of files)
    /etc/portage/env/<name>                 Env files for package.env, make.conf syntax
    /etc/portage/hooks/                     User alpm hooks (*.hook); see ALPM HOOKS
    /etc/portage/resume.state                Saved state for --resume
    /etc/portage/lastaction.state            Last install/unmerge/depclean step, for --undo
    /usr/share/libalpm/hooks/               System alpm hooks (from packages)
    /etc/pacman.d/hooks/                    Admin alpm hooks (HookDir)
    /var/log/emerge.log                     Append-only merge/unmerge event log, with
                                            build time for AUR/ABS packages; stats
                                            shown in --info
    ~/.cache/aura-emerge/pkgbuild-view/     Last-shown PKGBUILDs (for --pkgbuild-view diffs)
    ~/.cache/aura-emerge/devel.state        Last-checked upstream refs (--devel/--check-devel)
    ~/.cache/aura-emerge/news.state         Read/unread Arch news items
    ~/.cache/aura-emerge/build/aur/         Persistent AUR checkouts (git fetch+reset
                                            between runs; scanned, then built in bwrap)
    ~/.cache/aura-emerge/build/abs/         Persistent ABS checkouts (git pull / pkgctl)
    ~/.cache/aura-emerge/sources/<pkgbase>/ Default SRCDEST per package (tarballs + VCS);
                                            absolute SRCDEST in makepkg.conf overrides;
                                            wipe all with --clean-source-cache
    ~/.cache/aura-emerge/packages/<pkgbase>/ Default PKGDEST per package; absolute PKGDEST
                                            in makepkg.conf overrides
    All ~/.cache paths honor $XDG_CACHE_HOME when set.

INSTALLATION
    Built with `cargo build --release`; the resulting binary is installed as
    /usr/bin/emerge (root-owned, mode 755: the helper refuses to start
    otherwise), with /usr/bin/portageq symlinked to it, and
    /usr/local/bin/eselect too unless a real eselect (ae-eselect) is
    installed; emerge then also answers as the portageq and eselect shims.

    Everything below is generated straight from this Cli definition at
    install time (never hand-edited, so none of it can drift from
    --help):
        emerge --gen-completions bash | sudo tee /usr/share/bash-completion/completions/emerge
        emerge --gen-completions zsh | sudo tee /usr/share/zsh/site-functions/_emerge
        emerge --gen-completions fish | sudo tee /usr/share/fish/vendor_completions.d/emerge.fish
        emerge --gen-manpage | sudo tee /usr/share/man/man1/emerge.1 >/dev/null

AUTHOR
    Undercat037 <https://github.com/Undercat037/aura-emerge>";

/// A standalone Gentoo-style emerge package manager for Arch Linux - installs from official repos, the AUR, and ABS; scans PKGBUILDs for supply-chain attack patterns before building; and runs untrusted build steps inside a bwrap sandbox.
#[derive(Parser, Debug)]
#[command(
    name = "emerge",
    bin_name = "emerge",
    version = concat!(env!("CARGO_PKG_VERSION")),
    disable_help_flag = true,
    disable_version_flag = true,
    long_about = LONG_ABOUT,
    after_long_help = AFTER_HELP,
)]
struct Cli {
    /// Show help information
    #[arg(short = 'h', long = "help", action = clap::ArgAction::SetTrue)]
    help: bool,

    /// Show version
    #[arg(short = 'V', long = "version", action = clap::ArgAction::SetTrue)]
    version: bool,

    /// Search for packages
    #[arg(short = 's', long)]
    search: bool,

    /// Sync package database
    #[arg(long)]
    sync: bool,

    /// Force-refresh databases (-Syy)
    #[arg(long)]
    refresh: bool,

    /// Update packages
    #[arg(short = 'u', long)]
    update: bool,

    /// Remove orphans; with package args, dependency-aware unmerge
    #[arg(short = 'c', long = "depclean")]
    depclean: bool,

    /// With -c: list orphans kept only because they are in world
    #[arg(long = "show-protected", requires = "depclean")]
    show_protected: bool,

    /// Remove specific packages
    #[arg(short = 'C', long = "unmerge")]
    unmerge: bool,

    /// Pretend (dry run)
    #[arg(short = 'p', long = "pretend")]
    pretend: bool,

    /// Ask before applying changes
    #[arg(short = 'a', long = "ask")]
    ask: bool,

    /// Keep sudo timestamp warm (refresh every 60s) for long runs
    #[arg(long = "sudoloop")]
    sudoloop: bool,

    /// Install as dependency (skip world)
    #[arg(short = '1', long = "oneshot")]
    oneshot: bool,

    /// Force AUR only
    #[arg(long = "aur")]
    aur: bool,

    /// Audit PKGBUILD/.install only (no build); non-zero on findings
    #[arg(long = "scan")]
    scan: bool,

    /// With `-u`: also rebuild -git/-hg/-svn/-bzr whose upstream moved
    #[arg(long = "devel")]
    devel: bool,

    /// Report devel packages with upstream drift (no rebuild)
    #[arg(long = "check-devel")]
    check_devel: bool,

    /// Official repos only (never AUR)
    #[arg(long = "repos")]
    repos: bool,

    /// Build from ABS source
    #[arg(long = "abs")]
    abs: bool,

    /// Skip PGP checks on ABS builds (--skippgpcheck)
    #[arg(long = "skippgp")]
    skippgp: bool,

    /// Auto-import missing PGP keys before --abs builds
    #[arg(long = "autopgp")]
    autopgp: bool,

    /// On a repo signature error during a build: force-refresh the databases,
    /// reinstall the *-keyring packages and retry the build once
    #[arg(long = "autokeyring")]
    autokeyring: bool,

    /// Disable bwrap; plain unisolated makepkg. Also the explicit way
    /// past the confirmed unaudited-makepkg -si fallback (a PKGBUILD
    /// with unresolvable static dependencies refuses to build without it
    /// unless confirmed interactively)
    #[arg(long = "no-sandbox")]
    no_sandbox: bool,

    /// No network during build()/check()/package() (prepare still has net)
    #[arg(long = "unshare-net-build")]
    unshare_net_build: bool,

    /// Edit PKGBUILD in $EDITOR before build (top-level only; regenerates .SRCINFO)
    #[arg(long = "edit")]
    edit: bool,

    /// With --edit: do not regenerate .SRCINFO after save
    #[arg(long = "skip-srcinfo-regen")]
    skip_srcinfo_regen: bool,

    /// Show/diff PKGBUILD and confirm before build (top-level only)
    #[arg(long = "pkgbuild-view")]
    pkgbuild_view: bool,

    /// Build+install local PKGBUILD dir (scanner + bwrap); world local/ unless -1
    #[arg(long = "usepkgbuild", value_name = "PATH", value_hint = clap::ValueHint::DirPath)]
    usepkgbuild: Option<String>,

    /// Install local .pkg.tar.* archive(s) through audit + helper -U, in one
    /// transaction (dependencies among them are resolved together). A
    /// directory means every archive in it (e.g. an `-f --outdistfiles`
    /// result). With `-O`: exactly one archive, no dependency check.
    /// World Err/ unless -1
    #[arg(
        long = "usepkg",
        value_name = "FILE",
        value_hint = clap::ValueHint::FilePath,
        num_args = 1..
    )]
    usepkg: Vec<String>,

    /// Verbose / detailed search info (-sv)
    #[arg(short = 'v', long = "verbose")]
    verbose: bool,

    /// Update, but skip packages already at the same or newer version
    #[arg(short = 'n', long = "noreplace")]
    noreplace: bool,

    /// AE Force: move files that block an install to <file>.aeforce
    #[arg(long = "aeforce")]
    aeforce: bool,

    /// AE Force: leave no .ae* files (keep old, drop new; with --aeforce drop old)
    #[arg(long = "noaefile")]
    noaefile: bool,

    /// List files left by AE Force (.aenew / .aeforce / .aepark)
    #[arg(long = "aelist")]
    aelist: bool,

    /// Remove AE Force files: new | old | park | all
    #[arg(long = "aeclean", value_name = "KIND", num_args = 0..=1, default_missing_value = "all")]
    aeclean: Option<String>,

    /// Also install optional dependencies of official-repo packages
    #[arg(long = "with-optdeps")]
    with_optdeps: bool,

    /// Gentoo compat: accepted, no effect
    #[arg(short = 'N', long = "newuse")]
    newuse: bool,

    /// Gentoo compat: accepted, no effect
    #[arg(short = 'e', long = "emptytree")]
    emptytree: bool,

    /// Resume interrupted merge
    #[arg(long = "resume")]
    resume: bool,

    /// Skip first package on resume
    #[arg(long = "skipfirst")]
    skipfirst: bool,

    /// Undo last install/unmerge/depclean (one step; -u not reversible)
    #[arg(long = "undo")]
    undo: bool,

    /// Remove packages not in world
    #[arg(long = "prune")]
    prune: bool,

    /// Drop packages from ae-aur/ae-abs/ae-local that are no longer installed
    #[arg(long = "localrepo-clean")]
    localrepo_clean: bool,

    /// Regenerate package metadata cache
    #[arg(long = "regen")]
    regen: bool,

    /// Re-resolve repo prefixes in world
    #[arg(long = "regen-world")]
    regen_world: bool,

    /// Re-resolve prefixes in a custom set (`@game-kit` or `game-kit`)
    #[arg(long = "regen-sets", value_name = "SET")]
    regen_sets: Option<String>,

    /// With --regen-sets: also sort the file (drops comments/grouping)
    #[arg(long = "regen-sort", requires = "regen_sets")]
    regen_sort: bool,

    /// On @world: also install Err/ (unknown-source) entries
    #[arg(long = "err-install")]
    err_install: bool,

    /// Seed world from -Qeq (one-time migration)
    #[arg(long = "regen-world-from-explicit")]
    regen_world_from_explicit: bool,

    /// Search package descriptions
    #[arg(short = 'S', long = "searchdesc")]
    searchdesc: bool,

    /// With -s: list the same name from every repo (like `-Ss`)
    #[arg(long = "search-all")]
    search_all: bool,

    /// Add to world without installing
    #[arg(long = "select")]
    select: bool,

    /// Remove from world without unmerging
    #[arg(long = "deselect")]
    deselect: bool,

    /// List world entries that are missing or not explicitly installed
    #[arg(long = "check-world")]
    check_world: bool,

    /// Mark every explicit package that is not in world, a world set or
    /// profile packages as a dependency (so -c can see it). Alone: runs now
    /// (-p lists, -a asks); with an install/upgrade: runs after it succeeds
    #[arg(long = "sync-explicit")]
    sync_explicit: bool,

    /// Verbose slot/conflict info (informational)
    #[arg(long = "verbose-conflicts")]
    verbose_conflicts: bool,

    /// List available @sets (also for shell completion)
    #[arg(long = "list-sets")]
    list_sets: bool,

    /// List Portage-style profiles (eselect profile list)
    #[arg(long = "list-profiles")]
    list_profiles: bool,

    /// Set active profile: index from --list-profiles, or path
    #[arg(long = "set-profile", value_name = "N|PATH")]
    set_profile: Option<String>,

    /// Wipe persistent VCS source cache and exit
    #[arg(long = "clean-source-cache")]
    clean_source_cache: bool,

    /// Mass-install from a text list (same format as a custom set)
    #[arg(long = "batchinstall", value_name = "FILE", value_hint = clap::ValueHint::FilePath)]
    batchinstall: Option<String>,

    // ── Gentoo compat flags (accepted silently, no-op) ──────────────────────

    // Actions
    #[arg(long = "metadata")]
    metadata: bool,
    #[arg(long = "clean")]
    clean: bool,
    #[arg(long = "config")]
    config: bool,

    // Output control
    /// Gentoo compat: accepted, no effect
    #[arg(short = 'q', long = "quiet")]
    quiet: bool,
    /// Hide the live Jobs row
    #[arg(long = "nospinner")]
    nospinner: bool,
    /// Show makepkg/compiler output live (also AE_DEBUG=1). Default hides
    /// it so the Gentoo-style >>> lines stay readable; failed builds still
    /// dump the captured log.
    #[arg(long = "debug")]
    debug: bool,
    /// Write a session log (command, emerge.log lines, full build output)
    /// to PATH — append-only: nothing already in the file is ever
    /// truncated or overwritten
    #[arg(long = "log", value_name = "PATH", value_hint = clap::ValueHint::FilePath)]
    log_path: Option<String>,
    /// Easter egg, hidden from --help and completions.
    #[arg(long = "moo", hide = true)]
    moo: bool,
    #[arg(long = "noconfmem")]
    noconfmem: bool,
    /// Force or disable colour: y | n | auto
    #[arg(long = "color")]
    color: Option<String>,
    #[arg(long = "columns")]
    columns: bool,

    /// Ignore EMERGE_DEFAULT_OPTS from make.conf for this run
    #[arg(long = "ignore-default-opts")]
    ignore_default_opts: bool,

    // Dependency / graph control
    /// Skip dependency resolution: official-repo targets only (`pacman
    /// -Sdd`); with `--usepkg` one archive file (`-Udd`). AUR/ABS: not
    /// implemented (warning).
    #[arg(short = 'O', long = "nodeps")]
    nodeps: bool,
    /// Install (or with `-f` fetch) only the dependencies of the official-repo
    /// targets, not the targets; implies `-1`. AUR/ABS: not implemented.
    #[arg(short = 'o', long = "onlydeps")]
    onlydeps: bool,
    #[arg(short = 't', long = "tree")]
    tree: bool,
    /// With -t: recurse N levels (--deep=N), or every level if bare
    #[arg(short = 'D', long = "deep", value_name = "N", num_args = 0..=1, default_missing_value = "0", require_equals = true)]
    deep: Option<u32>,
    #[arg(long = "complete-graph")]
    complete_graph: bool,
    #[arg(long = "changed-use")]
    changed_use: bool,
    #[arg(long = "backtrack")]
    backtrack: Option<u32>,
    /// Max parallel official-repo installs (default 1)
    #[arg(long = "jobs", value_name = "N")]
    jobs: Option<u32>,
    /// Max parallel AUR/ABS builds (default 1)
    #[arg(long = "jobsa", value_name = "N")]
    jobsa: Option<u32>,
    /// Hold new builds while the 1-minute load average is above X
    #[arg(long = "load-average")]
    load_average: Option<f32>,

    /// Don't stop a batch at the first failure; report failures at the end
    #[arg(long = "keep-going")]
    keep_going: bool,

    /// Leave a package out of this run (repeatable, or comma-separated)
    #[arg(long = "exclude", value_name = "ATOM", action = clap::ArgAction::Append)]
    exclude: Vec<String>,

    /// Rebuild packages whose binaries link against a missing library
    #[arg(long = "revdep-rebuild")]
    revdep_rebuild: bool,

    /// Archives only, no install (Portage `-B`): AUR/ABS/local → build;
    /// official → download into CacheDir.
    #[arg(short = 'B', long = "buildpkgonly")]
    buildpkgonly: bool,
    /// Collect archives (`-B`/`-f`) / clones (`-f`) into DIR.
    #[arg(long = "outdistfiles", value_name = "DIR", value_hint = clap::ValueHint::DirPath)]
    outdistfiles: Option<String>,

    /// Fetch only (Portage `-f`): download what the merge needs, then stop.
    /// Official: the whole dependency tree as archives into CacheDir.
    /// AUR/ABS: clone + sources (verified, sandboxed) of the package and its
    /// AUR/ABS deps; their official deps as archives. Nothing is built or
    /// installed. `--outdistfiles` copies the results.
    #[arg(short = 'f', long = "fetchonly")]
    fetchonly: bool,

    // Misc compat
    #[arg(short = 'l', long = "changelog")]
    changelog: bool,
    #[arg(long = "newrepo")]
    newrepo: bool,
    #[arg(long = "reinstall")]
    reinstall: Option<String>,
    #[arg(long = "quiet-build")]
    quiet_build: Option<String>,
    #[arg(long = "with-bdeps")]
    with_bdeps: Option<String>,
    #[arg(long = "alert", short = 'A')]
    alert: bool,

    /// Generate shell completions to stdout; hidden from help.
    #[arg(long = "gen-completions", hide = true, value_name = "SHELL")]
    gen_completions: Option<Shell>,

    /// Print package names matching PREFIX (shell completion); hidden.
    #[arg(long = "complete-pkgs", hide = true, value_name = "PREFIX", num_args = 0..=1, default_missing_value = "")]
    complete_pkgs: Option<String>,

    /// Generate the man page to stdout; hidden from help.
    #[arg(long = "gen-manpage", hide = true)]
    gen_manpage: bool,

    /// Display system info, like `emerge --info`.
    #[arg(long = "info")]
    info: bool,

    /// Installed package details (`-v` for the full dump).
    #[arg(long = "pkginfo", value_name = "PKG", num_args = 1..)]
    pkginfo: Vec<String>,

    /// Show Arch news; bare `--news` lists items, `--news N` reads one.
    #[arg(long = "news", value_name = "N|all", num_args = 0..=1, default_missing_value = "")]
    news: Option<String>,

    /// Packages to install or @set names.
    packages: Vec<String>,
}

fn print_help() {
    use crate::theme::Themed;
    let ver = concat!(env!("CARGO_PKG_VERSION"));
    // Portage colours: flag names + section labels are bold green / bold;
    // value placeholders cyan; brackets and punctuation stay plain.
    let g = |s: &str| s.t_green().bold().to_string();
    let c = |s: &str| s.t_cyan().bold().to_string();
    let sec = |s: &str| s.bold().to_string();

    println!("aura-emerge: command-line interface to the Portage system (Arch Linux)");
    println!("{}:", sec("Usage"));
    println!("   emerge [ options ] [ action ] [ package | @set ] [ ... ]");
    println!("   emerge [ options ] [ action ] < @world >");
    println!(
        "   emerge < {} | {} | {} | {} >",
        g("--sync"),
        g("--info"),
        g("--list-sets"),
        g("--list-profiles")
    );
    println!(
        "   emerge {} [ {} | {} | {} ]",
        g("--resume"),
        g("--pretend"),
        g("--ask"),
        g("--skipfirst")
    );
    println!("   emerge {}", g("--help"));
    println!();
    println!("{}: -[{}]", sec("Options"), g("1aCcDehnpstuVv"));
    println!(
        "          [ {}                   ] [ {}                       ]",
        g("--abs"),
        g("--aur")
    );
    println!(
        "          [ {}               ] [ {}                   ]",
        g("--skippgp"),
        g("--autopgp")
    );
    println!("          [ {}             ]", g("--autokeyring"));
    println!(
        "          [ {}                 ] [ {}={}    | {}={}     ]",
        g("--repos"),
        g("--jobs"),
        c("N"),
        g("--jobsa"),
        c("N")
    );
    println!(
        "          [ {}                  ] [ {}        ]",
        g("--edit"),
        g("--skip-srcinfo-regen")
    );
    println!(
        "          [ {}         ] [ {}             ]",
        g("--pkgbuild-view"),
        g("--list-profiles")
    );
    println!(
        "          [ {}             ] [ {}              ]",
        g("--noreplace"),
        g("--with-optdeps")
    );
    println!(
        "          [ {}={}        ] [ {} | {} {}      ]",
        g("--load-average"),
        c("X"),
        g("--debug"),
        g("--log"),
        c("<PATH>")
    );
    println!(
        "          [ {} {}  ] [ {} {}          ]",
        g("--set-profile"),
        c("<N|PATH>"),
        g("--color"),
        c("<y|n|auto>")
    );
    println!(
        "          [ {}               ] [ {}                  ]",
        g("--aeforce"),
        g("--noaefile")
    );
    println!(
        "          [ {}                ] [ {} {}]",
        g("--aelist"),
        g("--aeclean"),
        c("[new|old|park|all]")
    );
    println!(
        "          [ {}               ] [ {}                   ]",
        g("--oneshot"),
        g("--pretend")
    );
    println!(
        "          [ {}             ] [ {}                   ]",
        g("--skipfirst"),
        g("--refresh")
    );
    println!(
        "          [ {}            ] [ {}         ]",
        g("--no-sandbox"),
        g("--unshare-net-build")
    );
    println!(
        "          [ {}                 ] [ {}                  ]",
        g("--devel"),
        g("--sudoloop")
    );
    println!(
        "          [ {}     ] [ {}                ]",
        g("--verbose-conflicts"),
        g("--with-bdeps")
    );
    println!(
        "          [ {}           ] [ {}                ]",
        g("--err-install"),
        g("--regen-sort")
    );
    println!(
        "          [ {}{}              ] [ {}                ]",
        g("--deep"),
        c("[=N]"),
        g("--keep-going")
    );
    println!(
        "          [ {} {}        ] [ {}       ]",
        g("--exclude"),
        c("<ATOM>"),
        g("--ignore-default-opts")
    );
    println!("          [ {}         ]", g("--sync-explicit"));
    println!();
    println!(
        "{}:  [ {}  | {} | {}      | {} ]",
        sec("Actions"),
        g("--depclean"),
        g("--deselect"),
        g("--prune"),
        g("--check-world")
    );
    println!(
        "          [ {}     | {}   | {}     | {}  ]",
        g("--regen"),
        g("--resume"),
        g("--search"),
        g("--searchdesc")
    );
    println!(
        "          [ {}    | {}     | {}    | {}      ]",
        g("--select"),
        g("--sync"),
        g("--unmerge"),
        g("--update")
    );
    println!(
        "          [ {} | {}  | {}   |  {}      ]",
        g("--regen-world"),
        g("--version"),
        g("--info"),
        g("--pkginfo"),
    );
    println!(
        "          [ {} | {} {}  | {} {}    ]",
        g("--list-sets"),
        g("--regen-sets"),
        c("@<name>"),
        g("--news"),
        c("[N|all]")
    );
    println!(
        "          [ {}         | {}                          ]",
        g("--check-devel"),
        g("--undo")
    );
    println!(
        "          [ {} {}       | {} {}            ]",
        g("--scan"),
        c("<pkg...>"),
        g("--usepkgbuild"),
        c("<PATH>")
    );
    println!(
        "          [ {} {} {} | {} ]",
        g("--usepkg"),
        c("<FILE|DIR...>"),
        g("[-O]"),
        g("--regen-world-from-explicit")
    );
    println!(
        "          [ {} {} | {}            ]",
        g("--batchinstall"),
        c("<FILE>"),
        g("--clean-source-cache")
    );
    println!(
        "          [ {}     | {}                ]",
        g("--localrepo-clean"),
        g("--revdep-rebuild")
    );
    println!();
    println!(
        "{}:     [ {} | {} | {}            ]",
        sec("Sets"),
        g("@world"),
        g("@preserved-rebuild"),
        g("@<custom-sets>")
    );
    println!();
    println!("aura-emerge: v{}", ver);
    println!("Author: Undercat037");
}

// ── Shell completion glue ────────────────────────────────────────────────
// clap_complete emits static flags; the wrapper below adds:
//   @… → sets,  -… → flags (Options-only after an Action), else packages.

/// Action flags: pick a mode. After one of these is present, tab on `-`
/// only offers Options (not a second Action).
const COMP_ACTIONS: &str = "\
-s --search --sync --refresh -c --depclean -C --unmerge --prune \
--info --list-sets --list-profiles --set-profile --pkginfo --scan \
--check-devel --resume --undo --regen --regen-world --regen-sets \
--aelist --aeclean --localrepo-clean";

/// Option flags: modifiers. Shown alone when an Action is already typed.
const COMP_OPTIONS: &str = "\
-h --help -V --version -p --pretend -a --ask --sudoloop -1 --oneshot \
-v --verbose -n --noreplace -u --update -D --deep -N --newuse -e --emptytree \
-O --nodeps -B --buildpkg -f --fetchonly --outdistfiles --with-bdeps \
--jobs --jobsr --jobsa --load-average --quiet-build --debug \
--aur --repos --abs --skippgp --autopgp --autokeyring --no-sandbox --unshare-net-build \
--edit --skip-srcinfo-regen --pkgbuild-view --usepkgbuild --usepkg \
--aeforce --noaefile --with-optdeps --show-protected --err-install \
--complete-graph --tree --columns --color --no-color";

fn print_completion_glue(shell: Shell) {
    let actions = COMP_ACTIONS;
    let options = COMP_OPTIONS;
    match shell {
        Shell::Bash => {
            println!(
                r#"
# aura-emerge: smart completion (@sets / flags / packages)
_AE_ACTIONS='{actions}'
_AE_OPTIONS='{options}'
_emerge_smart() {{
    local cur="${{COMP_WORDS[COMP_CWORD]}}"
    local w has_action=0

    # @sets
    if [[ "$cur" == @* ]]; then
        local sets
        sets=$(emerge --list-sets 2>/dev/null)
        COMPREPLY=( $(compgen -W "$sets" -- "$cur") )
        return 0
    fi

    # flags: full clap list, or Options-only once an Action is present
    if [[ "$cur" == -* ]]; then
        for w in "${{COMP_WORDS[@]:1:COMP_CWORD-1}}"; do
            for a in $_AE_ACTIONS; do
                if [[ "$w" == "$a" ]]; then has_action=1; break 2; fi
            done
        done
        if (( has_action )); then
            COMPREPLY=( $(compgen -W "$_AE_OPTIONS" -- "$cur") )
        else
            if declare -F _emerge >/dev/null 2>&1; then
                _emerge
            else
                COMPREPLY=( $(compgen -W "$_AE_ACTIONS $_AE_OPTIONS" -- "$cur") )
            fi
        fi
        return 0
    fi

    # package names (prefix match from sync + local db)
    local pkgs
    pkgs=$(emerge --complete-pkgs "$cur" 2>/dev/null)
    COMPREPLY=( $(compgen -W "$pkgs" -- "$cur") )
}}
complete -o bashdefault -o default -F _emerge_smart emerge 2>/dev/null \
    || complete -F _emerge_smart emerge
"#,
                actions = actions,
                options = options,
            );
        }
        Shell::Zsh => {
            println!(
                r#"
# aura-emerge: smart completion (@sets / flags / packages)
_AE_ACTIONS='{actions}'
_AE_OPTIONS='{options}'
_emerge_smart() {{
    local cur="$words[CURRENT]"
    local w has_action=0

    if [[ "$cur" == @* ]]; then
        local -a sets
        sets=(${{(f)"$(emerge --list-sets 2>/dev/null)"}})
        compadd -a sets
        return
    fi

    if [[ "$cur" == -* ]]; then
        for w in ${{words[2,CURRENT-1]}}; do
            for a in ${{=_AE_ACTIONS}}; do
                if [[ "$w" == "$a" ]]; then has_action=1; break 2; fi
            done
        done
        if (( has_action )); then
            local -a opts
            opts=(${{=_AE_OPTIONS}})
            compadd -a opts
        else
            if typeset -f _emerge >/dev/null 2>&1; then
                _emerge "$@"
            else
                local -a flags
                flags=(${{=_AE_ACTIONS}} ${{=_AE_OPTIONS}})
                compadd -a flags
            fi
        fi
        return
    fi

    local -a pkgs
    pkgs=(${{(f)"$(emerge --complete-pkgs "$cur" 2>/dev/null)"}})
    compadd -a pkgs
}}
compdef _emerge_smart emerge
"#,
                actions = actions,
                options = options,
            );
        }
        Shell::Fish => {
            let action_longs: Vec<&str> = actions
                .split_whitespace()
                .filter(|a| a.starts_with("--"))
                .collect();
            let fish_actions = action_longs
                .iter()
                .map(|a| format!("'{a}'"))
                .collect::<Vec<_>>()
                .join(" ");
            println!(
                r#"
# aura-emerge: smart completion (@sets / packages; flags from clap above)
function __ae_has_action
    set -l actions {fish_actions}
    for t in (commandline -opc)
        if contains -- $t $actions
            return 0
        end
    end
    return 1
end

# @sets
complete -c emerge -f -n 'string match -q "@*" -- (commandline -ct)' -a '(emerge --list-sets 2>/dev/null)'

# packages (no leading - or @)
complete -c emerge -f -n 'not string match -q -- "-*" (commandline -ct); and not string match -q -- "@*" (commandline -ct)' -a '(emerge --complete-pkgs (commandline -ct) 2>/dev/null)'
"#,
                fish_actions = fish_actions,
            );
        }
        _ => {
            // Elvish/PowerShell: static clap flags only.
        }
    }
}

/// Minimal `eselect profile` when argv0 is `eselect` (symlink to emerge).
fn eselect_shim() -> i32 {
    // Gentoo eselect accepts global flags before the module name; bash/zsh
    // completions often probe with `eselect --brief`. Strip those first.
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let mut args: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < raw.len() {
        let a = raw[i].as_str();
        match a {
            "--brief" | "-b" | "--colour" | "--color" | "--no-colour" | "--no-color" => {
                i += 1;
            }
            s if s.starts_with("--colour=") || s.starts_with("--color=") => {
                i += 1;
            }
            _ => {
                args.push(a);
                i += 1;
            }
        }
    }
    let mut it = args.into_iter();
    match it.next() {
        None | Some("help") | Some("--help") => {
            println!("Usage: eselect [--brief] profile <list|set|show>");
            println!("  (aura-emerge shim — only the profile module)");
            0
        }
        Some("profile") => match it.next() {
            Some("list") | None => {
                crate::profile::print_list();
                0
            }
            Some("show") => {
                crate::profile::print_info();
                0
            }
            Some("set") => {
                let Some(spec) = it.next() else {
                    eprintln!("Usage: eselect profile set <number|path>");
                    return 1;
                };
                // Same entry as --set-profile: init-aware switch with
                // the migration plan (never pretend from the shim).
                match crate::init::set_profile(spec, false) {
                    Ok(()) => 0,
                    Err(e) => {
                        eprintln!("!!! {}", e);
                        1
                    }
                }
            }
            Some(other) => {
                eprintln!("!!! unknown profile action: {}", other);
                1
            }
        },
        Some("modules") => {
            // Stock Gentoo bash-completion runs `eselect modules list`.
            // Only advertise the module we implement.
            if matches!(it.next(), None | Some("list")) {
                println!("profile");
            }
            0
        }
        Some(mod_name) => {
            // Completion probes / partial tokens stay quiet (exit 0, no !!!).
            if mod_name.starts_with('-') || mod_name.len() < 3 {
                return 0;
            }
            eprintln!(
                "!!! eselect module '{}' is not provided by aura-emerge",
                mod_name
            );
            eprintln!("!!! shim only: eselect profile list|set|show");
            eprintln!("!!! install ae-eselect for the full eselect");
            1
        }
    }
}

fn validate_pkg(pkg: &str) -> bool {
    if pkg.starts_with('-') || pkg.contains("..") || pkg.contains("//") {
        return false;
    }
    pkg.chars()
        .all(|c| c.is_alphanumeric() || "@._+-/".contains(c))
}

fn validate_packages(packages: &[String]) -> Vec<String> {
    packages
        .iter()
        .filter(|p| {
            if !validate_pkg(p) {
                eprintln!(">>> Invalid package name (skipped): {}", p);
                false
            } else {
                true
            }
        })
        .cloned()
        .collect()
}

/// Normalizes `--exclude`: repeatable, comma-separated, and compared
/// bare, so `--exclude extra/nano,firefox --exclude aur/foo` is three
/// names. Invalid entries are reported and dropped.
fn collect_excludes(raw: &[String]) -> HashSet<String> {
    let mut out = HashSet::new();
    for entry in raw {
        for token in entry.split(',') {
            let token = token.trim();
            if token.is_empty() {
                continue;
            }
            if !validate_pkg(token) {
                eprintln!(">>> Warning: invalid --exclude entry (skipped): {}", token);
                continue;
            }
            out.insert(token.split('/').next_back().unwrap_or(token).to_string());
        }
    }
    out
}

/// `-S` for a whole batch, with the `--keep-going` retry.
/// A batch is one transaction, so one unresolvable
/// package means nothing gets installed. Without --keep-going this is
/// just `run_cmd`; with it, failed batches retry one package at a time.
///
/// Returns `(all_ok, landed)`. `landed` is what this call actually
/// installed: everything on success, nothing if the single transaction
/// failed or was declined at the prompt, and only the per-package
/// successes after a `--keep-going` retry. Do NOT infer it from
/// `is_installed()` afterwards -- on a reinstall (`[ebuild  R ]`) every
/// package is already installed, so a declined/failed run would still
/// look like it all landed.
/// Official-repo install via the root helper (libalpm), with
/// `--keep-going` retry of individual packages when the batch fails.
/// `args` is kept for call-site compatibility and is otherwise ignored
/// -- the helper does not speak a CLI.
///
/// Portage-style unread-news heads-up (non-fatal).
fn maybe_news_banner() {
    if let Some(n) = news::unread_count_quiet()
        && n > 0
    {
        println!(
            " {} {}: {} news item(s) need reading for repository '{}'.",
            "*".t_yellow().bold(),
            "IMPORTANT".t_yellow().bold(),
            n,
            "arch".bold()
        );
        println!(
            " {} Use {} to view new items.",
            "*".t_yellow().bold(),
            "emerge --news".t_cyan()
        );
        println!();
    }
}

/// One repo line: `>>> name...` while pending, `done` once downloaded.
fn sync_line(name: &str, state: Option<&str>) -> String {
    let label = format!("{}...", name);
    let tail = match state {
        Some("updated") => format!(" {}", "done".t_green().bold()),
        Some("uptodate") => format!(" {}", "uptodate".dimmed()),
        Some("skipped") => format!(" {}", "skipped".t_yellow()),
        Some("failed") => format!(" {}", "failed".t_red().bold()),
        // Pending: no verdict yet.
        _ => String::new(),
    };
    format!("{} {}{}", ">>>".t_green().bold(), label, tail)
}

/// Portage-style db sync through the helper (live, one line per repo in
/// pacman.conf order). `force` = `-Syy`. False (error printed) on failure.
pub(crate) fn sync_dbs(force: bool) -> bool {
    use std::io::{IsTerminal, Write};
    use std::sync::atomic::{AtomicBool, Ordering};

    // One sync per run: the world update syncs for the repo half and the
    // AUR half would otherwise sync again. `--refresh` always runs.
    static SYNCED: AtomicBool = AtomicBool::new(false);
    if !force && SYNCED.load(Ordering::Relaxed) {
        return true;
    }

    println!(
        "{} Syncing package databases{}...",
        ">>>".t_green().bold(),
        if force { " (force refresh)" } else { "" }
    );
    let names = alpm_db::sync_db_names();
    let n = names.len();
    // Answer the sudo prompt BEFORE the live table is drawn: the prompt
    // plus the Enter after the password scroll the terminal, so every
    // cursor-relative rewrite would land one line too low (duplicated
    // `name...` / `name... done` lines). If the helper cannot start, the
    // sync call below reports the same error.
    let _ = rootops::ensure_helper();
    // The live table needs the whole list on screen: cursor-up cannot
    // reach lines that already scrolled out.
    let fits = crate::progress::term_rows().is_some_and(|rows| n + 2 <= rows);
    let tty = std::io::stdout().is_terminal() && fits;
    let mut states: Vec<Option<String>> = vec![None; n];
    if tty {
        for name in &names {
            println!("{}", sync_line(name, None));
        }
        let _ = std::io::stdout().flush();
    }

    // Helper reports `sync <repo> <updated|uptodate|failed>` as each db
    // finishes (completion order); the line position stays fixed.
    // Mirror failover notes are printed after the table (the live table
    // uses cursor moves, so nothing else may print while it is drawn).
    let mut mirror_notes: Vec<(String, String, String)> = Vec::new();
    let mut show = |ev: &str| {
        let mut it = ev.split_whitespace();
        let (Some(kind), Some(repo), Some(state)) = (it.next(), it.next(), it.next()) else {
            return;
        };
        if kind == "mirror" {
            if let Some(url) = it.next() {
                mirror_notes.push((repo.to_string(), state.to_string(), url.to_string()));
            }
            return;
        }
        if kind != "sync" {
            return;
        }
        let Some(i) = names.iter().position(|x| x == repo) else {
            return;
        };
        states[i] = Some(state.to_string());
        if tty {
            // up to the line, rewrite it, back down.
            let up = n - i;
            let mut out = std::io::stdout();
            let _ = write!(
                out,
                "\x1b[{up}A\r\x1b[2K{}\x1b[{up}B\r",
                sync_line(repo, Some(state))
            );
            let _ = out.flush();
        }
    };
    let res = rootops::sync(force, &mut show);

    if !tty {
        // No cursor control: print the final state once, in order.
        for (name, st) in names.iter().zip(&states) {
            println!("{}", sync_line(name, st.as_deref()));
        }
    }
    for (repo, state, url) in &mirror_notes {
        if state == "ok" {
            println!(
                "{} {}: switched to mirror {}",
                ">>>".t_yellow().bold(),
                repo,
                url
            );
        } else {
            println!(
                " {} {}: mirror {} failed, trying the next one",
                "*".t_yellow().bold(),
                repo,
                url
            );
        }
    }
    match res {
        Ok(()) => {
            SYNCED.store(true, Ordering::Relaxed);
            crate::candy::mark_start();
            true
        }
        Err(e) => {
            let failed: Vec<String> = names
                .iter()
                .zip(&states)
                .filter(|(_, st)| st.as_deref() == Some("failed"))
                .map(|(n, _)| n.clone())
                .collect();
            print_sync_failure(&e, &failed);
            false
        }
    }
}

/// How to skip a repository, depending on where it is defined: only
/// `eselect.conf` is managed by `eselect repository`.
fn skip_repo_hint(repo: &str) -> String {
    const ESELECT_CONF: &str = "/etc/portage/repos.conf/eselect.conf";
    if crate::helper::reposconf::feature_enabled("repos") {
        let cfg = repos::load_effective(crate::helper::reposconf::feature_enabled("localrepo"));
        if let Some(e) = cfg.entries.iter().find(|e| e.name == repo) {
            if e.source == ESELECT_CONF {
                return format!("eselect repository disable {}", repo);
            }
            if e.source.starts_with('/') {
                return format!(
                    "comment out the [{}] block in {} (line {}); eselect only manages eselect.conf",
                    repo, e.source, e.line
                );
            }
        }
    }
    format!("comment out the [{}] section in /etc/pacman.conf", repo)
}

/// `>>> Error:` plus libalpm's own lines, the cause and what to do about it.
fn print_sync_failure(raw: &str, failed: &[String]) {
    let d = syncdiag::diagnose(raw, failed, &skip_repo_hint);
    eprintln!("{} {}", ">>> Error:".t_red().bold(), d.summary);
    if !failed.is_empty() {
        eprintln!(
            " {} failed repositories: {}",
            "*".t_red().bold(),
            failed.join(", ").bold()
        );
    }
    for line in &d.details {
        eprintln!(" {} {}", "*".t_yellow().bold(), line);
    }
    for h in &d.hints {
        eprintln!();
        eprintln!(" {} {}", "*".t_yellow().bold(), h.title.bold());
        for f in &h.fixes {
            eprintln!("   {} {}", "-".dimmed(), f);
        }
    }
}

/// Portage-style `>>> Unmerging (n of m) repo/name-version...` loop: one
/// libalpm removal per package, so every line is real. Unconditional
/// (`-Rdd --nosave`), like `emerge -C`. Returns (all ok, names removed).
fn unmerge_loop(names: &[String]) -> (bool, Vec<String>) {
    let total = names.len();
    let repos = get_pkg_repos_batch(names);
    let mut removed: Vec<String> = Vec::new();
    let mut ok = true;
    for (i, name) in names.iter().enumerate() {
        let bare = name.split('/').next_back().unwrap_or(name);
        let ver = alpm_db::installed_version(bare).unwrap_or_default();
        let repo = match repos.get(bare) {
            Some(Some(r)) if r != "None" => r.clone(),
            _ => String::new(),
        };
        println!(
            "{} Unmerging ({} of {}) {}...",
            ">>>".t_green().bold(),
            (i + 1).to_string().t_yellow().bold(),
            total.to_string().t_yellow().bold(),
            progress::atom(&repo, bare, &ver).t_green().bold()
        );
        match rootops::remove(
            helper::validate::RemoveMode::Unmerge,
            std::slice::from_ref(name),
            &mut |ev| progress::on_hook_event(ev),
        ) {
            Ok(()) => removed.push(name.clone()),
            Err(e) => {
                eprintln!("{} {}: {}", ">>> Error:".t_red().bold(), name, e);
                ok = false;
                if !runtime::keep_going() {
                    break;
                }
            }
        }
    }
    packages::localrepo_drop_after_unmerge(&removed);
    (ok, removed)
}

/// libalpm install without progress lines (dependency installs inside
/// AUR builds, revdep, preserved-rebuild). `asdeps` marks only packages
/// that were NOT installed before, so an explicit package is never demoted.
pub(crate) fn alpm_install_quiet(
    names: &[String],
    needed: bool,
    asdeps: bool,
) -> Result<(), String> {
    let fresh: Vec<String> = if asdeps {
        names
            .iter()
            .filter(|n| !alpm_db::is_installed(n))
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    rootops::install(names, needed, &mut |_| {})?;
    if !fresh.is_empty() {
        let _ = rootops::set_reason(false, &fresh);
    }
    Ok(())
}

/// Official-repo install through libalpm with live Installing / Completed
/// lines driven by helper `pkg start|done` events (one package finishes
/// before the next starts inside the transaction). Batches of up to
/// `--jobs` packages still share one alpm transaction (faster; hooks run
/// once per batch). Hooks are printed via `progress::note` so the Jobs
/// footer stays pinned.
/// `asdeps` = `--oneshot`. Targets may be bare or `repo/name`.
pub(crate) fn repo_install_landed(names: &[String], asdeps: bool) -> (bool, Vec<String>) {
    repo_install_landed_opts(names, asdeps, false, false)
}

/// Dependencies the transaction would add for `names`, minus the named
/// targets themselves (`-o`). `repo/name` atoms, as resolved by libalpm.
fn repo_deps_only(names: &[String]) -> Option<Vec<String>> {
    let want: std::collections::HashSet<String> = names
        .iter()
        .map(|n| n.rsplit('/').next().unwrap_or(n).to_string())
        .collect();
    match alpm_db::plan_sync(names) {
        Ok((planned, _)) => Some(
            planned
                .into_iter()
                .filter(|p| !want.contains(&p.name))
                .map(|p| {
                    if p.repo.is_empty() {
                        p.name
                    } else {
                        format!("{}/{}", p.repo, p.name)
                    }
                })
                .collect(),
        ),
        Err(e) => {
            eprintln!(
                "{} cannot resolve the dependencies: {}",
                ">>> Error:".t_red().bold(),
                e
            );
            None
        }
    }
}

/// `repo_install_landed` for the packages the user named on the command
/// line: `nodeps` = `-O` (targets only, `-Sdd`), `onlydeps` = `-o`
/// (only what the targets pull in; the caller has already implied `-1`).
pub(crate) fn repo_install_landed_opts(
    names: &[String],
    asdeps: bool,
    nodeps: bool,
    onlydeps: bool,
) -> (bool, Vec<String>) {
    let dep_names: Vec<String>;
    let mut names = names;
    if onlydeps && !names.is_empty() {
        dep_names = match repo_deps_only(names) {
            Some(d) => d,
            None => return (false, Vec::new()),
        };
        if dep_names.is_empty() {
            println!(
                "{} Nothing to do: the target(s) pull in no dependencies.",
                ">>>".t_green().bold()
            );
            return (true, Vec::new());
        }
        names = dep_names.as_slice();
    }
    let needed = runtime::get().noreplace;
    let buildpkgonly = runtime::get().buildpkgonly || runtime::get().fetch_all;
    let jobsr = runtime::get().jobsr.max(1) as usize;
    let total = names.len();
    if total == 0 {
        return (true, Vec::new());
    }
    progress::reserve(total);
    let syncd = alpm_db::find_sync_many(names);
    let mut landed = Vec::new();

    // Pre-resolve display atoms + helper targets. Keyed by bare name for
    // matching helper `pkg start|done <name>` events.
    let mut atoms: HashMap<String, String> = HashMap::new();
    let mut targets_for: HashMap<String, String> = HashMap::new();
    // bare → original request string (for world / landed reporting)
    let mut orig_of: HashMap<String, String> = HashMap::new();
    let order: Vec<String> = names
        .iter()
        .map(|name| {
            let bare = name.split('/').next_back().unwrap_or(name).to_string();
            orig_of.insert(bare.clone(), name.clone());
            match syncd.get(bare.as_str()) {
                Some(p) => {
                    atoms.insert(bare.clone(), progress::atom(&p.repo, &p.name, &p.version));
                    let target = if name.contains('/') {
                        name.clone()
                    } else {
                        format!("{}/{}", p.repo, p.name)
                    };
                    targets_for.insert(bare.clone(), target);
                }
                None => {
                    atoms.insert(bare.clone(), bare.clone());
                    targets_for.insert(bare.clone(), name.clone());
                }
            }
            bare
        })
        .collect();

    for chunk in order.chunks(jobsr) {
        let targets: Vec<String> = chunk
            .iter()
            .filter_map(|b| targets_for.get(b).cloned())
            .collect();
        let mut nums: HashMap<String, usize> = HashMap::new();
        let mut wave_ok: HashMap<String, bool> = HashMap::new();

        // `-f` / `-B`: DOWNLOAD_ONLY pulls the whole dependency tree into
        // CacheDir. Plan it up front so the report (and `--outdistfiles`)
        // covers the dependencies as well, not just the named targets.
        let fetch_tree: Vec<String> = if buildpkgonly {
            alpm_db::plan_sync(&targets)
                .map(|(planned, _)| planned.into_iter().map(|p| p.name).collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        let mut on_event = |ev: &str| {
            if ev.starts_with("hook ") {
                progress::on_hook_event(ev);
                return;
            }
            if ev.starts_with("dl ") {
                progress::on_dl_event(ev, &mut nums, &atoms);
                return;
            }
            let mut it = ev.split_whitespace();
            let (Some("pkg"), Some(kind), Some(name)) = (it.next(), it.next(), it.next()) else {
                return;
            };
            let atom = atoms.get(name).cloned().unwrap_or_else(|| name.to_string());
            match kind {
                "start" => {
                    progress::on_pkg_start(name, &mut nums, &atoms);
                }
                "done" => {
                    if let Some(&n) = nums.get(name) {
                        wave_ok.insert(name.to_string(), true);
                        progress::line(progress::Stage::Completed, n, &atom);
                    }
                }
                _ => {}
            }
        };

        if buildpkgonly {
            println!(
                "{} download only (-B/-f): writing archives under CacheDir…",
                ">>>".t_green().bold()
            );
        }
        let mut res = rootops::install_ex(&targets, needed, buildpkgonly, nodeps, &mut on_event);
        // An installed package blocks the new one (`noctalia` vs
        // `noctalia-shell`): list it like Portage does, ask once (Enter = No),
        // then run the same transaction again with the installed side
        // approved for removal *inside* it: if the install fails, nothing
        // was removed. Retrying one package at a time cannot change a
        // blocker, so after this the chunk either lands or is reported
        // as failed.
        let mut blocked = false;
        let mut retried = false;
        let conflict_msg = res
            .as_ref()
            .err()
            .filter(|e| e.contains("conflicting dependencies"))
            .cloned();
        if let Some(msg) = conflict_msg {
            blocked = true;
            if let Some(gone) = repo_conflict_unmerge_list(&msg) {
                retried = true;
                let in_world = world_set::world_installed_snapshot();
                res = match packages::approve_blockers(&gone, &[]) {
                    Ok(approved) => {
                        let r = rootops::install_ex(
                            &targets,
                            needed,
                            buildpkgonly,
                            nodeps,
                            &mut on_event,
                        );
                        if r.is_ok() {
                            packages::note_blockers_removed(&approved, &in_world);
                        }
                        r
                    }
                    Err(e) => Err(e),
                };
            }
        }
        progress::fetch_clear();
        match res {
            Ok(()) => {
                if buildpkgonly {
                    // DOWNLOAD_ONLY: report exact paths; copy via root helper
                    // (CacheDir is not user-readable).
                    let cache = crate::packages::pacman_cache_dir()
                        .unwrap_or_else(|| std::path::PathBuf::from("/var/cache/pacman/pkg"));
                    let mut all_paths: Vec<std::path::PathBuf> = Vec::new();
                    for b in chunk {
                        let paths = crate::packages::cache_pkg_files_for(b, &cache);
                        if paths.is_empty() {
                            eprintln!(
                                "{} no archive found for {} under {}",
                                ">>> Warning:".t_yellow().bold(),
                                b,
                                cache.display()
                            );
                            runtime::record_failure(b, "download-only: archive missing");
                        } else {
                            for path in &paths {
                                // Prefer the .pkg.tar.* over .sig for the summary.
                                println!("{} {}", ">>>".t_green().bold(), path.display());
                            }
                            all_paths.extend(paths);
                            // Count as completed work, not an install.
                            if let Some(&n) = nums.get(b) {
                                let atom = atoms.get(b).cloned().unwrap_or_else(|| b.clone());
                                progress::line(progress::Stage::Completed, n, &atom);
                            } else {
                                let atom = atoms.get(b).cloned().unwrap_or_else(|| b.clone());
                                let n = progress::take();
                                progress::line(progress::Stage::Completed, n, &atom);
                            }
                        }
                    }
                    for dep in fetch_tree.iter().filter(|d| !chunk.contains(*d)) {
                        let paths = crate::packages::cache_pkg_files_for(dep, &cache);
                        if paths.is_empty() {
                            eprintln!(
                                "{} no archive found for dependency {} under {}",
                                ">>> Warning:".t_yellow().bold(),
                                dep,
                                cache.display()
                            );
                        } else {
                            for path in &paths {
                                println!("{} {}", ">>>".t_green().bold(), path.display());
                            }
                            all_paths.extend(paths);
                        }
                    }
                    if let Some(ref d) = runtime::get().outdistfiles {
                        // Only copy the real archives (+ their .sig if present).
                        match rootops::copy_out(d, &all_paths) {
                            Ok(()) => {
                                for path in &all_paths {
                                    let name = path.file_name().unwrap_or_default();
                                    println!(
                                        "{} wrote {}",
                                        ">>>".t_green().bold(),
                                        d.join(name).display()
                                    );
                                }
                            }
                            Err(e) => eprintln!(
                                "{} --outdistfiles {}: {}",
                                ">>> Error:".t_red().bold(),
                                d.display(),
                                e
                            ),
                        }
                    }
                    // Not installed — do not push to `landed` / world.
                    continue;
                }
                for b in chunk {
                    if *wave_ok.get(b).unwrap_or(&false) || alpm_db::is_installed(b) {
                        landed.push(orig_of.get(b).cloned().unwrap_or_else(|| b.clone()));
                    }
                }
                if asdeps {
                    let fresh: Vec<String> = chunk
                        .iter()
                        .filter(|b| wave_ok.get(*b).copied().unwrap_or(false))
                        .cloned()
                        .collect();
                    if !fresh.is_empty() {
                        let _ = rootops::set_reason(false, &fresh);
                    }
                }
            }
            Err(batch_err) if blocked => {
                // Declined, a hard blocker, or the retry failed too.
                if retried {
                    let m = batch_err
                        .strip_prefix("helper refused: ")
                        .unwrap_or(batch_err.as_str());
                    eprintln!("{} {}", ">>> Error:".t_red().bold(), m);
                }
                for name in nums.keys() {
                    if !wave_ok.get(name).copied().unwrap_or(false) {
                        progress::abort_one();
                    }
                }
                for b in chunk {
                    runtime::record_failure(b, "conflicting dependencies");
                }
                progress::status_resume();
                if !runtime::keep_going() {
                    return (landed.len() == total, landed);
                }
            }
            Err(batch_err) => {
                if jobsr > 1 {
                    eprintln!(
                        "{} batch of {} failed ({}); retrying one at a time",
                        ">>>".t_yellow().bold(),
                        chunk.len(),
                        batch_err
                    );
                }
                // Close any Emerging slots that never got Completed.
                for (name, &n) in &nums {
                    if !wave_ok.get(name).copied().unwrap_or(false) {
                        let _ = n;
                        progress::abort_one();
                    }
                }
                for b in chunk {
                    if landed.iter().any(|x| x == b) {
                        continue;
                    }
                    let target = targets_for.get(b).cloned().unwrap_or_else(|| b.clone());
                    let atom = atoms.get(b).cloned().unwrap_or_else(|| b.clone());
                    let n = progress::take();
                    progress::line(progress::Stage::Emerging, n, &atom);
                    match alpm_install_quiet(std::slice::from_ref(&target), needed, asdeps) {
                        Ok(()) => {
                            landed.push(orig_of.get(b).cloned().unwrap_or_else(|| b.clone()));
                            progress::line(progress::Stage::Completed, n, &atom);
                        }
                        Err(e) => {
                            progress::abort_one();
                            eprintln!("{} {}: {}", ">>> Error:".t_red().bold(), b, e);
                            runtime::record_failure(b, "alpm install failed");
                            if !runtime::keep_going() {
                                return (landed.len() == total, landed);
                            }
                        }
                    }
                }
            }
        }
    }
    let fetch_only = runtime::get().buildpkgonly || runtime::get().fetch_all;
    let ok = if fetch_only {
        // No packages land in the system; success = no recorded failures.
        !runtime::any_failures()
    } else {
        landed.len() == total
    };
    if ok && !fetch_only && runtime::get().with_optdeps {
        install_optdeps(&landed);
    }
    (ok, landed)
}

/// `replaces=`: the plan above lists them; this asks once (always, since
/// installed packages go away; Enter and end of input mean No) and
/// approves their removal inside the upgrade transaction. Returns the
/// installed names approved (protected ones are left out) and the
/// `repo/name` of the replacers shown in the plan: the helper applies a
/// replacement only for such a pair, so a same-named package of another
/// repo is never installed in its place.
fn approve_replaces(replaces: &[crate::alpm_db::Replace]) -> (Vec<String>, Vec<String>) {
    if replaces.is_empty() {
        return (Vec::new(), Vec::new());
    }
    print!(
        "{} Would you like to replace the {} package(s) marked 'replaces' above? [{}/{}] ",
        ">>>".t_yellow().bold(),
        replaces.len(),
        "y".bold(),
        "N".bold()
    );
    let _ = io::stdout().flush();
    if !matches!(
        read_line_raw().trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ) {
        println!(
            "{} Not replacing them; upgrading the rest.",
            ">>>".t_yellow().bold()
        );
        return (Vec::new(), Vec::new());
    }
    let olds: Vec<String> = replaces.iter().map(|r| r.old.clone()).collect();
    let replacers: Vec<String> = replaces
        .iter()
        .map(|r| format!("{}/{}", r.repo, r.new))
        .collect();
    match packages::approve_blockers(&olds, &replacers) {
        Ok(approved) => (approved, replacers),
        Err(e) => {
            let m = e.strip_prefix("helper refused: ").unwrap_or(e.as_str());
            eprintln!("{} {}", ">>> Error:".t_red().bold(), m);
            (Vec::new(), Vec::new())
        }
    }
}

/// `msg` is the helper's `conflicting dependencies: new [ver] vs old [ver]`
/// line. Prints the `[ebuild]` / `[conflict]` list and asks whether the
/// installed side may be unmerged (always asked, Enter = No; the packages
/// that need them are listed first). Returns the packages that will be
/// unmerged, or `None` when the install has to stop: hard blocker,
/// nothing readable, or "No". The removal itself happens inside the
/// retried install transaction (`packages::approve_blockers`).
fn repo_conflict_unmerge_list(msg: &str) -> Option<Vec<String>> {
    progress::status_break();
    let msg = msg.strip_prefix("helper refused: ").unwrap_or(msg);
    let parsed = conflict::parse(msg);
    let plan = conflict::plan(&parsed.pairs);
    if plan.merge.is_empty() {
        // Helper said "conflict" but gave nothing we can read.
        eprintln!("{} {}", ">>> Error:".t_red().bold(), msg);
        return None;
    }
    conflict::print(&plan, parsed.dropped);
    if !plan.hard.is_empty() || plan.unmerge.is_empty() {
        return None;
    }
    conflict::print_dependents(&plan, &alpm_db::required_by);
    // Always asked, with or without --ask: this removes installed packages.
    // (Skipped when the plan's pre-flight question already covered them.)
    let gone: Vec<String> = plan.unmerge.iter().map(|u| u.name.clone()).collect();
    if !packages::confirm_conflict_unmerge_for(&gone) {
        return None;
    }
    progress::status_resume();
    Some(gone)
}

/// `--with-optdeps`: install missing optdepends of `landed` as deps.
fn install_optdeps(landed: &[String]) {
    let extra = alpm_db::missing_optdeps(landed);
    if extra.is_empty() {
        return;
    }
    println!(
        "{} Optional dependencies: {}",
        ">>>".t_green().bold(),
        extra.join(", ")
    );
    if let Err(e) = rootops::install(&extra, true, &mut |_| {}) {
        eprintln!("{} optdeps: {}", ">>> Error:".t_red().bold(), e);
        return;
    }
    // Keep them removable by --depclean.
    let _ = rootops::set_reason(false, &extra);
}

/// Bool-only wrapper for callers that don't care what landed.
pub(crate) fn repo_install(names: &[String]) -> bool {
    repo_install_landed(names, false).0
}

/// `emerge -u abs/nano neovim`: upgrade only the named packages.
/// Official → libalpm install (newer sync version); AUR/ABS → rebuild.
fn upgrade_selected(cli: &Cli, targets: &[String]) -> anyhow::Result<()> {
    crate::candy::calculating_deps_line();
    println!();

    let mut official: Vec<String> = Vec::new();
    let mut aur: Vec<String> = Vec::new();
    let mut abs: Vec<String> = Vec::new();

    for raw in targets {
        let bare = raw.split('/').next_back().unwrap_or(raw).to_string();
        if raw.starts_with("abs/") || (cli.abs && !raw.contains('/')) {
            abs.push(bare);
            continue;
        }
        if raw.starts_with("aur/") || (cli.aur && !raw.contains('/')) {
            aur.push(bare);
            continue;
        }
        // Keep repo/name so the preferred db is used on install.
        let lookup = if raw.contains('/') && !raw.starts_with("abs/") && !raw.starts_with("aur/") {
            raw.clone()
        } else {
            bare.clone()
        };
        if crate::alpm_db::find_sync_many(std::slice::from_ref(&lookup)).contains_key(&bare) {
            official.push(lookup);
        } else {
            aur.push(bare);
        }
    }

    // package.freeze: drop from selective -u targets (report once).
    // The one-time UNFREEZE variable releases targets it names.
    {
        crate::hold::report_unfrozen(official.iter().chain(aur.iter()).chain(abs.iter()));
        let (ok, held) = crate::hold::split_frozen(&official);
        crate::hold::report_frozen(&held);
        official = ok;
        let (ok, held) = crate::hold::split_frozen(&aur);
        crate::hold::report_frozen(&held);
        aur = ok;
        let (ok, held) = crate::hold::split_frozen(&abs);
        crate::hold::report_frozen(&held);
        abs = ok;
    }

    let pins = world_set::world_origin_pins();
    let upgradeable = crate::alpm_db::upgradeable_detail(&pins);
    let mut plan_count = 0usize;
    // Only packages with a real upgrade are installed; up-to-date ones are
    // listed and skipped (emerge -u does not reinstall for fun).
    let mut official_todo: Vec<String> = Vec::new();
    for name in &official {
        if let Some((_, old, newv, repo)) = upgradeable.iter().find(|(n, _, _, _)| n == name) {
            let atom = if repo.is_empty() {
                name.clone()
            } else {
                format!("{}/{}", repo, name)
            };
            println!(
                "[{} {:<4}] {} [{} -> {}]",
                "ebuild".t_green(),
                "U".t_yellow().bold(),
                atom.t_yellow().bold(),
                old,
                newv
            );
            // Prefer repo/name so the pin survives into the install txn.
            official_todo.push(if repo.is_empty() {
                name.clone()
            } else {
                format!("{}/{}", repo, name)
            });
            plan_count += 1;
        } else if crate::alpm_db::is_installed(name) {
            println!(
                "[{} {:<4}] {} (already up to date)",
                "ebuild".t_green(),
                "R".t_cyan().bold(),
                name.t_green().bold()
            );
        } else {
            println!(
                "[{} {:<4}] {}",
                "ebuild".t_green(),
                "N".t_green().bold(),
                name.t_green().bold()
            );
            official_todo.push(name.clone());
            plan_count += 1;
        }
    }
    for name in &aur {
        println!(
            "[{} {:<4}] {} (AUR rebuild)",
            "ebuild".t_green(),
            "U".t_yellow().bold(),
            format!("aur/{}", name).t_yellow().bold()
        );
        plan_count += 1;
    }
    for name in &abs {
        println!(
            "[{} {:<4}] {} (ABS rebuild)",
            "ebuild".t_green(),
            "U".t_yellow().bold(),
            format!("abs/{}", name).t_yellow().bold()
        );
        plan_count += 1;
    }
    println!();
    println!("{}: {} package(s)", "Total".bold(), plan_count);
    println!();

    if plan_count == 0 {
        println!(">>> Nothing to upgrade.");
        return Ok(());
    }
    if cli.pretend {
        return Ok(());
    }
    if !confirm_merge(cli.ask) {
        return Ok(());
    }

    if !official_todo.is_empty() {
        println!(">>> Upgrading official packages...");
        let (ok, _) = repo_install_landed(&official_todo, false);
        if !ok && !cli.keep_going {
            return Ok(());
        }
    }
    if !aur.is_empty() {
        println!(">>> Upgrading AUR packages...");
        scan_aur_pkgbuilds_or_abort(&aur);
        let ok = aur_install(
            &aur,
            false,
            false,
            cli.oneshot,
            cli.skippgp,
            cli.edit,
            cli.no_sandbox,
            cli.skip_srcinfo_regen,
            cli.unshare_net_build,
            cli.pkgbuild_view,
        );
        if !ok && !cli.keep_going {
            return Ok(());
        }
    }
    if !abs.is_empty() {
        println!(">>> Upgrading ABS packages...");
        let ok = abs_install(
            &abs,
            false,
            false,
            cli.oneshot,
            cli.skippgp,
            cli.edit,
            cli.autopgp,
            cli.no_sandbox,
            cli.skip_srcinfo_regen,
            cli.unshare_net_build,
            cli.pkgbuild_view,
            true, // plan already shown in upgrade_selected
        );
        if !ok && !cli.keep_going {
            return Ok(());
        }
    }
    println!("{} Jobs complete", ">>>".t_green().bold());
    Ok(())
}

/// Packages to hold back during `-u`: `--exclude`, every installed
/// package a mask covers (bare entries directly, repo-prefixed ones via
/// the installed package's origin repo), and package.freeze /
/// EMERGE_FREEZE. aur/abs-prefixed entries are matched in their own
/// halves, where the source is known.
///
/// Install packages named next to `-u @world` (repo / AUR / ABS).
/// `emerge -C` / `emerge -c atom…` / `--prune` on something the active
/// profile asks for: Portage-style `!!!` warning (the unmerge still
/// goes ahead after the countdown / --ask).
fn warn_profile_unmerge(pkgs: &[String]) {
    let system = crate::profile::system_names();
    let listed = crate::profile::package_names();
    let mut any = false;
    for p in pkgs {
        let bare = p.split('/').next_back().unwrap_or(p);
        if system.contains(bare) {
            eprintln!(
                "{} '{}' is part of your system profile.",
                "!!!".t_red().bold(),
                bare
            );
            eprintln!(
                "{} Unmerging it may be damaging to your system.",
                "!!!".t_red().bold()
            );
            any = true;
        } else if listed.contains(bare) {
            eprintln!(
                "{} '{}' is listed in your profile packages; the profile will want it back.",
                "!!!".t_yellow().bold(),
                bare
            );
            any = true;
        }
    }
    if any {
        eprintln!();
    }
}

/// @system (profile `*pkg`) members that are not installed yet, exist in a
/// sync db and are neither masked nor excluded. Pulled in by `-u @world`.
fn missing_system_pkgs() -> Vec<String> {
    let mut v: Vec<String> = crate::profile::system_names()
        .into_iter()
        .filter(|n| !crate::alpm_db::is_installed(n))
        .filter(|n| !crate::profile::is_masked(n, None) && !runtime::is_excluded(n))
        .filter(|n| {
            let found = crate::alpm_db::find_sync(n).is_some();
            if !found {
                eprintln!(
                    "{} @system: {} is not in any sync database, skipped",
                    ">>> Warning:".t_yellow().bold(),
                    n
                );
            }
            found
        })
        .collect();
    v.sort();
    v
}

fn install_targets_after_upgrade(cli: &Cli, targets: &[String]) -> bool {
    let mut abs_pkgs: Vec<String> = Vec::new();
    let mut aur_pkgs: Vec<String> = Vec::new();
    let mut rest: Vec<String> = Vec::new();
    for p in targets {
        if let Some(n) = p.strip_prefix("abs/") {
            abs_pkgs.push(n.to_string());
        } else if let Some(n) = p.strip_prefix("aur/") {
            aur_pkgs.push(n.to_string());
        } else if p.contains('/') {
            rest.push(p.clone());
        } else if cli.abs {
            abs_pkgs.push(p.clone());
        } else if cli.aur {
            aur_pkgs.push(p.clone());
        } else {
            rest.push(p.clone());
        }
    }
    let mut ok = true;
    if !rest.is_empty() {
        let mut show = |_ev: &str| {};
        if let Err(e) = rootops::install(&rest, false, &mut show) {
            eprintln!("{} {}", ">>> Error:".t_red().bold(), e);
            ok = false;
        } else {
            let _ = world_set::add_to_world_set(&rest, None);
        }
    }
    if !aur_pkgs.is_empty() {
        // ask=false: the -u plan prompt already covered this run.
        if !packages::aur_install(
            &aur_pkgs,
            false,
            false,
            cli.oneshot,
            cli.skippgp,
            cli.edit,
            cli.no_sandbox,
            cli.skip_srcinfo_regen,
            cli.unshare_net_build,
            cli.pkgbuild_view,
        ) {
            ok = false;
        }
    }
    if !abs_pkgs.is_empty()
        && !packages::abs_install(
            &abs_pkgs,
            false,
            false,
            cli.oneshot,
            cli.skippgp,
            cli.edit,
            cli.autopgp,
            cli.no_sandbox,
            cli.skip_srcinfo_regen,
            cli.unshare_net_build,
            cli.pkgbuild_view,
            false,
        )
    {
        ok = false;
    }
    ok
}

/// Gentoo flags accepted for compatibility that do nothing.
const DUMMY_FLAGS: &[(&str, Option<char>)] = &[
    ("--newuse", Some('N')),
    ("--emptytree", Some('e')),
    ("--verbose-conflicts", None),
    ("--noconfmem", None),
    ("--columns", None),
    ("--complete-graph", None),
    ("--changed-use", None),
    ("--backtrack", None),
    ("--changelog", Some('l')),
    ("--newrepo", None),
    ("--reinstall", None),
    ("--with-bdeps", None),
    ("--alert", Some('A')),
    ("--quiet", Some('q')),
];

/// Dummy flags typed on the command line (not from make.conf), as typed,
/// once each, in argv order.
fn dummy_flags_in(argv: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for token in argv.iter().skip(1) {
        if token == "--" {
            break;
        }
        let mut hits: Vec<String> = Vec::new();
        if let Some(long) = token.strip_prefix("--") {
            let base = format!("--{}", long.split('=').next().unwrap_or(long));
            if DUMMY_FLAGS.iter().any(|(l, _)| *l == base) {
                hits.push(base);
            }
        } else if token.starts_with('-') && token.len() > 1 {
            for c in token.chars().skip(1) {
                if DUMMY_FLAGS.iter().any(|(_, s)| *s == Some(c)) {
                    hits.push(format!("-{c}"));
                }
            }
        }
        for h in hits {
            if !out.contains(&h) {
                out.push(h);
            }
        }
    }
    out
}

/// `>>> Flags: -N, --emptytree are dummy - ignored`
fn note_dummy_flags(argv: &[String]) {
    let flags = dummy_flags_in(argv);
    if flags.is_empty() {
        return;
    }
    eprintln!(
        "{} Flags: {} {} dummy - ignored",
        ">>>".t_yellow().bold(),
        flags.join(", "),
        if flags.len() == 1 { "is" } else { "are" }
    );
}

fn upgrade_ignores() -> Vec<String> {
    let mut names: Vec<String> = runtime::get().exclude.iter().cloned().collect();

    if !mask::masks().is_empty() {
        let installed: Vec<String> = alpm_db::installed_names().into_iter().collect();
        // Prefer world/set origin pins over "first sync db with same
        // version". A local mirror repo named `world`/`system` that
        // copies official packages would otherwise make every mirrored
        // package look like `world/*` and get held by package.mask
        // `world/*` / `system/*`.
        let pins = world_set::world_origin_pins();
        let repos = world_set::get_pkg_repos_batch(&installed);
        for name in installed {
            // package.unmask / one-time UNMASK release the hold.
            if mask::user_mask_holds(&name, None) {
                names.push(name);
                continue;
            }
            // Pin from world file, else resolved origin. Meta mirror pins
            // (world/system) are demoted when repos_batch already found a
            // real origin — otherwise package.mask world/* holds every
            // mirrored extra package.
            let resolved = repos
                .get(&name)
                .and_then(|r| r.clone())
                .filter(|r| r != "None");
            let pin = pins.get(&name).cloned();
            let origin = match (pin, resolved) {
                (Some(p), Some(r))
                    if alpm_db::is_meta_mirror_repo(&p) && !alpm_db::is_meta_mirror_repo(&r) =>
                {
                    Some(r)
                }
                (Some(p), _) => Some(p),
                (None, r) => r,
            };
            if let Some(repo) = origin {
                if repo == "aur" || repo == "abs" || repo == "local" {
                    continue;
                }
                if mask::user_mask_holds(&name, Some(repo.as_str())) {
                    names.push(name);
                }
            }
        }
    }
    // package.freeze + EMERGE_FREEZE — never upgrade these (stricter than IgnorePkg).
    // is_frozen already honours the one-time UNFREEZE; exact freeze names
    // in the libalpm --ignore list are released the same way (the ignore
    // list has no repo context, so only bare atoms can release here).
    for name in alpm_db::installed_names() {
        if hold::is_frozen(&name) {
            names.push(name);
        }
    }
    names.extend(
        hold::freeze_list()
            .exact_ignore_names()
            .into_iter()
            .filter(|n| !hold::env_unfreeze_matches(n, None)),
    );

    names.sort();
    names.dedup();
    names
}

// ── Action priority: first exclusive action on the command line wins ─────
// Options may mix freely. --sync is not exclusive (can fall through).
// --scan with --usepkgbuild is one action + modifier.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActionKind {
    Help,
    Version,
    Info,
    PkgInfo,
    News,
    ListSets,
    ListProfiles,
    SetProfile,
    CleanSourceCache,
    CheckDevel,
    UsePkgbuild,
    UsePkg,
    RevdepRebuild,
    Scan,
    Search,
    Regen,
    RegenWorld,
    RegenSets,
    RegenWorldFromExplicit,
    Prune,
    Resume,
    Undo,
    Select,
    Deselect,
    CheckWorld,
    Update,
    Depclean,
    Unmerge,
}

impl ActionKind {
    /// Name as Portage prints it in "Multiple actions requested".
    fn portage_name(self) -> &'static str {
        match self {
            ActionKind::News => "check-news",
            other => other.label().trim_start_matches("--"),
        }
    }

    fn label(self) -> &'static str {
        match self {
            ActionKind::Help => "--help",
            ActionKind::Version => "--version",
            ActionKind::Info => "--info",
            ActionKind::PkgInfo => "--pkginfo",
            ActionKind::News => "--news",
            ActionKind::ListSets => "--list-sets",
            ActionKind::ListProfiles => "--list-profiles",
            ActionKind::SetProfile => "--set-profile",
            ActionKind::CleanSourceCache => "--clean-source-cache",
            ActionKind::CheckDevel => "--check-devel",
            ActionKind::UsePkgbuild => "--usepkgbuild",
            ActionKind::UsePkg => "--usepkg",
            ActionKind::RevdepRebuild => "--revdep-rebuild",
            ActionKind::Scan => "--scan",
            ActionKind::Search => "--search",
            ActionKind::Regen => "--regen",
            ActionKind::RegenWorld => "--regen-world",
            ActionKind::RegenSets => "--regen-sets",
            ActionKind::RegenWorldFromExplicit => "--regen-world-from-explicit",
            ActionKind::Prune => "--prune",
            ActionKind::Resume => "--resume",
            ActionKind::Undo => "--undo",
            ActionKind::Select => "--select",
            ActionKind::Deselect => "--deselect",
            ActionKind::CheckWorld => "--check-world",
            ActionKind::Update => "--update",
            ActionKind::Depclean => "--depclean",
            ActionKind::Unmerge => "--unmerge",
        }
    }
}

fn action_from_long(token: &str) -> Option<ActionKind> {
    let base = token.split('=').next().unwrap_or(token);
    match base {
        "--help" => Some(ActionKind::Help),
        "--version" => Some(ActionKind::Version),
        "--info" => Some(ActionKind::Info),
        "--pkginfo" => Some(ActionKind::PkgInfo),
        "--news" => Some(ActionKind::News),
        "--list-sets" => Some(ActionKind::ListSets),
        "--list-profiles" => Some(ActionKind::ListProfiles),
        "--set-profile" => Some(ActionKind::SetProfile),
        "--clean-source-cache" => Some(ActionKind::CleanSourceCache),
        "--check-devel" => Some(ActionKind::CheckDevel),
        "--usepkgbuild" => Some(ActionKind::UsePkgbuild),
        "--usepkg" => Some(ActionKind::UsePkg),
        "--revdep-rebuild" => Some(ActionKind::RevdepRebuild),
        "--scan" => Some(ActionKind::Scan),
        "--search" | "--searchdesc" => Some(ActionKind::Search),
        "--regen" => Some(ActionKind::Regen),
        "--regen-world" => Some(ActionKind::RegenWorld),
        "--regen-sets" => Some(ActionKind::RegenSets),
        "--regen-world-from-explicit" => Some(ActionKind::RegenWorldFromExplicit),
        "--prune" => Some(ActionKind::Prune),
        "--resume" => Some(ActionKind::Resume),
        "--undo" => Some(ActionKind::Undo),
        "--select" => Some(ActionKind::Select),
        "--deselect" => Some(ActionKind::Deselect),
        "--check-world" => Some(ActionKind::CheckWorld),
        "--update" => Some(ActionKind::Update),
        "--depclean" => Some(ActionKind::Depclean),
        "--unmerge" => Some(ActionKind::Unmerge),
        _ => None,
    }
}

fn action_from_short_char(c: char) -> Option<ActionKind> {
    match c {
        'h' => Some(ActionKind::Help),
        'V' => Some(ActionKind::Version),
        's' => Some(ActionKind::Search),
        'S' => Some(ActionKind::Search),
        'u' => Some(ActionKind::Update),
        'c' => Some(ActionKind::Depclean),
        'C' => Some(ActionKind::Unmerge),
        _ => None,
    }
}

fn active_actions(cli: &Cli) -> Vec<ActionKind> {
    let mut out = Vec::new();
    if cli.help {
        out.push(ActionKind::Help);
    }
    if cli.version {
        out.push(ActionKind::Version);
    }
    if cli.info {
        out.push(ActionKind::Info);
    }
    if !cli.pkginfo.is_empty() {
        out.push(ActionKind::PkgInfo);
    }
    if cli.news.is_some() {
        out.push(ActionKind::News);
    }
    if cli.list_sets {
        out.push(ActionKind::ListSets);
    }
    if cli.list_profiles {
        out.push(ActionKind::ListProfiles);
    }
    if cli.set_profile.is_some() {
        out.push(ActionKind::SetProfile);
    }
    if cli.clean_source_cache {
        out.push(ActionKind::CleanSourceCache);
    }
    if cli.check_devel {
        out.push(ActionKind::CheckDevel);
    }
    if cli.usepkgbuild.is_some() {
        out.push(ActionKind::UsePkgbuild);
    }
    if !cli.usepkg.is_empty() {
        out.push(ActionKind::UsePkg);
    }
    if cli.revdep_rebuild {
        out.push(ActionKind::RevdepRebuild);
    }
    // standalone --scan only; with --usepkgbuild it is a modifier
    if cli.scan && cli.usepkgbuild.is_none() {
        out.push(ActionKind::Scan);
    }
    if cli.search || cli.searchdesc {
        out.push(ActionKind::Search);
    }
    if cli.regen {
        out.push(ActionKind::Regen);
    }
    if cli.regen_world {
        out.push(ActionKind::RegenWorld);
    }
    if cli.regen_sets.is_some() {
        out.push(ActionKind::RegenSets);
    }
    if cli.regen_world_from_explicit {
        out.push(ActionKind::RegenWorldFromExplicit);
    }
    if cli.prune {
        out.push(ActionKind::Prune);
    }
    if cli.resume {
        out.push(ActionKind::Resume);
    }
    if cli.undo {
        out.push(ActionKind::Undo);
    }
    if cli.select {
        out.push(ActionKind::Select);
    }
    if cli.deselect {
        out.push(ActionKind::Deselect);
    }
    if cli.check_world {
        out.push(ActionKind::CheckWorld);
    }
    if cli.update {
        out.push(ActionKind::Update);
    }
    if cli.depclean {
        out.push(ActionKind::Depclean);
    }
    if cli.unmerge {
        out.push(ActionKind::Unmerge);
    }
    out
}

/// Active actions in argv order (each once); short clusters are scanned
/// letter by letter. Any not seen in argv follow, in `active` order.
fn actions_in_argv_order(argv: &[String], active: &[ActionKind]) -> Vec<ActionKind> {
    let mut out: Vec<ActionKind> = Vec::new();
    let push = |k: ActionKind, out: &mut Vec<ActionKind>| {
        if active.contains(&k) && !out.contains(&k) {
            out.push(k);
        }
    };
    for token in argv.iter().skip(1) {
        if token == "--" {
            break;
        }
        if token.starts_with("--") {
            if let Some(kind) = action_from_long(token) {
                push(kind, &mut out);
            }
        } else if token.starts_with('-') && token.len() > 1 {
            for c in token.chars().skip(1) {
                if let Some(kind) = action_from_short_char(c) {
                    push(kind, &mut out);
                }
            }
        }
    }
    for &k in active {
        push(k, &mut out);
    }
    out
}

/// Portage's text, byte for byte (blank line before and after).
fn multiple_actions_message(a: ActionKind, b: ActionKind) -> String {
    format!(
        "\n!!! Multiple actions requested... Please choose one only.\n!!! '{}' or '{}'\n\n",
        a.portage_name(),
        b.portage_name()
    )
}

/// Like Portage: two actions at once is an error, nothing is guessed.
/// Names the first two in argv order and exits 1.
fn enforce_action_priority(cli: &Cli, argv: &[String]) {
    let order = actions_in_argv_order(argv, &active_actions(cli));
    if let [a, b, ..] = order[..] {
        eprint!("{}", multiple_actions_message(a, b));
        std::process::exit(1);
    }
}

/// After a partially failed `--keep-going` run, replaces the saved
/// resume state with just the failed packages. False (state untouched)
/// when nothing failed.
fn save_failed_resume(cli: &Cli) -> bool {
    let failed = runtime::failed_atoms();
    if failed.is_empty() {
        return false;
    }
    let bare: Vec<String> = failed
        .iter()
        .map(|a| a.split('/').next_back().unwrap_or(a).to_string())
        .collect();
    save_resume_state(&build_resume_args(cli, &bare, false));
    println!(
        "{} {} package(s) failed; `{}` will retry just those.",
        ">>>".t_yellow().bold(),
        bare.len(),
        "emerge --resume".t_cyan()
    );
    true
}

/// `--noreplace`: keep only targets that are new, older than the
/// candidate, or whose candidate version is unknown (normal flow reports).
fn drop_up_to_date(targets: Vec<String>, abs_flag: bool) -> Vec<String> {
    let bare = |p: &str| p.split('/').next_back().unwrap_or(p).to_string();
    // Only installed targets need a version lookup; abs/ is never skipped.
    let installed: Vec<&String> = targets
        .iter()
        .filter(|p| !p.starts_with("abs/") && !abs_flag && alpm_db::is_installed(&bare(p.as_str())))
        .collect();
    if installed.is_empty() {
        return targets;
    }
    // Candidate version: sync dbs first (unless aur/), then the AUR.
    let mut cand: HashMap<String, String> = HashMap::new();
    let repo_names: Vec<String> = installed
        .iter()
        .filter(|p| !p.starts_with("aur/"))
        .map(|p| bare(p.as_str()))
        .collect();
    for (n, p) in alpm_db::find_sync_many(&repo_names) {
        cand.insert(n, p.version);
    }
    let aur_names: Vec<String> = installed
        .iter()
        .map(|p| bare(p.as_str()))
        .filter(|n| !cand.contains_key(n))
        .collect();
    if !aur_names.is_empty() {
        for i in aur::rpc_info(&aur_names) {
            cand.insert(i.name, i.version);
        }
    }
    let skip: HashSet<String> = installed
        .iter()
        .map(|p| bare(p.as_str()))
        .filter(|n| {
            cand.get(n)
                .map(|v| packages::pkg_status(n, v) != "U")
                .unwrap_or(false)
        })
        .collect();
    targets
        .into_iter()
        .filter(|p| !skip.contains(&bare(p.as_str())))
        .collect()
}

/// Targets already satisfied by an installed package that *provides* the
/// name (aura-emerge-git provides aura-emerge): dropped, with a note.
/// `all` (--noreplace) covers every target, otherwise only set members.
fn drop_provided(targets: Vec<String>, all: bool, set_members: &HashSet<String>) -> Vec<String> {
    let providers = alpm_db::installed_providers();
    if providers.is_empty() {
        return targets;
    }
    targets
        .into_iter()
        .filter(|t| {
            if t.starts_with("abs/") || !(all || set_members.contains(t)) {
                return true;
            }
            let bare = t.split('/').next_back().unwrap_or(t);
            if alpm_db::is_installed(bare) {
                return true;
            }
            match providers.get(bare) {
                Some(by) => {
                    println!(
                        "{} {}: already satisfied by installed {} (provides it) - skipped",
                        ">>>".t_green().bold(),
                        bare,
                        by
                    );
                    false
                }
                None => true,
            }
        })
        .collect()
}

/// Reconstructs the argv-equivalent of the current invocation for
/// `--resume`. Excludes --pretend/--ask/--resume/--skipfirst (how to
/// run it, not what it is).
/// `-u` with no package, no set and no `@world`.
fn is_bare_update(no_targets: bool, has_world: bool) -> bool {
    no_targets && !has_world
}

fn build_resume_args(cli: &Cli, target_pkgs: &[String], has_world: bool) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    if cli.update {
        args.push("--update".to_string());
    }
    if cli.aur {
        args.push("--aur".to_string());
    }
    if cli.repos {
        args.push("--repos".to_string());
    }
    if cli.abs {
        args.push("--abs".to_string());
    }
    if cli.skippgp {
        args.push("--skippgp".to_string());
    }
    if cli.autopgp {
        args.push("--autopgp".to_string());
    }
    if cli.autokeyring {
        args.push("--autokeyring".to_string());
    }
    if cli.edit {
        args.push("--edit".to_string());
    }
    if cli.skip_srcinfo_regen {
        args.push("--skip-srcinfo-regen".to_string());
    }
    if cli.oneshot {
        args.push("--oneshot".to_string());
    }
    if cli.noreplace {
        args.push("--noreplace".to_string());
    }
    if cli.aeforce {
        args.push("--aeforce".to_string());
    }
    if cli.noaefile {
        args.push("--noaefile".to_string());
    }
    if cli.with_optdeps {
        args.push("--with-optdeps".to_string());
    }
    if cli.verbose {
        args.push("--verbose".to_string());
    }
    if cli.refresh {
        args.push("--refresh".to_string());
    }
    if cli.err_install {
        args.push("--err-install".to_string());
    }
    if cli.no_sandbox {
        args.push("--no-sandbox".to_string());
    }
    if cli.unshare_net_build {
        args.push("--unshare-net-build".to_string());
    }
    if cli.keep_going {
        args.push("--keep-going".to_string());
    }
    // One token per flag=value: a separate `--exclude <value>` pair made
    // the value look like a package token to any scanner of this file
    // (see the --skipfirst handling in the --resume path), and the
    // dangling --exclude then swallowed the next real token.
    for e in &cli.exclude {
        args.push(format!("--exclude={}", e));
    }
    if has_world {
        args.push("@world".to_string());
    }
    args.extend(target_pkgs.iter().cloned());
    args
}

// ── --sudoloop: keep the sudo timestamp cache warm ─────────────────────────

/// Primes sudo synchronously, then refreshes the timestamp every 60s in
/// a background thread for the process's life. Fire-and-forget.
///
/// Returns false if the initial `sudo -v` fails, so the caller can warn
/// instead of pretending the loop is active.
fn start_sudoloop() -> bool {
    let primed = Command::new(SUDO_BIN)
        .arg("-v")
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !primed {
        return false;
    }
    std::thread::spawn(|| {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(60));
            let _ = Command::new(SUDO_BIN)
                .arg("-v")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    });
    true
}

// ── Binary existence check ────────────────────────────────────────────────────

/// Abort early if required binaries are missing.
fn check_binaries() {
    // git is load-bearing since AUR interaction goes through aur.rs
    // directly now. curl is gone from this list -- HTTP now goes
    // through the in-process ureq client in http.rs.
    for bin in &[SUDO_BIN, TEE_BIN, MV_BIN, RM_BIN, aur::GIT_BIN] {
        if !std::path::Path::new(bin).exists() {
            eprintln!(">>> Fatal: required binary not found: {}", bin);
            std::process::exit(1);
        }
    }
}

// ── Symlink guard ─────────────────────────────────────────────────────────────

/// Returns true if the path is safe (not a symlink, or does not exist yet).
/// Prefer `read_to_string_nofollow` / `open_nofollow` for reads — those close
/// the TOCTOU window between this check and the open. Keep this for write-side
/// prechecks and non-file probes.
pub(crate) fn is_safe_path(path: &str) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => !meta.file_type().is_symlink(),
        Err(_) => true,
    }
}

/// Open `path` for reading with `O_NOFOLLOW` so a leaf symlink cannot be
/// swapped in between a metadata check and the open (classic TOCTOU).
/// Parent components may still be symlinks — same model as `is_safe_path`.
#[cfg(unix)]
pub(crate) fn open_nofollow(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(not(unix))]
pub(crate) fn open_nofollow(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

/// Read the whole file via `open_nofollow`.
pub(crate) fn read_to_string_nofollow(
    path: impl AsRef<std::path::Path>,
) -> std::io::Result<String> {
    use std::io::Read;
    let mut f = open_nofollow(path.as_ref())?;
    let mut s = String::new();
    f.read_to_string(&mut s)?;
    Ok(s)
}

/// True when `err` is the kernel refusing a leaf symlink (`ELOOP`) or a
/// similar "not a regular openable file" failure after `O_NOFOLLOW`.
pub(crate) fn is_symlink_open_error(err: &std::io::Error) -> bool {
    // Linux returns ELOOP when O_NOFOLLOW hits a leaf symlink.
    err.raw_os_error() == Some(libc::ELOOP)
}

// ── Search output (Portage-style) ───────────────────────────────────────────

fn fmt_kib(bytes: i64) -> String {
    if bytes <= 0 {
        return "0 KiB".to_string();
    }
    let kib = (bytes as f64 / 1024.0).round() as i64;
    // Thin space like Gentoo's "12 714 KiB" is optional; plain is fine.
    let s = kib.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(' ');
        }
        out.push(c);
    }
    format!("{} KiB", out.chars().rev().collect::<String>())
}

/// Unix timestamp → `YYYY-MM-DD` (UTC, no chrono dep).
fn fmt_unix_date(ts: i64) -> String {
    if ts <= 0 {
        return String::new();
    }
    // civil_from_days (Howard Hinnant), days since 1970-01-01.
    let z = ts.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{:04}-{:02}-{:02}", y, m, d)
}

fn push_field(out: &mut String, label: &str, value: &str) {
    if !value.is_empty() {
        out.push_str(&format!("      {:<15} {}\n", format!("{}:", label), value));
    }
}

fn masked_tag(name: &str, repo: Option<&str>) -> String {
    if crate::mask::is_blocked(name, repo) || crate::mask::is_blocked(name, None) {
        format!(" {}", "[ Masked ]".t_red().bold())
    } else {
        String::new()
    }
}

fn installed_tag(installed: bool) -> String {
    if installed {
        format!(" {}", "[ Installed ]".t_green().bold())
    } else {
        String::new()
    }
}

/// One package block at a time (buffered), not line-by-line flushes.
fn print_sync_search_results(results: &[crate::alpm_db::AlpmPkg], verbose: bool) {
    use std::io::Write;
    let mut out = String::with_capacity(results.len().saturating_mul(160));
    for p in results {
        let tag = format!(
            "{}{}",
            masked_tag(&p.name, Some(p.repo.as_str())),
            installed_tag(p.installed)
        );
        out.push_str(&format!(
            "*  {}/{}{}\n",
            p.repo.t_magenta().bold(),
            p.name.bold(),
            tag
        ));
        out.push_str(&format!(
            "      Latest version available: {}\n",
            p.version.t_green()
        ));
        if verbose {
            let inst = if p.installed && !p.installed_version.is_empty() {
                p.installed_version.as_str()
            } else {
                "[ Not Installed ]"
            };
            out.push_str(&format!("      Latest version installed: {}\n", inst));
            out.push_str(&format!("      Size of files: {}\n", fmt_kib(p.size)));
            push_field(&mut out, "Homepage", &p.url);
            push_field(&mut out, "Last Updated", &fmt_unix_date(p.build_date));
        }
        if !p.description.is_empty() {
            out.push_str(&format!("      Description:   {}\n", p.description));
        }
        if verbose {
            push_field(&mut out, "License", &p.licenses);
            push_field(&mut out, "Provides", &p.provides);
            push_field(&mut out, "Dependencies", &p.depends);
            push_field(&mut out, "Make Dependencies", &p.makedepends);
            push_field(&mut out, "Conflicts", &p.conflicts);
        }
        out.push('\n');
    }
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(out.as_bytes());
    let _ = stdout.flush();
}

fn print_abs_search_results(results: &[crate::alpm_db::AlpmPkg], verbose: bool) {
    use std::io::Write;
    let mut out = String::with_capacity(results.len().saturating_mul(160));
    for p in results {
        let tag = format!(
            "{}{}",
            masked_tag(&p.name, Some("abs")),
            installed_tag(p.installed)
        );
        out.push_str(&format!(
            "*  {}/{}{}\n",
            "abs".t_yellow().bold(),
            p.name.bold(),
            tag
        ));
        out.push_str(&format!(
            "      Latest version available: {}\n",
            p.version.t_green()
        ));
        if verbose {
            let inst = if p.installed && !p.installed_version.is_empty() {
                p.installed_version.as_str()
            } else {
                "[ Not Installed ]"
            };
            out.push_str(&format!("      Latest version installed: {}\n", inst));
            out.push_str(&format!("      Size of files: {}\n", fmt_kib(p.size)));
            push_field(&mut out, "Homepage", &p.url);
            push_field(&mut out, "Last Updated", &fmt_unix_date(p.build_date));
        }
        if !p.description.is_empty() {
            out.push_str(&format!("      Description:   {}\n", p.description));
        }
        if verbose {
            push_field(&mut out, "License", &p.licenses);
            push_field(&mut out, "Provides", &p.provides);
            push_field(&mut out, "Dependencies", &p.depends);
            push_field(&mut out, "Make Dependencies", &p.makedepends);
            push_field(&mut out, "Conflicts", &p.conflicts);
        }
        out.push('\n');
    }
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(out.as_bytes());
    let _ = stdout.flush();
}

fn print_aur_search_results(results: &[aur::AurPkgInfo], verbose: bool) {
    use std::io::Write;
    // One localdb pass: tags always, versions for -sv.
    let installed = crate::alpm_db::installed_versions();
    let mut out = String::with_capacity(results.len().saturating_mul(200));
    for r in results {
        let mut tag = masked_tag(&r.name, Some("aur"));
        tag.push_str(&installed_tag(installed.contains_key(&r.name)));
        if r.out_of_date {
            tag.push_str(&format!(" {}", "[out of date]".t_red().bold()));
        }
        out.push_str(&format!(
            "*  {}/{}{}\n",
            "aur".t_magenta().bold(),
            r.name.bold(),
            tag
        ));
        out.push_str(&format!(
            "      Latest version available: {}\n",
            r.version.t_green()
        ));
        if verbose {
            let inst = installed
                .get(&r.name)
                .map(|s| s.as_str())
                .unwrap_or("[ Not Installed ]");
            out.push_str(&format!("      Latest version installed: {}\n", inst));
            if r.pkgbase != r.name {
                out.push_str(&format!("      Package Base:  {}\n", r.pkgbase));
            }
            out.push_str(&format!(
                "      Maintainer:    {}\n",
                r.maintainer.as_deref().unwrap_or("(orphan)")
            ));
            out.push_str(&format!("      Votes:         {}\n", r.num_votes));
            out.push_str(&format!("      Popularity:    {:.2}\n", r.popularity));
            push_field(&mut out, "Homepage", &r.url);
            push_field(&mut out, "Last Updated", &fmt_unix_date(r.last_modified));
        }
        if !r.description.is_empty() {
            out.push_str(&format!("      Description:   {}\n", r.description));
        }
        if verbose {
            push_field(&mut out, "License", &r.license);
            push_field(&mut out, "Provides", &r.provides);
            push_field(&mut out, "Dependencies", &r.depends);
            push_field(&mut out, "Make Dependencies", &r.makedepends);
            push_field(&mut out, "Conflicts", &r.conflicts);
        }
        out.push('\n');
    }
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(out.as_bytes());
    let _ = stdout.flush();
}

/// Verbose AUR info (`-sv` / exact match via RPC info).
fn print_aur_info_results(results: &[aur::AurPkgInfo]) {
    print_aur_search_results(results, true);
}

// ── Command helper ────────────────────────────────────────────────────────────

fn run_cmd(prog: &str, args: &[&str], packages: &[String]) -> bool {
    let mut cmd = Command::new(prog);
    cmd.args(args);
    for p in packages {
        cmd.arg(p);
    }
    match cmd.status() {
        Ok(s) => s.success(),
        Err(e) => {
            eprintln!(">>> Execution error ({}): {}", prog, e);
            false
        }
    }
}

/// Reads one line from stdin byte-by-byte via the raw fd, bypassing
/// Rust's `Stdin` (which over-reads its own buffer) -- a spawned child
/// (a package tool) inheriting stdin needs its own interactive read right
/// after, and any over-read bytes would be lost to it.
///
/// `None` = end of input with nothing read (closed or exhausted stdin),
/// as opposed to `Some("")` for a bare Enter. A prompt whose default is
/// Yes must not take a closed stdin for an answer.
#[cfg(unix)]
pub(crate) fn read_line_opt() -> Option<String> {
    use std::os::unix::io::FromRawFd;
    // SAFETY: fd 0 is always open; we forget the File so Drop does not close it.
    let mut file = unsafe { std::fs::File::from_raw_fd(0) };
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    let mut ended = false;
    loop {
        match std::io::Read::read(&mut file, &mut byte) {
            Ok(0) => {
                ended = true; // EOF
                break;
            }
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                line.push(byte[0]);
            }
            Err(_) => {
                ended = true;
                break;
            }
        }
    }
    std::mem::forget(file); // don't close fd 0 out from under the process
    if ended && line.is_empty() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&line)
            .trim_end_matches('\r')
            .to_string(),
    )
}

#[cfg(not(unix))]
pub(crate) fn read_line_opt() -> Option<String> {
    let mut line = String::new();
    match io::stdin().lock().read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.trim_end().to_string()),
    }
}

/// `read_line_opt` with end of input as an empty line.
pub(crate) fn read_line_raw() -> String {
    read_line_opt().unwrap_or_default()
}

/// `--undo` is destructive either way (it removes or reinstalls real
/// packages), so it always confirms -- Enter stays No, unlike the merge
/// prompt. `--pretend` never reaches this (it does nothing at all).
fn confirm_undo() -> bool {
    print!(
        "Proceed with the undo? [{}/{}] ",
        "Yes".t_green().bold(),
        "No".t_red().bold()
    );
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let answer = read_line_raw();
    let ok = matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes");
    if !ok {
        println!("{} Quitting.", ">>>".t_yellow().bold());
    }
    ok
}

/// Reset SIGPIPE to its default disposition (terminate, not panic).
#[cfg(unix)]
fn reset_sigpipe() {
    unsafe extern "C" {
        fn signal(signum: i32, handler: usize) -> usize;
    }
    const SIGPIPE: i32 = 13;
    const SIG_DFL: usize = 0;
    // SAFETY: signal() with SIG_DFL is well-defined; no other signal state touched.
    unsafe {
        signal(SIGPIPE, SIG_DFL);
    }
}

#[cfg(not(unix))]
fn reset_sigpipe() {}

/// Real-root start: pick the invoking user, start the root helper while
/// we still can, then drop. Any failure here is fatal: never continue
/// as root.
fn become_invoking_user() {
    let acc = match privdrop::resolve() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{} {}", "emerge:".t_red().bold(), e);
            std::process::exit(1);
        }
    };
    // Best effort. If it fails, the first privileged call falls back to
    // the normal `sudo` start, as in a plain user run.
    if let Err(e) = rootops::preopen_as_root(acc.uid, acc.gid) {
        eprintln!(
            "{} could not start the root helper directly ({}); will ask sudo later",
            ">>> Warning:".t_yellow().bold(),
            e
        );
    }
    if let Err(e) = privdrop::become_user(&acc) {
        eprintln!("{} {}", "emerge:".t_red().bold(), e);
        std::process::exit(1);
    }
    if std::env::var_os("AE_DEBUG").is_some() {
        eprintln!(
            "{} started as root, continuing as {} (uid {}); privileged work stays in the helper",
            ">>>".t_cyan().bold(),
            acc.name,
            acc.uid
        );
    }
}

fn main() {
    // args() (not _os) panics on non-UTF-8 argv; the lossy conversion
    // keeps argv[0]/argv[1] dispatch alive for every input.
    let first = std::env::args_os()
        .nth(1)
        .map(|a| a.to_string_lossy().into_owned());
    if first.as_deref() == Some("--ae-service") {
        // Root helper only. Real/effective uid checked inside guard::harden().
        std::process::exit(helper::run());
    }
    if first.as_deref() == Some("--ae-ping") {
        match helper::client::Client::start().and_then(|mut c| c.ping()) {
            Ok(()) => println!("helper ok"),
            Err(e) => {
                eprintln!("{}", e);
                std::process::exit(1);
            }
        }
        return;
    }
    // Optional: `ln -s emerge /usr/bin/eselect` → only `eselect profile …`.
    {
        let argv0 = std::env::args_os()
            .next()
            .map(|a| a.to_string_lossy().into_owned())
            .unwrap_or_default();
        let base = std::path::Path::new(&argv0)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if base == "eselect" {
            std::process::exit(eselect_shim());
        }
    }
    // Started as real root (`sudo emerge ...`, doas, pkexec, `su -`)?
    // The frontend never works as root: the helper is started first
    // (we are root, so no second prompt), then this process becomes the
    // invoking user for good. Resolver, AUR/ABS builds, bwrap and every
    // cache then behave exactly as in a normal user run; privileged work
    // keeps going through the helper protocol.
    // SAFETY: geteuid/getuid are pure getters.
    if unsafe { libc::geteuid() == 0 || libc::getuid() == 0 } {
        become_invoking_user();
    }
    let result = run();

    // --keep-going collects rather than aborts, so the one place that
    // sees the whole run has to be the one that reports it. Paths that
    // abort outright have already printed their own error and exited.
    let had_failures = runtime::print_failure_summary();

    if let Err(e) = result {
        eprintln!("{} {:#}", ">>> Error:".t_red().bold(), e);
        std::process::exit(1);
    }
    if had_failures {
        std::process::exit(1);
    }
    // --sync-explicit (e.g. from EMERGE_DEFAULT_OPTS): only after something
    // was really merged, never after -p, searches or failed runs.
    if logbook::merged_any() {
        if runtime::config().has_feature("sync-explicit") {
            // FEATURES="sync-explicit": switched on in make.conf.
            world_set::sync_explicit(false, false, true);
        } else if runtime::get().sync_explicit {
            // `--sync-explicit` typed next to an install: list and ask.
            world_set::sync_explicit(false, false, false);
        }
    }
}

/// `--undo` of an install: reinstall packages it removed as conflicts
/// (repo or AUR) and put the ones that were in world back there.
fn restore_conflicted(cli: &Cli, items: &[(String, bool)]) -> bool {
    let names: Vec<String> = items.iter().map(|(n, _)| n.clone()).collect();
    println!(
        "{} Restoring conflicting package(s): {}",
        ">>>".t_green().bold(),
        names.join(", ")
    );
    let synced = alpm_db::find_sync_many(&names);
    let (repo, aur): (Vec<String>, Vec<String>) =
        names.iter().cloned().partition(|n| synced.contains_key(n));
    let mut ok = true;
    if !repo.is_empty() {
        ok &= repo_install_landed(&repo, false).0;
    }
    if !aur.is_empty() {
        scan_aur_pkgbuilds_or_abort(&aur);
        ok &= aur_install(
            &aur,
            false,
            cli.ask,
            false,
            cli.skippgp,
            cli.edit,
            cli.no_sandbox,
            cli.skip_srcinfo_regen,
            cli.unshare_net_build,
            false,
        );
    }
    if !ok {
        return false;
    }
    let pick = |want_aur: bool| -> Vec<String> {
        items
            .iter()
            .filter(|(n, w)| *w && aur.contains(n) == want_aur)
            .map(|(n, _)| n.clone())
            .collect()
    };
    let (w_repo, w_aur) = (pick(false), pick(true));
    mark_asexplicit(&w_repo);
    if let Err(e) = add_to_world_groups(&[(&w_repo[..], None), (&w_aur[..], Some("aur"))]) {
        eprintln!(">>> Warning: restored but world was not updated: {:#}", e);
    }
    true
}

fn run() -> anyhow::Result<()> {
    reset_sigpipe();

    // If invoked as "portageq" (symlink), act as the shim
    // args_os + lossy: args() panics on non-UTF-8 arguments, and argv[0]
    // is read unconditionally here (empty argv must not panic either).
    let argv: Vec<String> = std::env::args_os()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let invoked_as = argv.first().map_or("", |s| {
        std::path::Path::new(s)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
    });
    if invoked_as == "portageq" {
        portageq_shim(&argv);
        return Ok(());
    }

    // make.conf, before clap: EMERGE_DEFAULT_OPTS is spliced into argv
    // ahead of what was typed, so a typed flag always wins; conflicts
    // (--aur/--abs, --skippgp/--autopgp, ...) are rejected here - see
    // config::CONFLICTS.
    crate::candy::mark_start();
    let cfg = config::load();
    theme::init(&cfg.colors);
    // Portage: bare `emerge` (no flags, packages, sets) prints usage.
    // Decide from the real user argv so EMERGE_DEFAULT_OPTS does not hide help.
    if argv.len() <= 1 {
        print_help();
        return Ok(());
    }
    let effective_argv = config::build_argv(&argv, &cfg);
    let mut cli = Cli::parse_from(&effective_argv);
    // Read from deep inside the build path (packages::keyring_retry).
    packages::set_autokeyring(cli.autokeyring);
    if cli.nodeps && cli.onlydeps {
        eprintln!(">>> Error: -O/--nodeps and -o/--onlydeps exclude each other.");
        std::process::exit(1);
    }
    // -o installs only dependencies: nothing becomes explicit or lands in
    // world, which is exactly what -1 does.
    if cli.onlydeps {
        cli.oneshot = true;
    }
    enforce_action_priority(&cli, &effective_argv);
    note_dummy_flags(&argv);

    // Everything read from deep inside the build path lands here once.
    // --color=y|n|auto: `auto` leaves `colored` to its own tty/NO_COLOR check.
    if let Some(c) = cli.color.as_deref() {
        match config::parse_yes_no(c) {
            Some(on) => colored::control::set_override(on),
            None if c.eq_ignore_ascii_case("auto") => {}
            None => eprintln!(">>> Warning: --color={}: expected y, n or auto", c),
        }
    }
    // Live build output: --debug, AE_DEBUG=1, or Gentoo's --quiet-build=n.
    // --quiet-build=y (or omitted) keeps the default quiet path.
    let quiet_build_off = matches!(
        cli.quiet_build.as_deref().map(|s| s.trim()),
        Some("n" | "N" | "false" | "False" | "0" | "no" | "No")
    );
    let debug_on = cli.debug
        || quiet_build_off
        || std::env::var_os("AE_DEBUG")
            .map(|v| v != "0" && !v.is_empty())
            .unwrap_or(false);
    // `--log PATH` picks the file. Without it, debug mode logs to a file of
    // its own (see `sysinfo::default_log_path`); `--log /dev/null` turns
    // that off.
    let auto_log = if cli.log_path.is_none() && debug_on {
        sysinfo::default_log_path()
    } else {
        None
    };
    let log_target: Option<std::path::PathBuf> = cli
        .log_path
        .as_ref()
        .map(std::path::PathBuf::from)
        .or(auto_log.clone());
    if let Some(path) = log_target.as_ref() {
        let cmd_line = effective_argv
            .iter()
            .map(|s| {
                if s.contains(char::is_whitespace) {
                    format!("\"{}\"", s)
                } else {
                    s.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        logbook::session_open(path, &cmd_line);
        if auto_log.is_some() {
            eprintln!("{} debug log: {}", ">>>".t_cyan().bold(), path.display());
        }
    }
    // --jobs (official repos) and --jobsa (AUR/ABS) both default to 1.
    let jobsr = cli.jobs.unwrap_or(1).max(1);
    let jobsa = cli.jobsa.unwrap_or(1).max(1);
    runtime::init(runtime::Runtime {
        config: cfg,
        exclude: collect_excludes(&cli.exclude),
        keep_going: cli.keep_going,
        debug: debug_on,
        noreplace: cli.noreplace,
        aeforce: cli.aeforce,
        noaefile: cli.noaefile,
        with_optdeps: cli.with_optdeps,
        nospinner: cli.nospinner,
        load_average: cli.load_average.filter(|v| v.is_finite() && *v > 0.0),
        jobsr,
        jobsa,
        sync_explicit: cli.sync_explicit,
        buildpkgonly: cli.buildpkgonly,
        fetch_all: cli.fetchonly,
        nodeps: cli.nodeps,
        onlydeps: cli.onlydeps,
        outdistfiles: cli
            .outdistfiles
            .as_ref()
            .map(|s| std::path::PathBuf::from(s.trim_end_matches('/'))),
    });

    // `--log`: machine and run facts under the command line.
    sysinfo::mark_start();
    if logbook::session_active() {
        logbook::session_write_output(&sysinfo::report());
    }

    if cli.moo {
        candy::moo();
        return Ok(());
    }

    // No db/world needed -- just prints a script. Handled
    // before check_binaries() so it works in a clean chroot too.
    if let Some(prefix) = cli.complete_pkgs {
        for name in alpm_db::complete_pkg_names(&prefix, 200) {
            println!("{name}");
        }
        return Ok(());
    }
    if let Some(shell) = cli.gen_completions {
        let mut cmd = <Cli as clap::CommandFactory>::command();
        clap_complete::generate(shell, &mut cmd, "emerge", &mut io::stdout());
        print_completion_glue(shell);
        return Ok(());
    }

    // Man page generation: same idea as --gen-completions, but for
    // emerge(1) - rendered straight from the Cli definition via
    // clap_mangen, so it can't drift out of sync with --help.
    if cli.gen_manpage {
        let cmd = <Cli as clap::CommandFactory>::command();
        let man = clap_mangen::Man::new(cmd);
        let mut buffer: Vec<u8> = Vec::new();
        man.render(&mut buffer)?;
        io::stdout().write_all(&buffer)?;
        return Ok(());
    }

    if cli.help {
        print_help();
        return Ok(());
    }

    if cli.version {
        println!("aura-emerge {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    if cli.info {
        print_system_info();
        return Ok(());
    }

    if !cli.pkginfo.is_empty() {
        packages::print_pkginfo(&cli.pkginfo, cli.verbose);
        return Ok(());
    }

    // --news [N|all]: no aura/sudo needed (read state lives under ~/.cache, not
    // /etc/emerge), so this runs before check_binaries().
    if let Some(arg) = cli.news.as_deref() {
        news::run_news(arg);
        return Ok(());
    }

    // --aelist / --aeclean: files AE Force left next to package files.
    if cli.aelist {
        aefiles::list();
        return Ok(());
    }
    if let Some(kind) = cli.aeclean.as_deref() {
        if !aefiles::clean(kind) {
            std::process::exit(1);
        }
        return Ok(());
    }

    // --list-profiles / --set-profile: no package db (symlink under /etc/portage).
    if cli.list_profiles {
        crate::profile::print_list();
        return Ok(());
    }
    if let Some(spec) = &cli.set_profile {
        match crate::init::set_profile(spec, cli.pretend) {
            Ok(()) => return Ok(()),
            Err(e) => {
                eprintln!("{} {}", ">>> Error:".t_red().bold(), e);
                std::process::exit(1);
            }
        }
    }

    // --list-sets: no package db needed - just enumerates what's on disk.
    // Also what shell completion shells out to for '@' completion.
    if cli.list_sets {
        println!("@world");
        println!("@preserved-rebuild");
        println!("@system");
        for name in list_custom_sets() {
            println!("@{}", name);
        }
        return Ok(());
    }

    // --clean-source-cache: same idea, no sudo needed - just
    // removes a directory under $HOME.
    if cli.clean_source_cache {
        match source_cache_dir() {
            Some(dir) if dir.exists() => {
                if std::fs::remove_dir_all(&dir).is_ok() {
                    println!(
                        "{} removed source cache at {}",
                        ">>>".t_green().bold(),
                        dir.display()
                    );
                } else {
                    eprintln!(
                        "{} could not remove {}",
                        ">>> Error:".t_red().bold(),
                        dir.display()
                    );
                    std::process::exit(1);
                }
            }
            Some(dir) => println!(
                "{} no source cache to remove ({} doesn't exist).",
                ">>>".t_green().bold(),
                dir.display()
            ),
            None => {
                eprintln!("{} could not determine $HOME", ">>> Error:".t_red().bold());
                std::process::exit(1);
            }
        }
        return Ok(());
    }

    check_binaries();

    // --check-devel: report-only, no sudo needed (no install/-S/
    // -U happens here) - runs before --sudoloop for that reason.
    if cli.check_devel {
        check_devel_all();
        return Ok(());
    }

    if cli.sudoloop && !start_sudoloop() {
        eprintln!(">>> Warning: sudo -v failed; continuing without --sudoloop.");
    }

    // --usepkgbuild <PATH>: a standalone action, same spirit as --news/
    // --list-sets above but *after* check_binaries()/--sudoloop since it
    // ends in `-U` through the root helper (libalpm). Doesn't mix with named
    // packages/@sets or --aur/--abs (those name something to *resolve*
    // elsewhere; this already points straight at a checkout on disk).
    if let Some(path_str) = &cli.usepkgbuild {
        if !cli.packages.is_empty() {
            eprintln!(">>> Error: --usepkgbuild does not take package names or @sets.");
            std::process::exit(1);
        }
        if cli.aur || cli.abs {
            eprintln!(">>> Error: --usepkgbuild is not compatible with --aur/--abs.");
            std::process::exit(1);
        }
        // Absolute, no trailing slash: bwrap binds this path, and a
        // relative one ("pkg/") becomes a bogus mount point under the
        // read-only root ("Can't create file pkg/: Read-only file system").
        let path = match std::fs::canonicalize(path_str.trim_end_matches('/')) {
            Ok(p) => p,
            Err(e) => {
                eprintln!(">>> Error: cannot open {}: {}", path_str, e);
                std::process::exit(1);
            }
        };

        // --scan: report-only, no build. Checked first since it's a
        // strict subset of the normal --usepkgbuild flow below (both
        // start with the same scanner).
        if cli.scan {
            return if crate::security::scan_report_local(
                path.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(path_str),
                &path,
            ) {
                Ok(())
            } else {
                std::process::exit(1)
            };
        }

        if cli.pretend {
            println!(
                "{} Would scan and build {} (--pretend: not building).",
                ">>>".t_green().bold(),
                path.display()
            );
            return Ok(());
        }
        return match pkgbuild_local_install(
            &path,
            cli.ask,
            cli.oneshot,
            cli.skippgp,
            cli.no_sandbox,
            cli.skip_srcinfo_regen,
            cli.unshare_net_build,
            cli.pkgbuild_view,
        ) {
            Some(names) => {
                if cli.buildpkgonly {
                    crate::progress::status_break();
                    println!(
                        "{} Built (not installed): {}",
                        ">>>".t_green().bold(),
                        names.join(", ")
                    );
                    return Ok(());
                }
                if !cli.oneshot {
                    mark_asexplicit(&names);
                    // "local/" - local PKGBUILD origin (not ae-local storage).
                    if let Err(e) = add_to_world_set(&names, Some("local")) {
                        eprintln!(
                            ">>> Warning: package(s) installed but world was not updated: {:#}",
                            e
                        );
                    }
                }
                crate::progress::status_break();
                println!("{} Installed: {}", ">>>".t_green().bold(), names.join(", "));
                Ok(())
            }
            None => std::process::exit(1),
        };
    }

    // --usepkg FILE...: same family as --usepkgbuild, but
    // pointed at already-built package archives (makepkg output, or files
    // provided by a repository mirror) instead of a PKGBUILD checkout.
    // Same trust model as a finished build: the archive content ends up
    // installed as root, so pin -> audit -> helper -U is not optional.
    if !cli.usepkg.is_empty() {
        if !cli.packages.is_empty() {
            eprintln!(">>> Error: --usepkg does not take package names or @sets.");
            std::process::exit(1);
        }
        if cli.aur || cli.abs {
            eprintln!(">>> Error: --usepkg is not compatible with --aur/--abs.");
            std::process::exit(1);
        }
        if cli.onlydeps {
            eprintln!(">>> Error: -o/--onlydeps does not apply to --usepkg.");
            std::process::exit(1);
        }
        if cli.scan {
            eprintln!(
                ">>> Error: --scan has no PKGBUILD to scan in a package archive; use --usepkgbuild <PATH> --scan for source."
            );
            std::process::exit(1);
        }
        // Resolve to absolute paths up front: a missing file is an error
        // for the whole run (a typo must not turn into a half-install).
        // A directory stands for every package archive in it, so a tree
        // fetched with `-f --outdistfiles DIR` goes in as one transaction.
        let mut files: Vec<String> = Vec::with_capacity(cli.usepkg.len());
        for f in &cli.usepkg {
            let p = std::path::Path::new(f.trim_end_matches('/'));
            let canon = match p.canonicalize() {
                Ok(c) => c,
                Err(e) => {
                    eprintln!(">>> Error: cannot open {}: {}", f, e);
                    std::process::exit(1);
                }
            };
            if canon.is_dir() {
                if cli.nodeps {
                    eprintln!(
                        ">>> Error: -O/--nodeps installs a single archive file, not a directory ({}).",
                        canon.display()
                    );
                    std::process::exit(1);
                }
                let rd = match std::fs::read_dir(&canon) {
                    Ok(rd) => rd,
                    Err(e) => {
                        eprintln!(">>> Error: cannot read {}: {}", canon.display(), e);
                        std::process::exit(1);
                    }
                };
                let mut found: Vec<String> = rd
                    .filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| {
                        p.is_file()
                            && p.file_name()
                                .and_then(|n| n.to_str())
                                .is_some_and(|n| n.contains(".pkg.tar.") && !n.ends_with(".sig"))
                    })
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect();
                found.sort();
                if found.is_empty() {
                    eprintln!(">>> Error: no *.pkg.tar.* archives in {}.", canon.display());
                    std::process::exit(1);
                }
                files.extend(found);
                continue;
            }
            if !canon.is_file() {
                eprintln!(">>> Error: {} is not a regular file.", canon.display());
                std::process::exit(1);
            }
            files.push(canon.to_string_lossy().into_owned());
        }
        if cli.nodeps && files.len() != 1 {
            eprintln!(">>> Error: -O/--nodeps with --usepkg takes exactly one archive file.");
            std::process::exit(1);
        }

        if cli.pretend {
            println!(
                "{} Would audit and install {} (--pretend: not installing).",
                ">>>".t_green().bold(),
                files.join(", ")
            );
            return Ok(());
        }
        return match install_pkgarchives(&files, cli.ask, cli.oneshot, cli.nodeps) {
            Some(names) => {
                if !cli.oneshot && !names.is_empty() {
                    mark_asexplicit(&names);
                    // Same "local/" origin as --usepkgbuild. With
                    // FEATURES=localrepo the db lookup says `local` too;
                    // without it the lookup is empty and the forced prefix
                    // keeps the entry `local/<name>`.
                    if let Err(e) = add_to_world_set(&names, Some("local")) {
                        eprintln!(
                            ">>> Warning: package(s) installed but world was not updated: {:#}",
                            e
                        );
                    }
                }
                crate::progress::status_break();
                println!("{} Installed: {}", ">>>".t_green().bold(), names.join(", "));
                Ok(())
            }
            None => std::process::exit(1),
        };
    }

    // --aur/--abs/--repos and the other mutually exclusive pairs are
    // rejected up in config::build_argv, before clap ever runs, so the
    // same table covers flags typed here and flags coming from
    // EMERGE_DEFAULT_OPTS. Note what is deliberately *not* in that table:
    // --abs with --repos. ABS builds an official-repo package from
    // its own source, so "never the AUR" and "build it from source" are
    // two answers to two different questions and agree with each other.
    //
    // --abs with a search is likewise not an error. ABS has no index of
    // its own, so the catalog is the Arch repos in the sync dbs
    // (core/extra/multilib) - see alpm_db::search_abs.
    let repos_only_search = cli.repos || cli.abs;

    // Detect @world / world in package list
    let has_world = cli.packages.iter().any(|p| p == "@world");

    // Detect @preserved-rebuild set (Gentoo-flavored trigger for a
    // dependency-completeness check - see preserved_rebuild()).
    let has_preserved_rebuild = cli.packages.iter().any(|p| p == "@preserved-rebuild");

    // @system — profile packages with `*` (bootstrap set).
    let has_system = cli.packages.iter().any(|p| p == "@system");
    let mut system_pkgs: Vec<String> = Vec::new();
    if has_system {
        system_pkgs = crate::profile::system_names().into_iter().collect();
        system_pkgs.sort();
        if system_pkgs.is_empty() {
            eprintln!(
                "{} @system is empty (no profile or no `*pkg` lines in profile packages)",
                ">>> Warning:".t_yellow().bold()
            );
        } else {
            println!(
                "{} @system: {} package(s) from profile",
                ">>>".t_green().bold(),
                system_pkgs.len()
            );
        }
    }

    // Any other "@name" token is a custom set - resolve it against
    // /etc/portage/sets/<name>[.set] (one package atom per line, '#'
    // comments allowed) and fold its contents into the package list, same
    // as if the user had typed every package in the file by hand.
    let mut custom_set_pkgs: Vec<String> = Vec::new();
    let mut custom_set_names: Vec<String> = Vec::new();
    for tok in &cli.packages {
        if let Some(name) = tok.strip_prefix('@') {
            if name == "world" || name == "preserved-rebuild" || name == "system" {
                continue;
            }
            if !valid_set_name(name) {
                eprintln!(">>> Error: invalid set name: @{}", name);
                std::process::exit(1);
            }
            match read_custom_set(name) {
                Ok(pkgs) => {
                    if pkgs.is_empty() {
                        eprintln!(
                            ">>> Warning: set @{} is empty ({}/{}[.set])",
                            name, SETS_DIR, name
                        );
                    }
                    custom_set_names.push(name.to_string());
                    custom_set_pkgs.extend(pkgs);
                }
                Err(e) => {
                    eprintln!(">>> Error: {:#}", e);
                    std::process::exit(1);
                }
            }
        }
    }

    // Build validated package list (excluding world/preserved-rebuild/custom-set tokens)
    let mut target_pkgs: Vec<String> = validate_packages(
        &cli.packages
            .iter()
            .filter(|p| *p != "@world" && *p != "@preserved-rebuild" && !p.starts_with('@'))
            .cloned()
            .collect::<Vec<_>>(),
    );
    let from_custom_set = !custom_set_pkgs.is_empty();
    let set_members: HashSet<String> = custom_set_pkgs.iter().cloned().collect();
    target_pkgs.extend(custom_set_pkgs);
    target_pkgs.extend(system_pkgs);

    // --batchinstall <FILE>: fold in a one-off package list from an
    // arbitrary path, same format/validation as a custom set (see
    // world_set::read_batch_file). Folded in here, before any action
    // branches below, so it behaves exactly like packages typed by hand.
    if let Some(path) = &cli.batchinstall {
        match read_batch_file(path) {
            Ok(pkgs) => {
                if pkgs.is_empty() {
                    eprintln!(
                        ">>> Warning: batch file is empty (no valid entries): {}",
                        path
                    );
                }
                target_pkgs.extend(pkgs);
            }
            Err(e) => {
                eprintln!(">>> Error: {:#}", e);
                std::process::exit(1);
            }
        }
    }

    // --exclude / mask, applied once here before any action branch.
    // --exclude means "not this run" (dropped quietly); a masked
    // package requested by name is an error, not a filter.
    if !target_pkgs.is_empty() {
        let requested = target_pkgs.len();
        let (kept, dropped) = runtime::split_excluded(&target_pkgs);
        runtime::report_excluded(&dropped);
        target_pkgs = kept;
        if target_pkgs.is_empty() && requested > 0 && !has_world {
            println!(
                "{} Every requested package was excluded - nothing to do.",
                ">>>".t_green().bold()
            );
            return Ok(());
        }
        // A mask says "never install this", not "never mention it":
        // searching, scanning, unmerging and deselecting only read or
        // remove what's already there, so they pass straight through.
        // (A masked package is exactly the one you may need to -C.)
        // --select of installed packages only records them in world.
        let select_installed = cli.select
            && target_pkgs
                .iter()
                .all(|p| crate::alpm_db::is_installed(p.split('/').next_back().unwrap_or(p)));
        let never_installs = cli.search
            || cli.searchdesc
            || cli.scan
            || cli.unmerge
            || cli.deselect
            || cli.check_world
            || select_installed;
        if !never_installs && !mask::allow_explicit_atoms(&target_pkgs) {
            std::process::exit(1);
        }
    }

    // --revdep-rebuild: whole-system check, no package names, standalone
    // like @preserved-rebuild.
    if cli.revdep_rebuild {
        if !target_pkgs.is_empty() {
            eprintln!(">>> Error: --revdep-rebuild does not take package names or @sets.");
            std::process::exit(1);
        }
        let ok = revdep::revdep_rebuild(
            cli.pretend,
            cli.ask,
            cli.skippgp,
            cli.no_sandbox,
            cli.skip_srcinfo_regen,
            cli.unshare_net_build,
        );
        if !ok {
            std::process::exit(1);
        }
        return Ok(());
    }

    // --scan: report-only PKGBUILD/.install audit, no build, no install.
    // AUR-only for now (fetched via cgit, same source scan_aur_pkgbuilds_or_abort
    // uses before ever cloning anything) - --abs isn't wired up yet since
    // that needs a throwaway `pkgctl repo clone` with no reusable helper
    // to call standalone today (see aura-emerge-tasks.md).
    if cli.scan {
        if cli.abs {
            eprintln!(
                ">>> Error: --scan doesn't support --abs yet; drop --abs or use --pkgbuild-view during a normal --abs install instead."
            );
            std::process::exit(1);
        }
        if target_pkgs.is_empty() {
            eprintln!(
                ">>> Error: --scan needs at least one package name (or use --usepkgbuild <PATH> --scan for a local checkout)."
            );
            std::process::exit(1);
        }
        let mut all_clean = true;
        for pkg in &target_pkgs {
            if !crate::security::scan_report_aur(pkg) {
                all_clean = false;
            }
            println!();
        }
        if !all_clean {
            std::process::exit(1);
        }
        return Ok(());
    }

    // -s doesn't apply to these action sets
    if (cli.search || cli.searchdesc) && (has_world || has_preserved_rebuild) {
        eprintln!(">>> Error: @world / @preserved-rebuild can't be searched.");
        std::process::exit(1);
    }

    // 0. @preserved-rebuild: a standalone action, checked before search/
    //    install so `emerge @preserved-rebuild` (with no other packages)
    //    just runs the check-and-offer-to-fix flow.
    if has_preserved_rebuild {
        preserved_rebuild(cli.pretend, cli.ask);
        return Ok(());
    }

    // 1. Search (including --searchdesc)
    if cli.search || cli.searchdesc {
        if target_pkgs.is_empty() {
            eprintln!(">>> Error: Specify search term.");
            std::process::exit(1);
        }

        // Prefix routing for search terms:
        //   aur/nano              → AUR only, term "nano"
        //   abs/nano              → ABS catalog (core/extra/multilib)
        //   cachyos-core-v3/nano  → ONLY that repo, term "nano" (the rest
        //                           is cut off, Portage-style repo pin)
        //   nano                  → repos then AUR (unless --aur/--abs/--repos)
        //
        // For multi-atom / @set search, prefixes are per-package: a single
        // `blackarch/foo` entry must not force --repos on the whole set
        // (that used to make AUR-only set members print "not found").
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum SearchSrc {
            Any,
            AurOnly,
            ReposOnly,
        }
        struct SearchAtom {
            bare: String,
            src: SearchSrc,
        }
        let mut atoms: Vec<SearchAtom> = Vec::with_capacity(target_pkgs.len());
        let mut force_aur = cli.aur;
        let mut force_repos = cli.abs || cli.repos;
        let mut force_abs = cli.abs;
        let mut preferred_repo: Option<String> = None;
        for p in &target_pkgs {
            if let Some(rest) = p.strip_prefix("aur/") {
                // Per-atom for multi; global only matters for single-term path.
                force_aur = true;
                atoms.push(SearchAtom {
                    bare: rest.to_string(),
                    src: SearchSrc::AurOnly,
                });
                continue;
            }
            if let Some(rest) = p.strip_prefix("abs/") {
                force_repos = true;
                force_abs = true;
                atoms.push(SearchAtom {
                    bare: rest.to_string(),
                    src: SearchSrc::ReposOnly,
                });
                continue;
            }
            if let Some((repo, name)) = p.split_once('/')
                && !repo.is_empty()
                && !name.is_empty()
                && repo
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                // Keep preferred_repo for single-term ranking; do NOT
                // flip global force_repos for multi_exact (see above).
                preferred_repo = Some(repo.to_string());
                force_repos = true;
                atoms.push(SearchAtom {
                    bare: name.to_string(),
                    src: SearchSrc::ReposOnly,
                });
                continue;
            }
            atoms.push(SearchAtom {
                bare: p.clone(),
                src: SearchSrc::Any,
            });
        }
        let search_pkgs: Vec<String> = atoms.iter().map(|a| a.bare.clone()).collect();
        let term = search_pkgs.join(" ");
        let target_pkgs = search_pkgs;
        let skip_aur = force_repos || repos_only_search;
        let only_aur = force_aur && !force_repos;

        // @set / multi-atom: exact resolve each name (not one fuzzy join).
        // emerge -s @fonts →
        //   noto-fonts ... extra
        //   ttf-comic-sans ... aur
        //   missing-pkg ... not found
        let from_set = from_custom_set;
        let multi_exact = target_pkgs.len() > 1 || from_set;
        if multi_exact && !cli.searchdesc {
            // Global CLI --repos/--abs still skips AUR; a single repo/
            // prefix inside a set does not.
            let global_skip_aur = repos_only_search;
            let global_only_aur = cli.aur && !repos_only_search;

            let bare_names: Vec<String> = atoms.iter().map(|a| a.bare.clone()).collect();
            let sync_map = alpm_db::find_sync_many(&bare_names);

            // AUR batch: every atom that may need AUR and is not in sync.
            let missing_for_aur: Vec<String> = atoms
                .iter()
                .filter(|a| {
                    if global_skip_aur {
                        return false;
                    }
                    if global_only_aur {
                        return true;
                    }
                    match a.src {
                        SearchSrc::ReposOnly => false,
                        SearchSrc::AurOnly => true,
                        SearchSrc::Any => !sync_map.contains_key(&a.bare),
                    }
                })
                .map(|a| a.bare.clone())
                .collect();
            let aur_map: HashMap<String, aur::AurPkgInfo> = if missing_for_aur.is_empty() {
                HashMap::new()
            } else {
                aur::rpc_info(&missing_for_aur)
                    .into_iter()
                    .map(|p| (p.name.clone(), p))
                    .collect()
            };
            let width = atoms.iter().map(|a| a.bare.len()).max().unwrap_or(8).max(8);

            for a in &atoms {
                let bare = &a.bare;
                let want_aur_only = global_only_aur || a.src == SearchSrc::AurOnly;
                let skip_aur_here = global_skip_aur || a.src == SearchSrc::ReposOnly;

                if want_aur_only {
                    if let Some(p) = aur_map.get(bare) {
                        println!(
                            "{:<width$}  {}  {}",
                            bare,
                            "aur".t_cyan(),
                            p.version.dimmed(),
                            width = width
                        );
                    } else {
                        println!(
                            "{:<width$}  {}",
                            bare,
                            "not found".t_red().bold(),
                            width = width
                        );
                    }
                    continue;
                }

                if let Some(p) = sync_map.get(bare) {
                    // sync_map keeps one row per name, so an atom's repo pin
                    // does not change which repo is shown here.
                    let repo_label = p.repo.as_str();
                    println!(
                        "{:<width$}  {}  {}",
                        bare,
                        repo_label.t_green(),
                        p.version.dimmed(),
                        width = width
                    );
                } else if !skip_aur_here {
                    if let Some(p) = aur_map.get(bare) {
                        println!(
                            "{:<width$}  {}  {}",
                            bare,
                            "aur".t_cyan(),
                            p.version.dimmed(),
                            width = width
                        );
                    } else {
                        println!(
                            "{:<width$}  {}",
                            bare,
                            "not found".t_red().bold(),
                            width = width
                        );
                    }
                } else {
                    println!(
                        "{:<width$}  {}",
                        bare,
                        "not found".t_red().bold(),
                        width = width
                    );
                }
            }
            return Ok(());
        }

        // Rank: exact name match first, then preferred repo, then the rest.
        let rank_sync = |pkgs: &mut Vec<crate::alpm_db::AlpmPkg>| {
            pkgs.sort_by(|a, b| {
                let ae = a.name.eq_ignore_ascii_case(&term);
                let be = b.name.eq_ignore_ascii_case(&term);
                match (ae, be) {
                    (true, false) => std::cmp::Ordering::Less,
                    (false, true) => std::cmp::Ordering::Greater,
                    _ => {
                        if let Some(ref pref) = preferred_repo {
                            let ar = a.repo == *pref;
                            let br = b.repo == *pref;
                            match (ar, br) {
                                (true, false) => std::cmp::Ordering::Less,
                                (false, true) => std::cmp::Ordering::Greater,
                                _ => a.name.cmp(&b.name),
                            }
                        } else {
                            a.name.cmp(&b.name)
                        }
                    }
                }
            });
        };

        let verbose = cli.verbose;
        let mut found_n = 0usize;

        println!("[ Results for search key : {} ]", term);
        println!("Searching...");
        println!();

        // Separate ABS source in a general search (shown wherever AUR is).
        let abs_section = |term: &str, found_n: &mut usize| {
            let mut abs = crate::alpm_db::search_abs(term);
            rank_sync(&mut abs);
            *found_n += abs.len();
            print_abs_search_results(&abs, verbose);
        };

        // Search RPC omits URL/License; merge with info for -sv.
        let enrich_aur = |list: Vec<aur::AurPkgInfo>| -> Vec<aur::AurPkgInfo> {
            if !verbose || list.is_empty() {
                return list;
            }
            let names: Vec<String> = list.iter().map(|p| p.name.clone()).collect();
            let info = aur::rpc_info(&names);
            if info.is_empty() {
                return list;
            }
            let map: HashMap<String, aur::AurPkgInfo> =
                info.into_iter().map(|p| (p.name.clone(), p)).collect();
            list.into_iter()
                .map(|mut p| {
                    if let Some(i) = map.get(&p.name) {
                        if p.url.is_empty() {
                            p.url = i.url.clone();
                        }
                        if p.license.is_empty() {
                            p.license = i.license.clone();
                        }
                        if p.maintainer.is_none() {
                            p.maintainer = i.maintainer.clone();
                        }
                        if p.depends.is_empty() {
                            p.depends = i.depends.clone();
                        }
                        if p.makedepends.is_empty() {
                            p.makedepends = i.makedepends.clone();
                        }
                        if p.provides.is_empty() {
                            p.provides = i.provides.clone();
                        }
                        if p.conflicts.is_empty() {
                            p.conflicts = i.conflicts.clone();
                        }
                        if p.last_modified == 0 {
                            p.last_modified = i.last_modified;
                        }
                    }
                    p
                })
                .collect()
        };

        if force_abs {
            let mut abs = crate::alpm_db::search_abs(&term);
            rank_sync(&mut abs);
            found_n += abs.len();
            print_abs_search_results(&abs, verbose);
            println!("[ Applications found : {} ]", found_n);
            return Ok(());
        }

        if cli.searchdesc {
            if !only_aur {
                // A repo pin also needs every repo's rows so the filter
                // below cannot be fooled by the one-row-per-name dedup.
                let mut sync = crate::alpm_db::search_sync(
                    &term,
                    true,
                    cli.search_all || preferred_repo.is_some(),
                );
                rank_sync(&mut sync);
                if let Some(pref) = &preferred_repo {
                    sync.retain(|p| &p.repo == pref);
                }
                found_n += sync.len();
                print_sync_search_results(&sync, verbose);
            }
            if !skip_aur {
                abs_section(&term, &mut found_n);
                let aur = enrich_aur(aur::rpc_search(&term, true));
                found_n += aur.len();
                print_aur_search_results(&aur, verbose);
            }
            println!("[ Applications found : {} ]", found_n);
            return Ok(());
        }

        if only_aur {
            if verbose {
                let info = aur::rpc_info(&target_pkgs);
                if !info.is_empty() {
                    found_n += info.len();
                    print_aur_info_results(&info);
                } else {
                    let aur = enrich_aur(aur::rpc_search(&term, false));
                    found_n += aur.len();
                    print_aur_search_results(&aur, true);
                }
            } else {
                let aur = aur::rpc_search(&term, false);
                found_n += aur.len();
                print_aur_search_results(&aur, false);
            }
        } else {
            // Sync (alpm) + AUR (HTTP) in parallel; ABS derived from a full sync scan.
            let term_c = term.clone();
            let do_aur = !skip_aur;
            let by_desc = false;
            // With a repo pin, keep every repo's row so the pin filter
            // below sees the pinned repo even when another repo won the
            // one-row-per-name dedup.
            let search_all = cli.search_all || preferred_repo.is_some();
            let aur_handle =
                do_aur.then(|| std::thread::spawn(move || aur::rpc_search(&term_c, by_desc)));

            let mut sync = crate::alpm_db::search_sync(&term, false, search_all);
            rank_sync(&mut sync);
            if verbose && sync.is_empty() {
                for name in &target_pkgs {
                    if let Some(p) = crate::alpm_db::find_sync(name) {
                        sync.push(p);
                    }
                }
            }
            // `repo/name` cuts off the rest: only hits from that repo stay.
            if let Some(pref) = &preferred_repo {
                sync.retain(|p| &p.repo == pref);
            }
            found_n += sync.len();
            print_sync_search_results(&sync, verbose);

            if do_aur {
                abs_section(&term, &mut found_n);
                let aur_raw = aur_handle.and_then(|h| h.join().ok()).unwrap_or_default();
                let aur = if verbose {
                    enrich_aur(aur_raw)
                } else {
                    aur_raw
                };
                found_n += aur.len();
                print_aur_search_results(&aur, verbose);
            }
        }
        println!("[ Applications found : {} ]", found_n);
        return Ok(());
    }

    // 2. Sync - sync DB, then continue to install if packages given
    if cli.sync || cli.refresh {
        // --sync = -Sy, --refresh = -Syy (via helper, quiet).
        if !sync_dbs(cli.refresh) {
            std::process::exit(1);
        }
        if target_pkgs.is_empty() && !has_world {
            return Ok(());
        }
        // fall through to update or install
    }

    // --regen: regenerate package metadata cache
    if cli.regen {
        println!(
            "{} Regenerating package metadata cache...",
            ">>>".t_green().bold()
        );
        run_cmd(SUDO_BIN, &[PACMAN_BIN, "-Fy"], &[]);
        return Ok(());
    }

    // --regen-world: re-resolve repo prefixes for all entries in world
    if cli.regen_world {
        regen_world_set()?;
        return Ok(());
    }

    // --regen-sets @<name>: same idea as --regen-world, but for one custom
    // set under /etc/portage/sets/<name>[.set]. Accepts either "@name" or
    // bare "name".
    if let Some(set_arg) = &cli.regen_sets {
        let name = set_arg.strip_prefix('@').unwrap_or(set_arg);
        if !valid_set_name(name) {
            eprintln!(">>> Error: invalid set name: @{}", name);
            std::process::exit(1);
        }
        regen_set(name, cli.regen_sort)?;
        return Ok(());
    }

    // --sync-explicit alone: demote explicit packages outside world/profile.
    // With an install/upgrade it runs from main() once that succeeded.
    if cli.sync_explicit && cli.packages.is_empty() && active_actions(&cli).is_empty() {
        if !world_set::sync_explicit(cli.pretend, cli.ask, false) {
            std::process::exit(1);
        }
        return Ok(());
    }

    // --check-world: world entries missing or not explicit (asdeps).
    if cli.check_world {
        if !is_safe_path(WORLD_SET_FILE) {
            eprintln!(
                ">>> Warning: {} is a symlink - refusing to read",
                WORLD_SET_FILE
            );
            std::process::exit(1);
        }
        let world_lines: Vec<String> = match fs::File::open(WORLD_SET_FILE) {
            Ok(file) => io::BufReader::new(file)
                .lines()
                .map_while(Result::ok)
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .collect(),
            Err(_) => {
                eprintln!(">>> Error: cannot open world");
                std::process::exit(1);
            }
        };
        let explicit = crate::alpm_db::explicit_set();
        let mut missing = Vec::new();
        let mut asdeps = Vec::new();
        for entry in &world_lines {
            let bare = entry.split('/').next_back().unwrap_or(entry);
            if !crate::alpm_db::is_installed(bare) {
                missing.push(entry.clone());
            } else if !explicit.contains(bare) {
                asdeps.push(entry.clone());
            }
        }
        println!("{} World audit", ">>>".t_green().bold());
        println!("    entries: {}", world_lines.len());
        println!("    not installed: {}", missing.len());
        println!("    installed asdeps (not explicit): {}", asdeps.len());
        if !missing.is_empty() {
            println!();
            println!("{} not installed:", " *".t_yellow().bold());
            for e in &missing {
                println!("    {}", e);
            }
        }
        if !asdeps.is_empty() {
            println!();
            println!(
                "{} in world but install reason is dependency:",
                " *".t_yellow().bold()
            );
            for e in &asdeps {
                println!("    {}", e);
            }
        }
        if missing.is_empty() && asdeps.is_empty() {
            println!(">>> All world entries are installed and explicit.");
        }
        return Ok(());
    }

    // --regen-world-from-explicit: seed world from every currently
    // explicitly-installed package (-Qeq). Meant as a one-time
    // migration step on a system that predates world tracking - run
    // it once, and `-c`'s world protection (below) and `--prune`
    // start seeing the whole system instead of just what was installed
    // through `emerge` since world existed.
    // -p lists what would be added, -a asks first (see world_set).
    if cli.regen_world_from_explicit {
        world_set::regen_world_from_explicit(cli.pretend, cli.ask)?;
        return Ok(());
    }

    // --localrepo-clean: drop ae-* packages that are no longer installed
    if cli.localrepo_clean {
        if !packages::localrepo_clean(cli.pretend, cli.ask) {
            std::process::exit(1);
        }
        return Ok(());
    }

    // --prune: remove installed packages not in world
    if cli.prune {
        println!(
            "{} Pruning packages not in world...",
            ">>>".t_green().bold()
        );
        if !is_safe_path(WORLD_SET_FILE) {
            eprintln!(
                ">>> Warning: {} is a symlink - refusing to read",
                WORLD_SET_FILE
            );
            std::process::exit(1);
        }
        let mut world_bare: HashSet<String> = match fs::File::open(WORLD_SET_FILE) {
            Ok(file) => io::BufReader::new(file)
                .lines()
                .map_while(Result::ok)
                .filter(|l| !l.trim().is_empty() && !l.trim().starts_with('#'))
                .filter(|l| !l.trim().starts_with('@'))
                .map(|l| l.trim().split('/').next_back().unwrap_or("").to_string())
                .collect(),
            Err(_) => {
                eprintln!(">>> Error: cannot open world");
                std::process::exit(1);
            }
        };
        world_bare.extend(world_set::world_set_member_bares());
        // An empty world would make every explicit package look
        // untracked. Never prune from that.
        if world_bare.is_empty() {
            eprintln!(
                "{} --prune: world is empty - refusing to remove every explicit package. \
                 Fill it first (emerge --regen-world-from-explicit).",
                ">>> Error:".t_red().bold()
            );
            std::process::exit(1);
        }
        let installed = crate::alpm_db::explicit_names();
        let to_remove: Vec<String> = installed
            .into_iter()
            .filter(|p| !world_bare.contains(p) && !crate::hold::is_protected(p))
            .collect();
        let (to_remove, excluded) = runtime::split_excluded(&to_remove);
        runtime::report_excluded(&excluded);
        if to_remove.is_empty() {
            println!(">>> Nothing to prune. All explicitly installed packages are in world.");
            return Ok(());
        }
        println!();
        for p in &to_remove {
            println!("[{}] {}", "unmerge".t_red().bold(), p);
        }
        println!();
        println!("Total: {} package(s) to prune", to_remove.len());
        println!();
        warn_profile_unmerge(&to_remove);
        if cli.pretend {
            return Ok(());
        }
        // Always asked, even without --ask; Enter and end of input mean No.
        if !confirm_destructive("prune") {
            return Ok(());
        }
        match rootops::remove(helper::validate::RemoveMode::Prune, &to_remove, &mut |ev| {
            progress::on_hook_event(ev)
        }) {
            Ok(()) => {
                logbook::log_unmerge(&to_remove);
                packages::localrepo_drop_after_unmerge(&to_remove);
            }
            Err(e) => eprintln!("{} {}", ">>> Error:".t_red().bold(), e),
        }
        return Ok(());
    }

    // --resume: re-run the last interrupted install/@world operation,
    // exactly as it was invoked (same flags, same packages). Falls back to
    // a plain full-system upgrade if nothing was saved (e.g. first run
    // after upgrading aura-emerge, or the last operation already finished).
    if cli.resume {
        println!(">>> Attempting to resume last interrupted transaction...");
        match load_resume_state() {
            Some(mut args) => {
                if cli.skipfirst {
                    // Package names can never start with '-' (validate_pkg
                    // rejects that), and "@world" is never a real package,
                    // so the first token matching neither is unambiguously
                    // the first package in the resumed list. Option *values*
                    // are neither either: an old-format saved state stores
                    // `--exclude <value>` as two lines, and dropping the
                    // value here used to leave a dangling --exclude that
                    // swallowed the next real token (@world or the first
                    // package).
                    let mut pos = None;
                    let mut skip_value = false;
                    for (i, a) in args.iter().enumerate() {
                        if skip_value {
                            skip_value = false;
                            continue;
                        }
                        if a == "--exclude" {
                            skip_value = true;
                            continue;
                        }
                        if !a.starts_with('-') && a != "@world" {
                            pos = Some(i);
                            break;
                        }
                    }
                    if let Some(pos) = pos {
                        println!(">>> Skipping first package in resume list: {}", args[pos]);
                        args.remove(pos);
                    }
                }
                if cli.pretend && !args.iter().any(|a| a == "--pretend" || a == "-p") {
                    args.push("--pretend".to_string());
                }
                if cli.ask && !args.iter().any(|a| a == "--ask" || a == "-a") {
                    args.push("--ask".to_string());
                }
                println!(
                    "{} emerge {}",
                    ">>> Resuming:".t_green().bold(),
                    args.join(" ")
                );

                let exe = std::env::current_exe()
                    .unwrap_or_else(|_| std::path::PathBuf::from("/usr/bin/emerge"));
                match Command::new(exe).args(&args).status() {
                    Ok(s) if s.success() => {}
                    Ok(_) => std::process::exit(1),
                    Err(e) => {
                        eprintln!(">>> Error: failed to re-invoke emerge for resume: {}", e);
                        std::process::exit(1);
                    }
                }
            }
            None => {
                println!(">>> No saved transaction to resume.");
                println!(">>> Falling back to a full system upgrade instead.");
                if !confirm_merge(cli.ask) {
                    return Ok(());
                }
                if !sync_dbs(false) {
                    std::process::exit(1);
                }
                if let Err(e) =
                    rootops::sysupgrade(&[], helper::validate::FileOpts::default(), &mut |_| {})
                {
                    eprintln!("{} {}", ">>> Error:".t_red().bold(), e);
                    std::process::exit(1);
                }
            }
        }
        return Ok(());
    }

    // --undo: reverse the last successful install or unmerge. Deliberately
    // narrow - see the flag's help text for exactly what is and isn't
    // covered.
    if cli.undo {
        match load_last_action() {
            Some((kind, _atoms)) if kind == "update" => {
                // Full-system upgrades aren't reversible package-by-package
                // (no record of prior versions), and this tool no longer
                // takes its own snapshot before an upgrade (see the update
                // branch below) - that used to be aura's own `-B`
                // state-save, backing `-Br` here. Neither exists anymore,
                // so there's genuinely nothing to restore to.
                eprintln!(
                    "{} Full-system-upgrade undo isn't available - this build no longer takes a \
                    pre-upgrade snapshot. Check `pacman -Qi <pkg>` / the pacman log \
                    (/var/log/pacman.log) and downgrade specific packages manually if needed \
                    (`pacman -U` against a cached .pkg.tar.* in /var/cache/pacman/pkg/).",
                    ">>> Error:".t_red().bold()
                );
                std::process::exit(1);
            }
            Some((kind, atoms)) if kind == "install" => {
                println!(
                    "{} Undoing last install - removing: {}",
                    ">>>".t_green().bold(),
                    atoms.join(", ")
                );
                let bare: Vec<String> = atoms
                    .iter()
                    .map(|a| a.split('/').next_back().unwrap_or(a).to_string())
                    .collect();
                if cli.pretend {
                    return Ok(());
                }
                if !confirm_undo() {
                    return Ok(());
                }
                let success =
                    match rootops::remove(helper::validate::RemoveMode::Plain, &bare, &mut |ev| {
                        progress::on_hook_event(ev)
                    }) {
                        Ok(()) => true,
                        Err(e) => {
                            eprintln!("{} {}", ">>> Error:".t_red().bold(), e);
                            false
                        }
                    };
                if success {
                    if let Err(e) = remove_from_world_set(&bare) {
                        eprintln!(
                            ">>> Warning: package(s) removed but world was not updated: {:#}",
                            e
                        );
                    }
                    // Bring back what the install removed as a conflict.
                    let conflicts = load_last_conflicts();
                    if !conflicts.is_empty() && !restore_conflicted(&cli, &conflicts) {
                        eprintln!(
                            ">>> Warning: conflict restore incomplete - saved state left in place."
                        );
                        std::process::exit(1);
                    }
                    clear_last_action();
                } else {
                    eprintln!(
                        ">>> Warning: undo did not fully succeed - saved state left in place."
                    );
                    std::process::exit(1);
                }
            }
            Some((kind, atoms)) if kind == "unmerge" => {
                println!(
                    "{} Undoing last unmerge - reinstalling: {}",
                    ">>>".t_green().bold(),
                    atoms.join(", ")
                );
                if cli.pretend {
                    return Ok(());
                }
                if !confirm_undo() {
                    return Ok(());
                }
                let mut all_ok = true;

                let official: Vec<String> = atoms
                    .iter()
                    .filter(|a| {
                        !a.starts_with("aur/") && !a.starts_with("abs/") && !a.starts_with("Err/")
                    })
                    .cloned()
                    .collect();
                let aur: Vec<String> = atoms
                    .iter()
                    .filter(|a| a.starts_with("aur/"))
                    .cloned()
                    .collect();
                let unresolved: Vec<String> = atoms
                    .iter()
                    .filter(|a| a.starts_with("abs/") || a.starts_with("Err/"))
                    .cloned()
                    .collect();

                if !official.is_empty() {
                    let names: Vec<String> = official
                        .iter()
                        .map(|a| a.split('/').next_back().unwrap_or(a).to_string())
                        .collect();
                    if repo_install_landed(&names, false).0 {
                        mark_asexplicit(&names);
                        if let Err(e) = add_to_world_set(&names, None) {
                            eprintln!(
                                ">>> Warning: package(s) reinstalled but world was not updated: {:#}",
                                e
                            );
                        }
                    } else {
                        all_ok = false;
                    }
                }
                if !aur.is_empty() {
                    let names: Vec<String> = aur
                        .iter()
                        .map(|a| a.split('/').next_back().unwrap_or(a).to_string())
                        .collect();
                    scan_aur_pkgbuilds_or_abort(&names);
                    // aur_install() always leaves the explicit bit set on
                    // success (see its doc comment) - no separate
                    // mark_asexplicit() call needed the way `aura -A` required.
                    if aur_install(
                        &names,
                        false,
                        cli.ask,
                        false,
                        cli.skippgp,
                        cli.edit,
                        cli.no_sandbox,
                        cli.skip_srcinfo_regen,
                        cli.unshare_net_build,
                        false,
                    ) {
                        if let Err(e) = add_to_world_set(&names, Some("aur")) {
                            eprintln!(
                                ">>> Warning: package(s) reinstalled but world was not updated: {:#}",
                                e
                            );
                        }
                    } else {
                        all_ok = false;
                    }
                }
                if !unresolved.is_empty() {
                    eprintln!(
                        ">>> Warning: the following package(s) had no known source (abs/Err) and \
                        were not auto-reinstalled - reinstall them manually if needed:"
                    );
                    for u in &unresolved {
                        eprintln!("    {}", u);
                    }
                }

                if all_ok {
                    clear_last_action();
                } else {
                    eprintln!(
                        ">>> Warning: undo did not fully succeed - saved state left in place."
                    );
                    std::process::exit(1);
                }
            }
            Some((kind, atoms)) if kind == "depclean" => {
                // Orphans were dependencies: they come back as dependencies
                // and are not put into world.
                println!(
                    "{} Undoing last depclean - reinstalling as dependencies: {}",
                    ">>>".t_green().bold(),
                    atoms.join(", ")
                );
                if cli.pretend {
                    return Ok(());
                }
                if !confirm_undo() {
                    return Ok(());
                }
                let saved_ver: HashMap<String, String> = load_last_versions().into_iter().collect();
                let atom_by_name: HashMap<String, String> = atoms
                    .iter()
                    .map(|a| (a.split('/').next_back().unwrap_or(a).to_string(), a.clone()))
                    .collect();
                // Installed again since (by hand, or by another run): nothing to do.
                let mut names: Vec<String> = Vec::new();
                for a in &atoms {
                    let n = a.split('/').next_back().unwrap_or(a).to_string();
                    if alpm_db::is_installed(&n) {
                        println!(
                            "{} {} is installed again - skipped",
                            " *".t_yellow().bold(),
                            n
                        );
                    } else if !names.contains(&n) {
                        names.push(n);
                    }
                }
                let synced = alpm_db::find_sync_many(&names);
                let (repo, foreign): (Vec<String>, Vec<String>) =
                    names.iter().cloned().partition(|n| synced.contains_key(n));
                // Failed ones stay in the saved state, so a retry takes only them.
                let mut remaining: Vec<String> = Vec::new();

                // Official first: AUR packages may need them.
                if !repo.is_empty() {
                    for n in &repo {
                        if let (Some(p), Some(was)) = (synced.get(n), saved_ver.get(n))
                            && p.version != *was
                        {
                            println!(
                                "{} {}: the repos have {} now (it was {})",
                                " *".t_yellow().bold(),
                                n,
                                p.version,
                                was
                            );
                        }
                    }
                    let (ok, landed) = repo_install_landed(&repo, true);
                    mark_asdeps(&landed);
                    if !ok {
                        remaining.extend(repo.iter().filter(|n| !landed.contains(n)).cloned());
                    }
                }

                // Local builds: back through the AUR when it still has them.
                let mut no_source: Vec<String> = Vec::new();
                if !foreign.is_empty() {
                    let in_aur: HashSet<String> = aur::rpc_info(&foreign)
                        .into_iter()
                        .map(|i| i.name)
                        .collect();
                    let (aur_names, nosrc): (Vec<String>, Vec<String>) =
                        foreign.iter().cloned().partition(|n| in_aur.contains(n));
                    no_source = nosrc;
                    if !aur_names.is_empty() {
                        scan_aur_pkgbuilds_or_abort(&aur_names);
                        let built = aur_install(
                            &aur_names,
                            false,
                            cli.ask,
                            false,
                            cli.skippgp,
                            cli.edit,
                            cli.no_sandbox,
                            cli.skip_srcinfo_regen,
                            cli.unshare_net_build,
                            false,
                        );
                        // aur_install leaves the explicit bit set; these
                        // were dependencies. aur_install does not say which
                        // of a batch failed, so ask the db.
                        let back: Vec<String> = aur_names
                            .iter()
                            .filter(|n| alpm_db::is_installed(n))
                            .cloned()
                            .collect();
                        mark_asdeps(&back);
                        if !built {
                            remaining.extend(
                                aur_names
                                    .iter()
                                    .filter(|n| !alpm_db::is_installed(n))
                                    .cloned(),
                            );
                        }
                    }
                }
                if !no_source.is_empty() {
                    eprintln!(
                        "{} not in the repos or the AUR, not reinstalled:",
                        ">>> Warning:".t_yellow().bold()
                    );
                    for n in &no_source {
                        match saved_ver.get(n) {
                            Some(v) => eprintln!(
                                "    {} {} (if still cached: pacman -U /var/cache/pacman/pkg/{}-{}-*.pkg.tar.*)",
                                n, v, n, v
                            ),
                            None => eprintln!("    {}", n),
                        }
                    }
                }

                if remaining.is_empty() {
                    clear_last_action();
                } else {
                    let keep_atoms: Vec<String> = remaining
                        .iter()
                        .filter_map(|n| atom_by_name.get(n).cloned())
                        .collect();
                    let keep_vers: Vec<(String, String)> = remaining
                        .iter()
                        .filter_map(|n| saved_ver.get(n).map(|v| (n.clone(), v.clone())))
                        .collect();
                    save_last_action_versions(LastAction::Depclean, &keep_atoms, &keep_vers);
                    eprintln!(
                        ">>> Warning: undo did not fully succeed - {} package(s) stay in the saved state, run --undo again to retry.",
                        remaining.len()
                    );
                    std::process::exit(1);
                }
            }
            Some((kind, _)) => {
                eprintln!(">>> Error: unrecognized saved undo state ({})", kind);
                std::process::exit(1);
            }
            None => {
                println!(
                    "{} Nothing to undo - no saved action found.",
                    ">>>".t_green().bold()
                );
            }
        }
        return Ok(());
    }

    // --select: explicitly add packages to world without installing
    if cli.select {
        if target_pkgs.is_empty() {
            eprintln!(">>> Error: specify packages to add to world.");
            std::process::exit(1);
        }
        for p in &target_pkgs {
            println!(">>> Selecting {} into world...", p);
        }
        add_to_world_set(&target_pkgs, None)?;
        // world now says these are explicitly wanted - mirror that onto
        // the package db's own bookkeeping (no-ops for anything not yet installed).
        mark_asexplicit(&target_pkgs);
        return Ok(());
    }

    // --deselect: remove packages from world without unmerging
    if cli.deselect {
        if target_pkgs.is_empty() {
            eprintln!(">>> Error: specify packages to deselect from world.");
            std::process::exit(1);
        }
        for p in &target_pkgs {
            println!(
                ">>> Deselecting {} from world (package stays installed)...",
                p
            );
        }
        remove_from_world_set(&target_pkgs)?;
        // Opposite of --select: no longer wanted by world, so demote to
        // a dependency in the package db's bookkeeping - makes it eligible for
        // --depclean like any other transitive dependency.
        mark_asdeps(&target_pkgs);
        return Ok(());
    }

    // 3a. Mixed: specific pkgs + @world, no -u (e.g. `emerge nano @world`)
    //     Install the named packages first (falls through to the normal
    //     install block below); once that finishes, provision anything
    //     else still missing from world. See `provision_after_install`.
    let provision_after_install = has_world && !target_pkgs.is_empty() && !cli.update;
    if provision_after_install {
        println!(
            "{} Installing specified packages, then provisioning the rest of world...",
            ">>>".t_green().bold()
        );
    }

    // 3b. Bare `@world`, no other packages, no -u: declarative
    // provisioning - install whatever world lists that isn't already
    // on this system, and touch nothing that already is. This is the
    // "move world to a new machine and get everything back"
    // operation (or "make sure this machine matches what I asked for").
    // For a full system upgrade use `-u @world` / `-u` (below); for just
    // refreshing the databases, `--sync`.
    if has_world && target_pkgs.is_empty() && !cli.update {
        if !cli.pretend {
            save_resume_state(&build_resume_args(&cli, &[], true));
        }
        let ok = provision_from_world_set(
            cli.pretend,
            cli.ask,
            cli.verbose,
            cli.err_install,
            cli.no_sandbox,
            cli.skip_srcinfo_regen,
            cli.unshare_net_build,
        )?;
        if !cli.pretend {
            if ok {
                clear_resume_state();
            } else {
                eprintln!(
                    "{} not everything installed successfully.",
                    ">>> Warning:".t_yellow().bold()
                );
                save_failed_resume(&cli);
                if runtime::any_failures() {
                    return Ok(());
                }
                std::process::exit(1);
            }
        }
        return Ok(());
    }

    // 3. Full system upgrade - triggered by -u, with or without @world.
    // Equivalent to Gentoo's `emerge -u @world`: upgrades everything
    // already installed (official repos + AUR), it does not consult
    // world at all. For -Syy use `--sync --refresh`.
    // 3. Upgrade: -u @world = full system; -u pkg… = only those; a bare
    // -u prints the usage (as Portage does).
    // Official half via libalpm sysupgrade (or install for selective);
    // AUR/ABS rebuilt when named or during full -u.
    if cli.update {
        // Bare `emerge -u` names nothing to upgrade: usage and exit 1,
        // like Portage. The full upgrade is `emerge -u @world`.
        if is_bare_update(target_pkgs.is_empty(), has_world) {
            print_help();
            std::process::exit(1);
        }
        // Named packages with -u: selective upgrade, not full system.
        let selective = !target_pkgs.is_empty() && !has_world;
        if selective {
            return upgrade_selected(&cli, &target_pkgs);
        }

        // `-u @world` also pulls in @system: what is installed is upgraded by
        // the normal -Su below (no newer version = skipped); what the profile
        // lists but the system lacks is installed after the upgrade.
        let system_missing: Vec<String> = if has_world && !has_system {
            missing_system_pkgs()
        } else {
            Vec::new()
        };

        maybe_news_banner();

        if !cli.pretend {
            save_resume_state(&build_resume_args(&cli, &target_pkgs, has_world));
        }

        // No pre-upgrade snapshot is taken here anymore (previously
        // `aura -B`, backing `emerge --undo` for a full-system upgrade -
        // dropped along with the rest of aura; see the --undo "update"
        // branch above for what that means for `--undo` now). The
        // resume-state save above is unrelated and unaffected - `--resume`
        // still works the same way.
        if !cli.pretend {
            save_last_action(LastAction::Update, &["system".to_string()]);
        }

        // Sync first: the plan below (and the "nothing to merge" check)
        // must be computed from fresh dbs, not from last week's. One sync
        // per run (SYNCED), so `--sync -u` does not sync twice.
        if !cli.pretend && !sync_dbs(false) {
            std::process::exit(1);
        }

        crate::candy::calculating_deps_line();
        println!();
        println!(">>> Upgrading system...");
        // `-u @world aur/foo` used to silently drop `aur/foo` (full -u
        // ignores target_pkgs). Tell the user they will be installed after
        // the upgrade, and actually install them once the -u half is done.
        if has_world && !target_pkgs.is_empty() {
            println!(
                "{} after the upgrade, also install: {}",
                ">>>".t_cyan().bold(),
                target_pkgs.join(", ")
            );
        }
        // --exclude and the mask both become `--ignore`.
        let ignores = upgrade_ignores();
        if !ignores.is_empty() {
            // Classify so world/* false-positives / freeze are not all
            // blamed on package.mask.
            let frozen: Vec<&str> = ignores
                .iter()
                .filter(|n| hold::is_frozen(n))
                .map(String::as_str)
                .collect();
            let masked: Vec<&str> = ignores
                .iter()
                .filter(|n| !hold::is_frozen(n))
                .map(String::as_str)
                .collect();
            if !masked.is_empty() {
                println!(
                    "{} holding back {} package(s) (--exclude / {}): {}",
                    ">>>".t_yellow().bold(),
                    masked.len(),
                    MASK_FILE,
                    masked.join(", ")
                );
            }
            if !frozen.is_empty() {
                println!(
                    "{} holding back {} frozen package(s) (package.freeze / EMERGE_FREEZE): {}",
                    ">>>".t_yellow().bold(),
                    frozen.len(),
                    frozen.join(", ")
                );
            }
        }
        // `-Sy` (refresh) writes to the local sync db and needs root
        // regardless of `--print`. `-Su --print` (upgrade-only, no
        // refresh) reads the already-synced db instead and needs no
        // privilege escalation at all, matching how `--pretend` behaves
        // everywhere else in this tool (never asks for sudo). Real runs
        // still refresh via `-Syu` as before; if the synced db is stale,
        // run `--sync` first for an accurate preview.
        let ignored: HashSet<&str> = ignores.iter().map(String::as_str).collect();
        let pins = world_set::world_origin_pins();
        let official_upgrades: Vec<(String, String, String, String)> =
            crate::alpm_db::upgradeable_detail(&pins)
                .into_iter()
                .filter(|(n, _, _, _)| !ignored.contains(n.as_str()))
                .collect();
        // `replaces=` (renamed / merged packages): listed in the plan and
        // applied only when the user agrees below.
        let replaces = crate::alpm_db::replaces_plan(&ignored);
        // Do NOT split pinned packages out of -Su into a second install:
        // versioned dep stacks (pipewire=1.6.10 with pipewire-audio) must
        // stay one libalpm transaction. World pins still drive the *plan*
        // (which repo/version is shown) and mask/origin; the commit is a
        // single sysupgrade. Selective `emerge -u repo/pkg` still pins.

        // AUR half planned up front so repo + AUR share one numbered pool
        // (same shape as the MERGE log line: `repo+aur …`).
        // `--repos` means no AUR at all: not even the version lookup.
        let aur_plan = if cli.repos {
            Vec::new()
        } else {
            aur_upgrade_plan(cli.devel)
        };

        // Nothing to do: no prompt, no auto-clean noise.
        if official_upgrades.is_empty()
            && aur_plan.is_empty()
            && system_missing.is_empty()
            && replaces.is_empty()
        {
            println!(">>> Nothing to merge; quitting.");
            if !cli.pretend {
                clear_resume_state();
            }
            return Ok(());
        }

        // One ebuild list + one Total for official and AUR together.
        println!();
        for (name, old, newv, repo) in &official_upgrades {
            let atom = if repo.is_empty() {
                name.clone()
            } else {
                format!("{}/{}", repo, name)
            };
            println!(
                "[{} {:<4}] {} [{} -> {}]",
                "ebuild".t_green(),
                "U".t_yellow().bold(),
                atom.t_yellow().bold(),
                old,
                newv
            );
        }
        for r in &replaces {
            println!(
                "[{} {:<4}] {} [{}] (replaces {} [{}])",
                "ebuild".t_green(),
                "N".t_green().bold(),
                format!("{}/{}", r.repo, r.new).t_green().bold(),
                r.new_ver,
                r.old.t_red().bold(),
                r.old_ver
            );
        }
        for (name, old, newv) in &aur_plan {
            println!(
                "[{} {:<4}] {} [{} -> {}]",
                "ebuild".t_green(),
                "U".t_yellow().bold(),
                format!("aur/{}", name).t_yellow().bold(),
                old,
                newv
            );
        }
        for name in &system_missing {
            println!(
                "[{} {:<4}] {} (@system)",
                "ebuild".t_green(),
                "N".t_green().bold(),
                name.t_green().bold()
            );
        }
        packages::print_aur_upgrade_blockers();
        println!();
        println!(
            "{}: {} package(s) to upgrade",
            "Total".bold(),
            official_upgrades.len() + aur_plan.len()
        );
        if !system_missing.is_empty() {
            println!(
                "       {} package(s) to install from @system",
                system_missing.len()
            );
        }
        if !replaces.is_empty() {
            println!(
                "       {} installed package(s) replaced by newer ones",
                replaces.len()
            );
        }
        println!();

        // Full -u uses one libalpm -Su transaction (versioned dep stacks
        // like pipewire=* must stay together). `--jobs` still caps parallel
        // *downloads* via rootops::set_dl_jobs; Emerging lines can exceed
        // that count because alpm reports every package in the single tx.
        // Selective installs (`emerge pkg…`, `emerge -u pkg…`) already
        // batch by jobsr through repo_install_landed.
        let ok1 = if cli.pretend {
            true
        } else if !confirm_merge(cli.ask) {
            return Ok(());
        } else if !sync_dbs(false) {
            false
        } else if official_upgrades.is_empty() && replaces.is_empty() {
            true
        } else {
            // Asked before the progress display starts. The helper removes
            // what is approved here inside the upgrade transaction itself.
            let (replaced, replacers) = approve_replaces(&replaces);
            progress::begin(official_upgrades.len() + aur_plan.len() + replaces.len());
            let mut atoms: HashMap<String, String> = official_upgrades
                .iter()
                .map(|(n, _, v, r)| (n.clone(), progress::atom(r, n, v)))
                .collect();
            for r in &replaces {
                atoms.insert(r.new.clone(), progress::atom(&r.repo, &r.new, &r.new_ver));
            }
            let nums: std::cell::RefCell<HashMap<String, usize>> =
                std::cell::RefCell::new(HashMap::new());
            let tx_size: std::cell::Cell<Option<usize>> = std::cell::Cell::new(None);
            let done_pkgs: std::cell::Cell<usize> = std::cell::Cell::new(0);
            let mut show = |ev: &str| {
                let mut it = ev.split_whitespace();
                let (Some(head), Some(kind)) = (it.next(), it.next()) else {
                    return;
                };
                if head == "plan" {
                    tx_size.set(kind.parse().ok());
                    return;
                }
                if head == "hook" {
                    progress::on_hook_event(ev);
                    return;
                }
                if head == "dl" {
                    progress::on_dl_event(ev, &mut nums.borrow_mut(), &atoms);
                    return;
                }
                let (true, Some(name)) = (head == "pkg", it.next()) else {
                    return;
                };
                let atom = atoms.get(name).cloned().unwrap_or_else(|| name.to_string());
                match kind {
                    "start" => {
                        progress::on_pkg_start(name, &mut nums.borrow_mut(), &atoms);
                    }
                    "done" => {
                        if let Some(&n) = nums.borrow().get(name) {
                            done_pkgs.set(done_pkgs.get() + 1);
                            progress::line(progress::Stage::Completed, n, &atom);
                        }
                    }
                    _ => {}
                }
            };
            let timer = logbook::Timer::start();
            let mut ae_opts = helper::validate::FileOpts::default();
            let mut res = rootops::sysupgrade(&ignores, ae_opts, &mut show);
            if let Err(ref e) = res {
                let msg = e.strip_prefix("helper refused: ").unwrap_or(e.as_str());
                if let Some(list) = msg.strip_prefix("conflicting files:") {
                    progress::status_break();
                    progress::fetch_clear();
                    let files: Vec<&str> = list
                        .split(';')
                        .map(str::trim)
                        .filter(|f| !f.is_empty() && *f != "...")
                        .collect();
                    for f in files.iter().take(12) {
                        eprintln!("{} AE Force:  {}", ">>>".t_yellow().bold(), f);
                    }
                    if files.len() > 12 {
                        eprintln!("{} AE Force:  ... and more", ">>>".t_yellow().bold());
                    }
                    let rt = runtime::get();
                    let mode = if rt.aeforce || rt.noaefile {
                        if rt.aeforce {
                            ae_opts.aeforce = true;
                        }
                        if rt.noaefile {
                            ae_opts.aekeep = true;
                        }
                        if !rt.aeforce {
                            ae_opts.aenew = true;
                        }
                        true
                    } else {
                        eprint!(
                            "{} AE Force: Create .aenew for conflict files? Old files will stay in place [{}/{}] ",
                            ">>>".t_yellow().bold(),
                            "y".bold(),
                            "N".bold()
                        );
                        let _ = io::stderr().flush();
                        // Enter and end of input mean No.
                        let ok = matches!(
                            read_line_raw().trim().to_ascii_lowercase().as_str(),
                            "y" | "yes"
                        );
                        if ok {
                            ae_opts.aenew = true;
                        }
                        ok
                    };
                    progress::status_resume();
                    if mode {
                        done_pkgs.set(0);
                        nums.borrow_mut().clear();
                        tx_size.set(None);
                        // The helper forgets approvals when a request ends.
                        let mut again = replaced.clone();
                        again.extend(replacers.iter().cloned());
                        let _ = rootops::approve_confirmed(&again);
                        res = rootops::sysupgrade(&ignores, ae_opts, &mut show);
                    }
                } else if msg.contains("conflicting dependencies")
                    && let Some(gone) = repo_conflict_unmerge_list(msg)
                {
                    let in_world = world_set::world_installed_snapshot();
                    // Blockers and approved replaces go in one approval.
                    let mut all = gone.clone();
                    all.extend(replaced.iter().filter(|r| !gone.contains(*r)).cloned());
                    match packages::approve_blockers(&all, &replacers) {
                        Ok(approved) => {
                            done_pkgs.set(0);
                            nums.borrow_mut().clear();
                            tx_size.set(None);
                            res = rootops::sysupgrade(&ignores, ae_opts, &mut show);
                            if res.is_ok() {
                                let blockers: Vec<String> = approved
                                    .iter()
                                    .filter(|n| gone.contains(*n))
                                    .cloned()
                                    .collect();
                                packages::note_blockers_removed(&blockers, &in_world);
                            }
                        }
                        Err(e) => {
                            progress::status_break();
                            let m = e.strip_prefix("helper refused: ").unwrap_or(e.as_str());
                            eprintln!("{} {}", ">>> Error:".t_red().bold(), m);
                            progress::status_resume();
                            res = Err(e);
                        }
                    }
                }
            }
            progress::fetch_clear();
            let res = match res {
                Ok(()) if !official_upgrades.is_empty() && done_pkgs.get() == 0 => Err(format!(
                    "libalpm queued {} package(s) and installed none, but the plan lists {} \
                     (first sync repo for those names is not the newer one?)",
                    tx_size.get().unwrap_or(0),
                    official_upgrades.len()
                )),
                other => other,
            };
            match res {
                Ok(()) => {
                    if !official_upgrades.is_empty() {
                        let names: Vec<String> = official_upgrades
                            .iter()
                            .map(|(n, _, _, _)| n.clone())
                            .collect();
                        logbook::log_merge_batch("repo", &names, timer.elapsed());
                    }
                    true
                }
                Err(e) => {
                    progress::status_break();
                    eprintln!("{} {}", ">>> Error:".t_red().bold(), e);
                    progress::status_resume();
                    false
                }
            }
        };
        // A failed repo upgrade usually needs a human; --keep-going
        // pushes on anyway rather than burying the error under an AUR
        // build against a half-upgraded system.
        let ok2 = if cli.pretend {
            true
        } else if !ok1 && !cli.keep_going {
            eprintln!(
                "{} the official-repo upgrade failed - skipping the AUR upgrade. Pass {} to continue anyway.",
                ">>> Error:".t_red().bold(),
                "--keep-going".t_cyan()
            );
            false
        } else {
            // Plan prompt already answered for the whole -u run.
            let aur_names: Vec<String> = aur_plan.iter().map(|(n, _, _)| n.clone()).collect();
            aur_upgrade_names(
                &aur_names,
                false,
                cli.skippgp,
                cli.no_sandbox,
                cli.skip_srcinfo_regen,
                cli.unshare_net_build,
            )
        };
        progress::finish();

        // Named packages alongside `-u @world` (e.g. `emerge -u @world aur/foo`):
        // install them after the system upgrade. Without @world, -u pkg… is
        // selective upgrade (handled above); with @world they were dropped.
        let ok3 = if target_pkgs.is_empty() {
            true
        } else if cli.pretend {
            println!(
                "{} would also install: {}",
                ">>>".t_green().bold(),
                target_pkgs.join(", ")
            );
            true
        } else if !ok1 && !cli.keep_going {
            eprintln!(
                "{} skipping additionally requested packages because the upgrade failed.",
                ">>>".t_yellow().bold()
            );
            false
        } else {
            println!();
            println!(
                "{} Installing additionally requested packages...",
                ">>>".t_green().bold()
            );
            install_targets_after_upgrade(&cli, &target_pkgs)
        };

        // @system members the profile wants but the system lacks. Installed
        // as dependencies-of-the-profile: never written to world.
        let ok4 = if system_missing.is_empty() {
            true
        } else if cli.pretend {
            println!(
                "{} would also install from @system: {}",
                ">>>".t_green().bold(),
                system_missing.join(", ")
            );
            true
        } else if !ok1 && !cli.keep_going {
            eprintln!(
                "{} skipping @system packages because the upgrade failed.",
                ">>>".t_yellow().bold()
            );
            false
        } else {
            println!();
            println!(
                "{} Installing missing @system packages...",
                ">>>".t_green().bold()
            );
            let mut show = |_ev: &str| {};
            match rootops::install(&system_missing, true, &mut show) {
                Ok(()) => true,
                Err(e) => {
                    eprintln!("{} {}", ">>> Error:".t_red().bold(), e);
                    false
                }
            }
        };

        println!();
        println!("{} Auto-cleaning packages...", ">>>".t_green().bold());

        if !cli.pretend {
            if ok1 && ok2 && ok3 && ok4 && !runtime::any_failures() {
                clear_resume_state();
            } else if !save_failed_resume(&cli) {
                eprintln!(
                    ">>> Warning: not everything upgraded cleanly - state kept for `emerge --resume`."
                );
            }
        }
        return Ok(());
    }

    // 4. Depclean: orphans via libalpm, never remove world entries.
    if cli.depclean {
        // Portage: `emerge -c atom…` is a dependency-aware unmerge —
        // remove only packages that have no reverse dependencies.
        // Bare `emerge -c` still walks the full orphan closure.
        if !target_pkgs.is_empty() {
            crate::candy::calculating_deps_line();
            println!(">>> Checking reverse dependencies...");

            let mut candidates: Vec<String> = Vec::new();
            let mut blocked: Vec<(String, Vec<String>)> = Vec::new();
            let mut missing: Vec<String> = Vec::new();
            let mut protected_held: Vec<(String, &'static crate::hold::HoldEntry)> = Vec::new();

            for raw in &target_pkgs {
                let bare = raw.split('/').next_back().unwrap_or(raw).to_string();
                if crate::alpm_db::installed_version(&bare).is_none() {
                    missing.push(bare);
                    continue;
                }
                if let Some(e) = crate::hold::find_protect(&bare, None) {
                    protected_held.push((bare, e));
                    continue;
                }
                if runtime::is_excluded(&bare) {
                    println!(
                        "{} {} excluded (--exclude), not removing",
                        ">>>".t_yellow().bold(),
                        bare
                    );
                    continue;
                }
                if !candidates.contains(&bare) {
                    candidates.push(bare);
                }
            }

            // Fixed point: a package is removable when every reverse dep is
            // either also a candidate or already gone. Drop anything still
            // required from outside the set.
            let mut to_remove = candidates.clone();
            loop {
                let set: HashSet<String> = to_remove.iter().cloned().collect();
                let next: Vec<String> = to_remove
                    .iter()
                    .filter(|n| {
                        crate::alpm_db::required_by(n)
                            .iter()
                            .all(|dep| set.contains(dep))
                    })
                    .cloned()
                    .collect();
                if next.len() == to_remove.len() {
                    break;
                }
                to_remove = next;
            }
            let removable: HashSet<String> = to_remove.iter().cloned().collect();
            for n in &candidates {
                if removable.contains(n) {
                    continue;
                }
                let outside: Vec<String> = crate::alpm_db::required_by(n)
                    .into_iter()
                    .filter(|dep| !removable.contains(dep))
                    .collect();
                blocked.push((n.clone(), outside));
            }

            if !missing.is_empty() {
                eprintln!(
                    "{} not installed, skipped: {}",
                    ">>> Warning:".t_yellow().bold(),
                    missing.join(", ")
                );
            }
            if !protected_held.is_empty() {
                crate::hold::report_protected(&protected_held);
            }
            for (name, deps) in &blocked {
                println!(
                    "{} {} is still required by: {}",
                    ">>>".t_yellow().bold(),
                    name,
                    deps.join(", ")
                );
                if cli.verbose {
                    for d in deps {
                        if let Some(v) = crate::alpm_db::installed_version(d) {
                            println!("    {}-{}", d, v);
                        } else {
                            println!("    {}", d);
                        }
                    }
                }
            }

            if to_remove.is_empty() {
                if blocked.is_empty() && missing.is_empty() && protected_held.is_empty() {
                    println!("{} Nothing to depclean.", ">>>".t_green().bold());
                } else {
                    println!(
                        "{} nothing left to remove (still required, protected, or missing).",
                        ">>>".t_yellow().bold()
                    );
                }
                return Ok(());
            }

            println!();
            println!("Total: {} package(s) to depclean", to_remove.len());
            for n in &to_remove {
                let ver = crate::alpm_db::installed_version(n).unwrap_or_else(|| "?".to_string());
                println!(" {}", format!("{}-{}", n, ver).t_yellow());
            }
            println!();
            // Portage emits the same `!!!` profile/system-set warning for
            // `emerge -c atom…` as it does for `-C`.
            warn_profile_unmerge(&to_remove);

            if cli.pretend {
                return Ok(());
            }
            if !confirm_action(cli.ask, "depclean") {
                return Ok(());
            }
            if !cli.ask {
                progress::countdown("Unmerging", 5);
            }

            let repos = get_pkg_repos_batch(&to_remove);
            let versions: Vec<(String, String)> = to_remove
                .iter()
                .filter_map(|n| crate::alpm_db::installed_version(n).map(|v| (n.clone(), v)))
                .collect();
            let (_ok, removed) = unmerge_loop(&to_remove);
            if !removed.is_empty() {
                let atoms: Vec<String> = removed
                    .iter()
                    .map(|n| match repos.get(n.as_str()) {
                        Some(Some(r)) if r != "None" => format!("{}/{}", r, n),
                        Some(Some(_)) => format!("Err/{}", n),
                        _ => n.clone(),
                    })
                    .collect();
                let vers: Vec<(String, String)> = versions
                    .into_iter()
                    .filter(|(n, _)| removed.contains(n))
                    .collect();
                save_last_action_versions(LastAction::Depclean, &atoms, &vers);
                // Drop from world if present (same as -C for these names).
                if let Err(e) = remove_from_world_set(&removed) {
                    eprintln!(
                        ">>> Warning: package(s) depcleaned but world was not updated: {:#}",
                        e
                    );
                }
                logbook::log_unmerge(&removed);
            }
            return Ok(());
        }

        crate::candy::calculating_deps_line();
        println!(">>> Checking for orphaned packages...");

        {
            // World packages + members of @sets listed in world + package.protect.
            let mut world_bare: HashSet<String> = HashSet::new();
            if is_safe_path(WORLD_SET_FILE)
                && let Ok(file) = fs::File::open(WORLD_SET_FILE)
            {
                world_bare = io::BufReader::new(file)
                    .lines()
                    .map_while(Result::ok)
                    .filter(|l| !l.trim().is_empty() && !l.trim().starts_with('#'))
                    .filter(|l| !l.trim().starts_with('@'))
                    .map(|l| l.trim().split('/').next_back().unwrap_or("").to_string())
                    .collect();
            }
            world_bare.extend(world_set::world_set_member_bares());
            world_bare.extend(crate::profile::package_names());
            let protected: Vec<String> = crate::alpm_db::orphan_names()
                .into_iter()
                .filter(|p| world_bare.contains(p) || crate::hold::is_protected(p))
                .collect();

            // Closure = orphans + deps they free; --exclude'd / protect keep them.
            let mut keep = world_bare.clone();
            for n in crate::alpm_db::orphan_names() {
                if crate::hold::is_protected(&n) {
                    keep.insert(n);
                }
            }
            let mut all_dropped: Vec<String> = Vec::new();
            let mut orphans;
            loop {
                orphans = crate::alpm_db::orphan_closure(&keep);
                let (removable, held_p) = crate::hold::split_protected(&orphans);
                for (n, _) in &held_p {
                    keep.insert(n.clone());
                }
                let (_, dropped) = runtime::split_excluded(&removable);
                if dropped.is_empty() && held_p.is_empty() {
                    orphans = removable;
                    break;
                }
                keep.extend(dropped.iter().cloned());
                all_dropped.extend(dropped);
            }
            if !protected.is_empty() {
                if cli.show_protected {
                    println!();
                    println!(
                        "{} {} orphan(s) not removed (listed in world, install reason is dependency):",
                        ">>>".t_yellow().bold(),
                        protected.len()
                    );
                    for p in &protected {
                        println!("    {}", p);
                    }
                    println!();
                } else {
                    println!(
                        ">>> {} package(s) skipped (tracked in world). Pass {} to list them.",
                        protected.len(),
                        "--show-protected".t_cyan()
                    );
                }
            }

            // --exclude protects from removal as well as from installation.
            runtime::report_excluded(&all_dropped);

            if orphans.is_empty() {
                println!();
                println!(">>> No orphaned packages were found on your system.");
                return Ok(());
            }

            println!();
            for o in &orphans {
                println!("[{}] {}", "unmerge".t_red().bold(), o);
            }
            println!();
            println!("Total: {} orphaned package(s) to remove", orphans.len());
            println!();

            if cli.pretend || !confirm_action(cli.ask, "unmerge") {
                return Ok(());
            }
            if !cli.ask {
                progress::countdown("Unmerging", 5);
            }
            // Where each package came from and which version it had, for
            // `--undo` (the local db forgets both once it is removed).
            let repos = get_pkg_repos_batch(&orphans);
            let vers = alpm_db::installed_versions();
            // The list is already the full closure: remove exactly it,
            // one package at a time so the progress lines are real.
            let (_ok, removed) = unmerge_loop(&orphans);
            if !removed.is_empty() {
                // Only what really went away is undoable.
                let atoms: Vec<String> = removed
                    .iter()
                    .map(|n| match repos.get(n.as_str()) {
                        Some(Some(r)) if r != "None" => format!("{}/{}", r, n),
                        Some(Some(_)) => format!("Err/{}", n),
                        _ => n.clone(),
                    })
                    .collect();
                let versions: Vec<(String, String)> = removed
                    .iter()
                    .filter_map(|n| vers.get(n).map(|v| (n.clone(), v.clone())))
                    .collect();
                save_last_action_versions(LastAction::Depclean, &atoms, &versions);
            }
            logbook::log_unmerge(&removed);
        }
        return Ok(());
    }

    // 5. Unmerge (remove)
    if cli.unmerge {
        if target_pkgs.is_empty() {
            eprintln!(">>> Error: Specify packages to remove.");
            std::process::exit(1);
        }
        // Only installed packages can be unmerged; fail before the
        // warning / countdown instead of after it.
        let (installed_targets, not_installed): (Vec<String>, Vec<String>) =
            target_pkgs.iter().cloned().partition(|p| {
                crate::alpm_db::installed_version(p.split('/').next_back().unwrap_or(p)).is_some()
            });
        if installed_targets.is_empty() {
            eprintln!(
                "{} not installed: {}",
                ">>> Error:".t_red().bold(),
                not_installed.join(", ")
            );
            std::process::exit(1);
        }
        for m in &not_installed {
            eprintln!(
                "{} not installed, skipped: {}",
                ">>> Warning:".t_yellow().bold(),
                m
            );
        }
        let (target_pkgs, protected_held) = crate::hold::split_protected(&installed_targets);
        crate::hold::report_protected(&protected_held);
        if target_pkgs.is_empty() {
            eprintln!(
                "{} nothing left to unmerge (all protected or not installed).",
                ">>>".t_yellow().bold()
            );
            return Ok(());
        }

        let star = " *".t_yellow().bold();
        println!(
            "{} This action can remove important packages! In order to be safer, use",
            star
        );
        println!(
            "{} `emerge -pc` to check for orphaned packages before",
            star
        );
        println!("{} removing packages.", star);
        println!();
        // Capture repo/name before removal for --undo.
        let mut unmerge_atoms: Vec<String> = Vec::new();
        let repos = get_pkg_repos_batch(&target_pkgs);
        let mut all_selected: Vec<String> = Vec::new();
        for p in &target_pkgs {
            let bare = p.split('/').next_back().unwrap_or(p);
            let ver = crate::alpm_db::installed_version(bare).unwrap_or_else(|| "?".to_string());
            // "None" = no single sync repo has this version (local/AUR/ABS
            // build): shown bare, saved as Err/ for --undo.
            let (shown, atom) = match repos.get(bare) {
                Some(Some(r)) if r != "None" => {
                    (format!("{}/{}", r, bare), format!("{}/{}", r, bare))
                }
                Some(Some(_)) => (bare.to_string(), format!("Err/{}", bare)),
                _ => (bare.to_string(), bare.to_string()),
            };
            unmerge_atoms.push(atom);
            println!(" {}", shown);
            println!("    selected: {}", ver);
            let prot = crate::hold::find_protect(bare, None)
                .map(|e| e.describe())
                .unwrap_or_else(|| "none".to_string());
            println!("   protected: {}", prot);
            println!("     omitted: none");
            all_selected.push(format!("={}-{}", shown, ver));
        }
        println!();
        warn_profile_unmerge(&target_pkgs);
        println!("All selected packages: {}", all_selected.join(" "));
        println!();
        println!(
            "{} {} packages are slated for removal.",
            ">>>".t_green().bold(),
            "'Selected'".t_yellow().bold()
        );
        println!(
            "{} {} and {} packages will not be removed.",
            ">>>".t_green().bold(),
            "'Protected'".t_green(),
            "'omitted'".t_cyan()
        );
        println!();

        // Real emerge -C removes unconditionally (RemoveMode::Unmerge =
        // -Rdd --nosave via libalpm). --pretend only lists the plan.
        if cli.pretend {
            return Ok(());
        }
        if !confirm_action(cli.ask, "unmerge") {
            return Ok(());
        }
        // Portage waits 5s before -C unless --ask already confirmed it.
        if !cli.ask {
            progress::countdown("Unmerging", 5);
        }
        let (_all_ok, removed) = unmerge_loop(&target_pkgs);
        if !removed.is_empty() {
            if let Err(e) = remove_from_world_set(&removed) {
                eprintln!(
                    ">>> Warning: package(s) unmerged but world was not updated: {:#}",
                    e
                );
            }
            // Only what really went away is undoable.
            let done_atoms: Vec<String> = target_pkgs
                .iter()
                .zip(&unmerge_atoms)
                .filter(|(p, _)| removed.contains(*p))
                .map(|(_, a)| a.clone())
                .collect();
            save_last_action(LastAction::Unmerge, &done_atoms);
            logbook::log_unmerge(&removed);
        }
        return Ok(());
    }

    // 6. Install
    // --noreplace: before the plan, drop targets already at the same or a
    // newer version (nothing to download/build). Older ones still update.
    if !target_pkgs.is_empty() {
        let before = target_pkgs.len();
        target_pkgs = drop_provided(target_pkgs, cli.noreplace, &set_members);
        if target_pkgs.is_empty() && before > 0 && !has_world {
            println!("{} Nothing to merge; quitting.", ">>>".t_green().bold());
            return Ok(());
        }
    }
    if cli.noreplace && !target_pkgs.is_empty() {
        target_pkgs = drop_up_to_date(target_pkgs, cli.abs);
        if target_pkgs.is_empty() && !has_world {
            println!("{} Nothing to merge; quitting.", ">>>".t_green().bold());
            return Ok(());
        }
    }
    if !target_pkgs.is_empty() {
        // No news banner on installs: it is for a full upgrade and
        // `--news` only (cached for an hour, see news.rs).
        if !cli.pretend {
            save_resume_state(&build_resume_args(&cli, &target_pkgs, has_world));
        }

        // --ask is answered once at the plan prompt (confirm_merge); the
        // install itself never prompts, matching Portage.
        // After the plan prompt (or when --ask was off), never re-prompt
        // the build/install step. Security scanner prompts are separate.
        let ask_pkgs = false;

        let mut success: bool;
        let mut installed_infos: Vec<PkgInfo> = Vec::new();
        // Missing from repos+AUR (report at end; rest still install).
        let mut not_found: Vec<String> = Vec::new();

        // Partition by source so a mixed batch
        // (`aur/foo abs/bar repo/baz`) routes each atom correctly.
        // Global --abs/--aur only claim bare names; an explicit
        // `repo/name` always stays official, and `abs/`/`aur/` always
        // win over the flag.
        let mut abs_pkgs: Vec<String> = Vec::new();
        let mut aur_pkgs: Vec<String> = Vec::new();
        let mut rest_pkgs: Vec<String> = Vec::new();
        for p in &target_pkgs {
            if let Some(name) = p.strip_prefix("abs/") {
                abs_pkgs.push(name.to_string());
            } else if let Some(name) = p.strip_prefix("aur/") {
                aur_pkgs.push(name.to_string());
            } else if cli.abs {
                abs_pkgs.push(p.split('/').next_back().unwrap_or(p).to_string());
            } else if cli.aur {
                // repo/name is official even under --aur
                if p.contains('/') {
                    rest_pkgs.push(p.clone());
                } else {
                    aur_pkgs.push(p.clone());
                }
            } else {
                rest_pkgs.push(p.clone());
            }
        }
        // `abs/foo` alone (no --abs): world must hear about it too.
        let pure_abs = !abs_pkgs.is_empty() && aur_pkgs.is_empty() && rest_pkgs.is_empty();

        // Pure ABS batch (no AUR/repo atoms): keep the dedicated path.
        if !abs_pkgs.is_empty() && aur_pkgs.is_empty() && rest_pkgs.is_empty() {
            // abs_install prints its own plan; pass the real --ask so the
            // confirm prompt runs there (AUR/repo paths confirm in main
            // after print_emerge_plan instead).
            success = abs_install(
                &abs_pkgs,
                cli.pretend,
                cli.ask,
                cli.oneshot,
                cli.skippgp,
                cli.edit,
                cli.autopgp,
                cli.no_sandbox,
                cli.skip_srcinfo_regen,
                cli.unshare_net_build,
                cli.pkgbuild_view,
                false, // own plan
            );
            progress::finish();
        } else if !aur_pkgs.is_empty() && abs_pkgs.is_empty() && rest_pkgs.is_empty() {
            // Pure AUR batch.
            let (pkg_infos, missing_aur) = resolve_aur_split(&aur_pkgs);
            not_found = missing_aur;
            if pkg_infos.is_empty() {
                eprintln!(">>> Error: none of the requested package(s) were found in the AUR:");
                for m in &not_found {
                    eprintln!("    {}", m);
                    packages::print_similar_names(m);
                }
                std::process::exit(1);
            }
            print_emerge_plan(&pkg_infos, cli.tree, cli.deep, &aur_pkgs);
            if cli.pretend {
                return Ok(());
            }
            if !confirm_merge(cli.ask) {
                return Ok(());
            }
            print_emerge_emerging(&pkg_infos);
            let found_names: Vec<String> = pkg_infos.iter().map(|p| p.name.clone()).collect();
            scan_aur_pkgbuilds_or_abort(&found_names);
            success = aur_install(
                &found_names,
                false,
                ask_pkgs,
                cli.oneshot,
                cli.skippgp,
                cli.edit,
                cli.no_sandbox,
                cli.skip_srcinfo_regen,
                cli.unshare_net_build,
                cli.pkgbuild_view,
            );
            if success {
                installed_infos = pkg_infos;
            }
            progress::finish();
        } else if !abs_pkgs.is_empty() {
            // Mixed abs + aur/repo: one plan, one confirm, shared Jobs counter.
            let mut target_pkgs = rest_pkgs.clone();
            target_pkgs.extend(aur_pkgs.iter().cloned());

            let abs_infos: Vec<PkgInfo> = abs_pkgs
                .iter()
                .map(|bare| {
                    let version = packages::abs_get_version(bare);
                    let status = packages::pkg_status(bare, &version);
                    PkgInfo {
                        name: bare.clone(),
                        version,
                        repo: "abs".to_string(),
                        status,
                    }
                })
                .collect();
            // Blockers of the ABS packages (their .SRCINFO), checked against
            // the system and against the repo/AUR packages of this run;
            // listed under the plan, asked once before anything is built.
            packages::note_abs_blockers(&abs_pkgs);

            let (official_infos, missing) = if target_pkgs.is_empty() {
                (Vec::new(), Vec::new())
            } else {
                probe_official_split(&target_pkgs)
            };
            let (aur_infos, missing_aur): (Vec<PkgInfo>, Vec<String>) =
                if target_pkgs.is_empty() || cli.repos {
                    not_found = missing.clone();
                    (Vec::new(), Vec::new())
                } else {
                    let (ai, ma) = resolve_aur_split(&missing);
                    not_found = ma;
                    (ai, Vec::new())
                };
            let _ = missing_aur;

            let mut all_infos = abs_infos.clone();
            all_infos.extend(official_infos.clone());
            all_infos.extend(aur_infos.clone());

            if all_infos.is_empty() {
                eprintln!(">>> Error: none of the requested package(s) could be resolved:");
                for m in &not_found {
                    eprintln!("    {}", m);
                    packages::print_similar_names(m);
                }
                for a in &abs_pkgs {
                    if !abs_infos.iter().any(|p| p.name == *a) {
                        eprintln!("    abs/{}", a);
                    }
                }
                std::process::exit(1);
            }

            // Include abs/ names in `requested` so --tree keeps them at
            // depth 0 (otherwise nano looks like a dep of something else).
            let mut plan_requested = target_pkgs.clone();
            for a in &abs_pkgs {
                plan_requested.push(format!("abs/{}", a));
            }
            // Mask lockdown on the full plan (targets + deps), before
            // any ask/confirm and before the helper is started.
            if !mask::allow_plan(all_infos.iter().map(|p| {
                // aur/abs are real repos in the mask files too; mapping
                // them to None here made repo-prefixed mask entries
                // (`aur/foo-git`) dead letters on the plan gate.
                (
                    p.name.as_str(),
                    if p.repo.is_empty() {
                        None
                    } else {
                        Some(p.repo.as_str())
                    },
                )
            })) {
                std::process::exit(1);
            }

            print_emerge_plan(&all_infos, cli.tree, cli.deep, &plan_requested);
            if cli.pretend {
                return Ok(());
            }
            if !confirm_merge(cli.ask) {
                return Ok(());
            }
            print_emerge_emerging(&all_infos);

            progress::begin(all_infos.len());
            success = true;

            // Official first (binary, fast), then ABS, then AUR.
            if !official_infos.is_empty() {
                let official_names: Vec<String> = official_infos
                    .iter()
                    .map(|p| {
                        if p.repo.is_empty() || p.repo == "aur" || p.repo == "abs" {
                            p.name.clone()
                        } else {
                            format!("{}/{}", p.repo, p.name)
                        }
                    })
                    .collect();
                let timer = logbook::Timer::start();
                let world_snapshot = world_set::world_installed_snapshot();
                let (ok, landed_names) = repo_install_landed_opts(
                    &official_names,
                    cli.oneshot,
                    cli.nodeps,
                    cli.onlydeps,
                );
                success = success && ok;
                world_set::reconcile_world_after_install(&world_snapshot);
                if ok {
                    logbook::log_merge_batch("repo", &official_names, timer.elapsed());
                    installed_infos.extend(official_infos);
                } else {
                    let landed: Vec<PkgInfo> = official_infos
                        .into_iter()
                        .filter(|p| {
                            landed_names
                                .iter()
                                .any(|n| n.split('/').next_back().unwrap_or(n) == p.name)
                        })
                        .collect();
                    if !landed.is_empty() {
                        let names: Vec<String> = landed.iter().map(|p| p.name.clone()).collect();
                        logbook::log_merge_batch("repo", &names, timer.elapsed());
                    }
                    installed_infos.extend(landed);
                    if !cli.keep_going {
                        progress::finish();
                        // fall through to not_found reporting
                    }
                }
            }

            // Shared --jobsa pool: ABS and AUR build concurrently.
            if (success || cli.keep_going) && (!abs_pkgs.is_empty() || !aur_infos.is_empty()) {
                let aur_found: Vec<String> = aur_infos.iter().map(|p| p.name.clone()).collect();
                let src_ok = packages::source_builds_parallel(
                    &abs_pkgs,
                    &aur_found,
                    cli.oneshot,
                    cli.skippgp,
                    cli.edit,
                    cli.autopgp,
                    cli.no_sandbox,
                    cli.skip_srcinfo_regen,
                    cli.unshare_net_build,
                    cli.pkgbuild_view,
                    ask_pkgs,
                );
                success = success && src_ok;
                if src_ok {
                    if !abs_pkgs.is_empty() {
                        installed_infos.extend(abs_infos);
                    }
                    if !aur_found.is_empty() {
                        installed_infos.extend(aur_infos);
                    }
                } else {
                    // Partial success is hard to track across mixed workers;
                    // keep-going still recorded failures via runtime.
                    if !abs_pkgs.is_empty() {
                        installed_infos.extend(abs_infos);
                    }
                    if !aur_found.is_empty() {
                        installed_infos.extend(aur_infos);
                    }
                }
            }

            progress::finish();
        } else if !aur_pkgs.is_empty() {
            // Explicit aur/ plus official rest (no ABS).
            let mut target_pkgs = rest_pkgs;
            for a in &aur_pkgs {
                // Keep them out of probe_official so they go straight to AUR.
                // probe will mark them missing; resolve_aur_split picks them up.
                target_pkgs.push(a.clone());
            }
            // Fall into the official→AUR branch below.
            let (official_infos, missing) = probe_official_split(&target_pkgs);
            // Force any explicitly-prefixed aur/ into the AUR side even
            // if a same-named package exists in official repos.
            let (mut force_aur_found, mut force_aur_miss): (Vec<PkgInfo>, Vec<String>) =
                resolve_aur_split(&aur_pkgs);
            // Official probe may have claimed an aur/ name that also
            // exists in repos; prefer the explicit prefix.
            let official_infos: Vec<PkgInfo> = official_infos
                .into_iter()
                .filter(|p| !aur_pkgs.iter().any(|a| a == &p.name))
                .collect();
            let missing: Vec<String> = missing
                .into_iter()
                .filter(|m| {
                    let bare = m.split('/').next_back().unwrap_or(m);
                    !aur_pkgs.iter().any(|a| a == bare)
                })
                .collect();
            // Also resolve non-aur remaining misses via AUR.
            let (extra_aur, extra_miss): (Vec<PkgInfo>, Vec<String>) = if cli.repos {
                (Vec::new(), missing)
            } else {
                resolve_aur_split(&missing)
            };
            force_aur_found.extend(extra_aur);
            force_aur_miss.extend(extra_miss);
            not_found = force_aur_miss;

            let mut all_infos = official_infos.clone();
            all_infos.extend(force_aur_found.clone());
            if all_infos.is_empty() {
                eprintln!(
                    ">>> Error: none of the requested package(s) were found in \
                    official repos or the AUR:"
                );
                for m in &not_found {
                    eprintln!("    {}", m);
                    packages::print_similar_names(m);
                }
                std::process::exit(1);
            }
            // Mask lockdown on the full plan (targets + deps), before
            // any ask/confirm and before the helper is started.
            if !mask::allow_plan(all_infos.iter().map(|p| {
                // aur/abs are real repos in the mask files too; mapping
                // them to None here made repo-prefixed mask entries
                // (`aur/foo-git`) dead letters on the plan gate.
                (
                    p.name.as_str(),
                    if p.repo.is_empty() {
                        None
                    } else {
                        Some(p.repo.as_str())
                    },
                )
            })) {
                std::process::exit(1);
            }

            print_emerge_plan(&all_infos, cli.tree, cli.deep, &target_pkgs);
            if cli.pretend {
                return Ok(());
            }
            if !confirm_merge(cli.ask) {
                return Ok(());
            }
            print_emerge_emerging(&all_infos);
            success = true;
            if !official_infos.is_empty() {
                let official_names: Vec<String> = official_infos
                    .iter()
                    .map(|p| {
                        if p.repo.is_empty() || p.repo == "aur" || p.repo == "abs" {
                            p.name.clone()
                        } else {
                            format!("{}/{}", p.repo, p.name)
                        }
                    })
                    .collect();
                let timer = logbook::Timer::start();
                let world_snapshot = world_set::world_installed_snapshot();
                let (ok, landed_names) = repo_install_landed_opts(
                    &official_names,
                    cli.oneshot,
                    cli.nodeps,
                    cli.onlydeps,
                );
                success = ok;
                world_set::reconcile_world_after_install(&world_snapshot);
                if ok {
                    logbook::log_merge_batch("repo", &official_names, timer.elapsed());
                    installed_infos.extend(official_infos);
                } else {
                    let landed: Vec<PkgInfo> = official_infos
                        .into_iter()
                        .filter(|p| {
                            landed_names
                                .iter()
                                .any(|n| n.split('/').next_back().unwrap_or(n) == p.name)
                        })
                        .collect();
                    if !landed.is_empty() {
                        let names: Vec<String> = landed.iter().map(|p| p.name.clone()).collect();
                        logbook::log_merge_batch("repo", &names, timer.elapsed());
                    }
                    installed_infos.extend(landed);
                }
            }
            if !force_aur_found.is_empty() {
                let aur_found: Vec<String> =
                    force_aur_found.iter().map(|p| p.name.clone()).collect();
                scan_aur_pkgbuilds_or_abort(&aur_found);
                let aur_ok = aur_install(
                    &aur_found,
                    false,
                    ask_pkgs,
                    cli.oneshot,
                    cli.skippgp,
                    cli.edit,
                    cli.no_sandbox,
                    cli.skip_srcinfo_regen,
                    cli.unshare_net_build,
                    cli.pkgbuild_view,
                );
                success = success && aur_ok;
                if aur_ok {
                    installed_infos.extend(force_aur_found);
                }
            }
        } else {
            let target_pkgs = rest_pkgs;
            // A broken pacman.conf makes every lookup come back empty; say so
            // instead of pretending the packages do not exist.
            if let Some(err) = alpm_db::config_error() {
                alpm_db::print_config_error(&err);
                std::process::exit(1);
            }
            let (official_infos, missing) = probe_official_split(&target_pkgs);

            if missing.is_empty() {
                // Everything found in official repos.
                print_emerge_plan(&official_infos, cli.tree, cli.deep, &target_pkgs);
                if cli.pretend {
                    return Ok(());
                }
                if !confirm_merge(cli.ask) {
                    return Ok(());
                }
                print_emerge_emerging(&official_infos);
                let timer = logbook::Timer::start();
                let world_snapshot = world_set::world_installed_snapshot();
                let (ok, landed_names) =
                    repo_install_landed_opts(&target_pkgs, cli.oneshot, cli.nodeps, cli.onlydeps);
                success = ok;
                world_set::reconcile_world_after_install(&world_snapshot);
                installed_infos = if success {
                    logbook::log_merge_batch("repo", &target_pkgs, timer.elapsed());
                    official_infos
                } else {
                    // --keep-going retried one by one, so some of these
                    // are on the system now; world below must only
                    // hear about those.
                    let landed: Vec<PkgInfo> = official_infos
                        .into_iter()
                        .filter(|p| {
                            landed_names
                                .iter()
                                .any(|n| n.split('/').next_back().unwrap_or(n) == p.name)
                        })
                        .collect();
                    if !landed.is_empty() {
                        let names: Vec<String> = landed.iter().map(|p| p.name.clone()).collect();
                        logbook::log_merge_batch("repo", &names, timer.elapsed());
                    }
                    landed
                };
            } else if cli.repos {
                eprintln!(
                    ">>> Warning: --repos is set; the following package(s) were not \
                    found in official repos and will be skipped (AUR was not searched):"
                );
                for m in &missing {
                    eprintln!("    {}", m);
                }

                if official_infos.is_empty() {
                    eprintln!(">>> Error: no requested packages were found in official repos.");
                    std::process::exit(1);
                }

                print_emerge_plan(&official_infos, cli.tree, cli.deep, &target_pkgs);
                if cli.pretend {
                    // Not everything resolved -- exit non-zero for scripts.
                    std::process::exit(1);
                }
                if !confirm_merge(cli.ask) {
                    return Ok(());
                }
                print_emerge_emerging(&official_infos);

                let official_names: Vec<String> = official_infos
                    .iter()
                    .map(|p| {
                        if p.repo.is_empty() || p.repo == "aur" || p.repo == "abs" {
                            p.name.clone()
                        } else {
                            format!("{}/{}", p.repo, p.name)
                        }
                    })
                    .collect();
                let timer = logbook::Timer::start();
                let world_snapshot = world_set::world_installed_snapshot();
                let (off_success, landed_names) = repo_install_landed_opts(
                    &official_names,
                    cli.oneshot,
                    cli.nodeps,
                    cli.onlydeps,
                );
                world_set::reconcile_world_after_install(&world_snapshot);
                installed_infos = if off_success {
                    logbook::log_merge_batch("repo", &official_names, timer.elapsed());
                    official_infos
                } else {
                    let landed: Vec<PkgInfo> = official_infos
                        .into_iter()
                        .filter(|p| {
                            landed_names
                                .iter()
                                .any(|n| n.split('/').next_back().unwrap_or(n) == p.name)
                        })
                        .collect();
                    if !landed.is_empty() {
                        let names: Vec<String> = landed.iter().map(|p| p.name.clone()).collect();
                        logbook::log_merge_batch("repo", &names, timer.elapsed());
                    }
                    landed
                };
                success = false; // partial success overall
            } else if official_infos.is_empty() {
                println!(
                    ">>> Not found in official repos. Searching AUR for '{}'...",
                    missing.join(", ")
                );
                let (pkg_infos, missing_aur) = resolve_aur_split(&missing);
                not_found = missing_aur;
                if pkg_infos.is_empty() {
                    eprintln!(
                        ">>> Error: none of the requested package(s) were found in official repos or the AUR:"
                    );
                    for m in &not_found {
                        eprintln!("    {}", m);
                        packages::print_similar_names(m);
                    }
                    std::process::exit(1);
                }
                print_emerge_plan(&pkg_infos, cli.tree, cli.deep, &target_pkgs);
                if cli.pretend {
                    return Ok(());
                }
                if !confirm_merge(cli.ask) {
                    return Ok(());
                }
                print_emerge_emerging(&pkg_infos);
                let found_names: Vec<String> = pkg_infos.iter().map(|p| p.name.clone()).collect();
                scan_aur_pkgbuilds_or_abort(&found_names);
                success = aur_install(
                    &found_names,
                    false,
                    ask_pkgs,
                    cli.oneshot,
                    cli.skippgp,
                    cli.edit,
                    cli.no_sandbox,
                    cli.skip_srcinfo_regen,
                    cli.unshare_net_build,
                    cli.pkgbuild_view,
                );
                if success {
                    installed_infos = pkg_infos;
                }
            } else {
                // Mixed: official + AUR.
                println!(
                    ">>> Not found in official repos: '{}'. Searching AUR...",
                    missing.join(", ")
                );
                let (aur_infos, missing_aur) = resolve_aur_split(&missing);
                not_found = missing_aur;
                let mut all_infos = official_infos.clone();
                all_infos.extend(aur_infos.clone());
                if all_infos.is_empty() {
                    eprintln!(
                        ">>> Error: none of the requested package(s) were found in official repos or the AUR:"
                    );
                    for m in &not_found {
                        eprintln!("    {}", m);
                        packages::print_similar_names(m);
                    }
                    std::process::exit(1);
                }
                // Mask lockdown on the full plan (targets + deps), before
                // any ask/confirm and before the helper is started.
                if !mask::allow_plan(all_infos.iter().map(|p| {
                    (
                        p.name.as_str(),
                        if p.repo.is_empty() || p.repo == "aur" || p.repo == "abs" {
                            None
                        } else {
                            Some(p.repo.as_str())
                        },
                    )
                })) {
                    std::process::exit(1);
                }

                print_emerge_plan(&all_infos, cli.tree, cli.deep, &target_pkgs);
                if cli.pretend {
                    return Ok(());
                }
                if !confirm_merge(cli.ask) {
                    return Ok(());
                }
                print_emerge_emerging(&all_infos);

                let official_names: Vec<String> = official_infos
                    .iter()
                    .map(|p| {
                        if p.repo.is_empty() || p.repo == "aur" || p.repo == "abs" {
                            p.name.clone()
                        } else {
                            format!("{}/{}", p.repo, p.name)
                        }
                    })
                    .collect();
                let timer = logbook::Timer::start();
                let world_snapshot = world_set::world_installed_snapshot();
                let (ok, landed_names) = repo_install_landed_opts(
                    &official_names,
                    cli.oneshot,
                    cli.nodeps,
                    cli.onlydeps,
                );
                success = ok;
                world_set::reconcile_world_after_install(&world_snapshot);
                if success {
                    if !official_names.is_empty() {
                        logbook::log_merge_batch("repo", &official_names, timer.elapsed());
                    }
                    installed_infos.extend(official_infos);
                } else {
                    let landed: Vec<PkgInfo> = official_infos
                        .into_iter()
                        .filter(|p| {
                            landed_names
                                .iter()
                                .any(|n| n.split('/').next_back().unwrap_or(n) == p.name)
                        })
                        .collect();
                    if !landed.is_empty() {
                        let names: Vec<String> = landed.iter().map(|p| p.name.clone()).collect();
                        logbook::log_merge_batch("repo", &names, timer.elapsed());
                    }
                    installed_infos.extend(landed);
                }

                if !aur_infos.is_empty() {
                    let aur_found_names: Vec<String> =
                        aur_infos.iter().map(|p| p.name.clone()).collect();
                    scan_aur_pkgbuilds_or_abort(&aur_found_names);
                    let aur_success = aur_install(
                        &aur_found_names,
                        false,
                        ask_pkgs,
                        cli.oneshot,
                        cli.skippgp,
                        cli.edit,
                        cli.no_sandbox,
                        cli.skip_srcinfo_regen,
                        cli.unshare_net_build,
                        cli.pkgbuild_view,
                    );
                    if aur_success {
                        installed_infos.extend(aur_infos);
                    } else {
                        success = false;
                    }
                }
            }
        }

        progress::finish();

        if !not_found.is_empty() {
            eprintln!();
            eprintln!(
                ">>> Warning: the following package(s) were not found anywhere (official repos or AUR) and were skipped:"
            );
            for m in &not_found {
                eprintln!("    {}", m);
                packages::print_similar_names(m);
                runtime::record_failure(m, "not found in official repos or the AUR");
            }
            success = false;
        }

        if !cli.pretend {
            if !installed_infos.is_empty() {
                refresh_installed_versions(&mut installed_infos);
                print_emerge_completed(&installed_infos);
            }

            // -F / -B: no install → no world / auto-clean.
            if !cli.oneshot && !runtime::get().fetch_all && !runtime::get().buildpkgonly {
                if cli.abs || pure_abs {
                    if success {
                        println!("{} Auto-cleaning packages...", ">>>".t_green().bold());
                        let abs_names = if cli.abs { &target_pkgs } else { &abs_pkgs };
                        mark_asexplicit(abs_names);
                        if let Err(e) = add_to_world_set(abs_names, Some("abs")) {
                            eprintln!(
                                ">>> Warning: package(s) built but world was not updated: {:#}",
                                e
                            );
                        }
                    }
                } else if !installed_infos.is_empty() {
                    println!("{} Auto-cleaning packages...", ">>>".t_green().bold());
                    // world only gets explicitly requested names.
                    let target_bare: HashSet<String> = target_pkgs
                        .iter()
                        .map(|p| p.split('/').next_back().unwrap_or(p).to_string())
                        .collect();
                    let explicit_infos: Vec<&PkgInfo> = installed_infos
                        .iter()
                        .filter(|p| target_bare.contains(&p.name))
                        .collect();
                    let abs_names: Vec<String> = explicit_infos
                        .iter()
                        .filter(|p| p.repo == "abs")
                        .map(|p| p.name.clone())
                        .collect();
                    let aur_names: Vec<String> = explicit_infos
                        .iter()
                        .filter(|p| p.repo == "aur")
                        .map(|p| p.name.clone())
                        .collect();
                    let official_names: Vec<String> = explicit_infos
                        .iter()
                        .filter(|p| p.repo != "aur" && p.repo != "abs")
                        .map(|p| p.name.clone())
                        .collect();
                    // One world write for official + aur + abs (single message).
                    if let Err(e) = world_set::add_to_world_groups(&[
                        (&official_names, None),
                        (&aur_names, Some("aur")),
                        (&abs_names, Some("abs")),
                    ]) {
                        eprintln!(
                            ">>> Warning: package(s) installed but world was not updated: {:#}",
                            e
                        );
                    }
                    // Sets invoked as @name stay in world so their members
                    // remain depclean-protected until dropped from the set.
                    if !custom_set_names.is_empty()
                        && let Err(e) = world_set::register_sets_in_world(&custom_set_names)
                    {
                        eprintln!(
                            ">>> Warning: set(s) installed but not recorded in world: {:#}",
                            e
                        );
                    }
                    if !aur_names.is_empty() {
                        mark_asexplicit(&aur_names);
                    }
                    if !abs_names.is_empty() {
                        mark_asexplicit(&abs_names);
                    }

                    // Transitive deps → asdeps so depclean can see them.
                    let dep_only_names: Vec<String> = installed_infos
                        .iter()
                        .filter(|p| !target_bare.contains(&p.name))
                        .map(|p| p.name.clone())
                        .collect();
                    if !dep_only_names.is_empty() {
                        mark_asdeps(&dep_only_names);
                    }
                }
                // Split-package siblings (zrok-agent, ...) -> deps.
                packages::demote_split_siblings(&target_pkgs);
            }

            if !success {
                eprintln!(
                    "{} not all requested packages were installed successfully.",
                    ">>> Warning:".t_yellow().bold()
                );
                save_failed_resume(&cli);
                if runtime::any_failures() {
                    // main() prints the summary and exits non-zero.
                    return Ok(());
                }
                std::process::exit(1);
            } else {
                clear_resume_state();
                let new_names: Vec<String> = installed_infos
                    .iter()
                    .filter(|p| p.status == "N")
                    .map(|p| p.name.clone())
                    .collect();
                if !new_names.is_empty() && !cli.oneshot {
                    save_last_action_with(
                        LastAction::Install,
                        &new_names,
                        &conflict::take_removed(),
                    );
                }
            }
        }
    }

    // After named pkgs: provision remaining world misses.
    if provision_after_install && !cli.pretend {
        println!();
        if !provision_from_world_set(
            cli.pretend,
            cli.ask,
            cli.verbose,
            cli.err_install,
            cli.no_sandbox,
            cli.skip_srcinfo_regen,
            cli.unshare_net_build,
        )? {
            eprintln!(">>> Warning: not everything from world installed successfully.");
            std::process::exit(1);
        }
    }

    Ok(())
}

#[cfg(test)]
mod bare_update_tests {
    use super::is_bare_update;

    #[test]
    fn only_a_target_or_world_makes_u_do_something() {
        assert!(is_bare_update(true, false)); // emerge -u
        assert!(!is_bare_update(true, true)); // emerge -u @world
        assert!(!is_bare_update(false, false)); // emerge -u pkg / @system / @set
        assert!(!is_bare_update(false, true)); // emerge -u @world pkg
    }
}

#[cfg(test)]
mod action_priority_tests {
    use super::*;

    #[test]
    fn long_flags_keep_argv_order() {
        let argv = vec!["emerge".into(), "--depclean".into(), "--update".into()];
        let active = vec![ActionKind::Update, ActionKind::Depclean];
        assert_eq!(
            actions_in_argv_order(&argv, &active),
            vec![ActionKind::Depclean, ActionKind::Update]
        );
    }

    #[test]
    fn short_cluster_left_to_right() {
        let active = vec![ActionKind::Update, ActionKind::Depclean];
        assert_eq!(
            actions_in_argv_order(&["emerge".into(), "-uc".into()], &active),
            vec![ActionKind::Update, ActionKind::Depclean]
        );
        assert_eq!(
            actions_in_argv_order(&["emerge".into(), "-cu".into()], &active),
            vec![ActionKind::Depclean, ActionKind::Update]
        );
    }

    #[test]
    fn scan_not_listed_beside_usepkgbuild() {
        let cli = Cli::parse_from(["emerge", "--usepkgbuild", "/tmp/pkg", "--scan"]);
        let active = active_actions(&cli);
        assert!(active.contains(&ActionKind::UsePkgbuild));
        assert!(!active.contains(&ActionKind::Scan));
    }

    #[test]
    fn usepkg_is_one_action_and_takes_many_files() {
        let cli = Cli::parse_from([
            "emerge",
            "--usepkg",
            "/tmp/a.pkg.tar.zst",
            "/tmp/b.pkg.tar.zst",
        ]);
        let active = active_actions(&cli);
        assert!(active.contains(&ActionKind::UsePkg));
        assert_eq!(active.len(), 1);
        assert_eq!(cli.usepkg, vec!["/tmp/a.pkg.tar.zst", "/tmp/b.pkg.tar.zst"]);
        assert!(cli.packages.is_empty());

        // Same action name in argv order + one action only (multiple
        // actions must still error through the normal path).
        let argv: Vec<String> = ["emerge", "--usepkg", "/tmp/a.pkg.tar.zst"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            actions_in_argv_order(&argv, &active_actions(&Cli::parse_from(&argv))),
            vec![ActionKind::UsePkg]
        );
    }

    #[test]
    fn order_follows_argv_not_field_order() {
        let active = vec![ActionKind::Search, ActionKind::Depclean, ActionKind::Update];
        let argv: Vec<String> = ["emerge", "-c", "--update", "-s"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            actions_in_argv_order(&argv, &active),
            vec![ActionKind::Depclean, ActionKind::Update, ActionKind::Search]
        );
    }

    #[test]
    fn multiple_actions_text_matches_portage() {
        assert_eq!(
            multiple_actions_message(ActionKind::Search, ActionKind::Depclean),
            "\n!!! Multiple actions requested... Please choose one only.\n!!! 'search' or 'depclean'\n\n"
        );
        assert_eq!(ActionKind::News.portage_name(), "check-news");
    }
}

#[cfg(test)]
mod dummy_flag_tests {
    use super::dummy_flags_in;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn typed_dummy_flags_are_listed_once_as_typed() {
        let argv = v(&[
            "emerge",
            "-uatN",
            "--emptytree",
            "--newuse",
            "--backtrack=30",
            "foo",
        ]);
        assert_eq!(
            dummy_flags_in(&argv),
            v(&["-N", "--emptytree", "--newuse", "--backtrack"])
        );
    }

    #[test]
    fn real_flags_and_args_after_double_dash_are_not_dummies() {
        assert!(dummy_flags_in(&v(&["emerge", "-uat", "--quiet-build=y", "--", "-N"])).is_empty());
    }
}
