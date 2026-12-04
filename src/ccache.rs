//! Persistent compiler caches (ccache, sccache) for the sandboxed build.
//!
//! The sandbox starts from a clean environment and an empty tmpfs `$HOME`,
//! so a cache configured on the host was invisible to `build()` and every
//! build started cold. When the user has asked for a compiler cache, a
//! cache directory is bound into the sandbox and the variables it needs
//! are passed on.
//!
//! One cache per *source* (`aur`, `abs`, `local`), never one shared by
//! everything: a build can write anything into the cache it is given, and
//! a cached object is trusted by later builds that hit it. Keeping AUR
//! builds apart from ABS and local ones means a hostile PKGBUILD can only
//! poison the cache of other AUR builds. The directories live under
//! `<cache root>/compiler-cache/<source>/{ccache,sccache}`, mode 0700.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// What `sandboxed_makepkg` adds for the caches.
#[derive(Default)]
pub(crate) struct CacheEnv {
    /// `--setenv` pairs.
    pub(crate) env: Vec<(String, String)>,
    /// Host directories bound read-write at the same path.
    pub(crate) rw_binds: Vec<PathBuf>,
}

/// Size / behaviour knobs of the tools that are passed through as they are.
/// Anything that points at a path or a program (`CCACHE_CONFIGPATH`,
/// `CCACHE_PREFIX`, `CCACHE_DIR`, …) is deliberately not on these lists.
const CCACHE_TUNING: &[&str] = &[
    "CCACHE_MAXSIZE",
    "CCACHE_MAXFILES",
    "CCACHE_COMPRESS",
    "CCACHE_COMPRESSLEVEL",
    "CCACHE_SLOPPINESS",
    "CCACHE_NOHASHDIR",
];
const SCCACHE_TUNING: &[&str] = &[
    "SCCACHE_CACHE_SIZE",
    "SCCACHE_IDLE_TIMEOUT",
    "SCCACHE_CACHE_COMPRESSION",
];

const CCACHE_BIN: &str = "/usr/bin/ccache";
const SCCACHE_BIN: &str = "/usr/bin/sccache";

/// The last `BUILDENV=(...)` of a makepkg.conf, as tokens. Only the
/// one-line form (what makepkg.conf ships) is understood.
pub(crate) fn buildenv_tokens(conf: &str) -> Option<Vec<String>> {
    let line = conf
        .lines()
        .map(str::trim_start)
        .rfind(|l| l.starts_with("BUILDENV="))?;
    let body = line.trim_start_matches("BUILDENV=");
    let body = body.split('#').next().unwrap_or("").trim();
    let body = body.strip_prefix('(').unwrap_or(body);
    let body = body.strip_suffix(')').unwrap_or(body);
    Some(body.split_whitespace().map(str::to_string).collect())
}

/// Is `name` on in a BUILDENV token list? The last mention wins and
/// `!name` is off, as in makepkg.
pub(crate) fn buildenv_has(tokens: &[String], name: &str) -> bool {
    let mut on = false;
    for t in tokens {
        if t == name {
            on = true;
        } else if t.strip_prefix('!') == Some(name) {
            on = false;
        }
    }
    on
}

/// `(<aura-emerge cache root>, aur|abs|local|other)` for a build
/// directory `<root>/build/<source>/<package>`.
pub(crate) fn source_of(build_dir: &Path) -> Option<(PathBuf, String)> {
    for a in build_dir.ancestors() {
        let is_build = a.file_name().and_then(|n| n.to_str()) == Some("build");
        let root = a.parent()?;
        if !is_build || root.file_name().and_then(|n| n.to_str()) != Some("aura-emerge") {
            continue;
        }
        let first = build_dir
            .strip_prefix(a)
            .ok()?
            .components()
            .next()?
            .as_os_str()
            .to_str()?
            .to_string();
        let source = match first.as_str() {
            "aur" | "abs" | "local" => first,
            _ => "other".to_string(),
        };
        return Some((root.to_path_buf(), source));
    }
    None
}

/// ccache is on in `make.conf`'s BUILDENV, or else in the system
/// makepkg.conf.
fn ccache_wanted() -> bool {
    // The generated override conf carries make.conf's BUILDENV, if it sets
    // one; otherwise the system makepkg.conf decides.
    let tokens: Option<Vec<String>> =
        crate::config::makepkg_override_conf(&crate::runtime::get().config)
            .and_then(|t| buildenv_tokens(&t))
            .or_else(|| {
                std::fs::read_to_string(crate::MAKEPKG_CONF_SYSTEM)
                    .ok()
                    .and_then(|t| buildenv_tokens(&t))
            });
    tokens.is_some_and(|t| buildenv_has(&t, "ccache"))
}

/// sccache is wanted when the host asks for it: `RUSTC_WRAPPER` names it,
/// or `SCCACHE_DIR` is set.
fn sccache_wanted() -> bool {
    let wrapper = std::env::var("RUSTC_WRAPPER").unwrap_or_default();
    Path::new(&wrapper).file_name().and_then(|n| n.to_str()) == Some("sccache")
        || std::env::var_os("SCCACHE_DIR").is_some()
}

/// Creates `p` (0700) unless something else, a symlink say, is in the way.
fn private_dir(p: &Path) -> bool {
    if std::fs::create_dir_all(p).is_err() {
        return false;
    }
    match std::fs::symlink_metadata(p) {
        Ok(md) if md.is_dir() => {}
        _ => return false,
    }
    let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700));
    true
}

fn pass_through(env: &mut Vec<(String, String)>, keys: &[&str]) {
    for k in keys {
        if let Some(v) = std::env::var_os(k).and_then(|v| v.into_string().ok()) {
            env.push(((*k).to_string(), v));
        }
    }
}

/// Binds and variables for the caches the user turned on; empty when none
/// is, when the tool is not installed, or when `build_dir` is not one of
/// our own build directories.
pub(crate) fn compiler_cache(build_dir: &Path) -> CacheEnv {
    let mut out = CacheEnv::default();
    let use_ccache = ccache_wanted() && Path::new(CCACHE_BIN).exists();
    let use_sccache = sccache_wanted() && Path::new(SCCACHE_BIN).exists();
    if !use_ccache && !use_sccache {
        return out;
    }
    let Some((root, source)) = source_of(build_dir) else {
        return out;
    };
    let base = root.join("compiler-cache").join(source);
    if use_ccache {
        let dir = base.join("ccache");
        if private_dir(&dir) {
            out.env
                .push(("CCACHE_DIR".to_string(), dir.to_string_lossy().to_string()));
            pass_through(&mut out.env, CCACHE_TUNING);
            out.rw_binds.push(dir);
        }
    }
    if use_sccache {
        let dir = base.join("sccache");
        if private_dir(&dir) {
            out.env
                .push(("SCCACHE_DIR".to_string(), dir.to_string_lossy().to_string()));
            pass_through(&mut out.env, SCCACHE_TUNING);
            pass_through(&mut out.env, &["RUSTC_WRAPPER"]);
            out.rw_binds.push(dir);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn buildenv_is_read_like_makepkg() {
        let conf = "BUILDENV=(!distcc color !ccache check !sign)\n#BUILDENV=(ccache)\n";
        let t = buildenv_tokens(conf).unwrap();
        assert_eq!(t, v(&["!distcc", "color", "!ccache", "check", "!sign"]));
        assert!(!buildenv_has(&t, "ccache"));
        assert!(buildenv_has(&t, "color"));
        // The last BUILDENV wins, a trailing comment is dropped.
        let t = buildenv_tokens("BUILDENV=(!ccache)\nBUILDENV=(ccache) # on\n").unwrap();
        assert!(buildenv_has(&t, "ccache"));
        // Last mention inside the array wins.
        assert!(buildenv_has(&v(&["!ccache", "ccache"]), "ccache"));
        assert!(!buildenv_has(&v(&["ccache", "!ccache"]), "ccache"));
        assert!(buildenv_tokens("CFLAGS=\"-O2\"\n").is_none());
    }

    #[test]
    fn build_dirs_map_to_their_source() {
        let r = PathBuf::from("/home/u/.cache/aura-emerge");
        for (dir, src) in [
            ("/home/u/.cache/aura-emerge/build/aur/foo", "aur"),
            ("/home/u/.cache/aura-emerge/build/abs/foo", "abs"),
            ("/home/u/.cache/aura-emerge/build/local/foo", "local"),
            ("/home/u/.cache/aura-emerge/build/weird/foo", "other"),
        ] {
            assert_eq!(
                source_of(Path::new(dir)),
                Some((r.clone(), src.to_string()))
            );
        }
        assert_eq!(source_of(Path::new("/tmp/foo")), None);
        assert_eq!(source_of(Path::new("/home/u/build/aur/foo")), None);
    }

    #[test]
    fn private_dir_is_0700_and_refuses_a_symlink() {
        let base = std::env::temp_dir().join(format!("ae-ccache-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let d = base.join("a/b");
        assert!(private_dir(&d));
        let mode = std::fs::metadata(&d).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        let link = base.join("link");
        std::os::unix::fs::symlink(&d, &link).unwrap();
        assert!(!private_dir(&link));
        let _ = std::fs::remove_dir_all(&base);
    }
}
