//! Direct AUR interaction: git-clones a package's AUR repo and reads its
//! `.SRCINFO` for dependencies, replacing the `aura -A` build/install
//! path (see `packages::aur_install` / `resolve_and_build_aur`).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub(crate) const AUR_BASE_URL: &str = "https://aur.archlinux.org";
const AUR_RPC_INFO_URL: &str = "https://aur.archlinux.org/rpc/v5/info";
const AUR_RPC_SEARCH_URL: &str = "https://aur.archlinux.org/rpc/v5/search";
pub(crate) const GIT_BIN: &str = "/usr/bin/git";
/// AUR RPC caps `arg[]=` batches; stay comfortably under it.
const RPC_INFO_BATCH: usize = 100;

/// Subset of the AUR RPC v5 `info`/`search` response fields this tool
/// actually uses -- replaces parsing `aura -Ai`/`aura -As` stdout.
#[derive(Debug, Clone)]
pub(crate) struct AurPkgInfo {
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) description: String,
    pub(crate) pkgbase: String,
    pub(crate) num_votes: i64,
    pub(crate) popularity: f64,
    /// `OutOfDate` is `null` or a unix timestamp in the RPC response --
    /// collapsed to a bool here, callers don't need the flag date.
    pub(crate) out_of_date: bool,
    pub(crate) maintainer: Option<String>,
    pub(crate) url: String,
    pub(crate) license: String,
    pub(crate) depends: String,
    pub(crate) makedepends: String,
    pub(crate) provides: String,
    pub(crate) conflicts: String,
    /// Unix LastModified from RPC (0 if unknown).
    pub(crate) last_modified: i64,
}

/// Refresh an existing shallow clone in place: `git fetch` + hard reset
/// to the remote tip. Returns `true` when the tree is usable.
fn update_existing_clone(target: &Path) -> bool {
    if !target.join(".git").exists() {
        return false;
    }
    // Fetch the tip of the default remote branch (AUR is single-branch).
    let fetch_ok = Command::new(GIT_BIN).env("GIT_TERMINAL_PROMPT", "0")
        .args(["fetch", "--depth=1", "--quiet", "origin"])
        .current_dir(target)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !fetch_ok {
        return false;
    }
    // Prefer FETCH_HEAD (what we just fetched); fall back to origin/HEAD.
    let reset = Command::new(GIT_BIN).env("GIT_TERMINAL_PROMPT", "0")
        .args(["reset", "--hard", "--quiet", "FETCH_HEAD"])
        .current_dir(target)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !reset {
        let _ = Command::new(GIT_BIN).env("GIT_TERMINAL_PROMPT", "0")
            .args(["reset", "--hard", "--quiet", "origin/HEAD"])
            .current_dir(target)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    // Drop leftover untracked build artifacts from a previous run.
    let _ = Command::new(GIT_BIN).env("GIT_TERMINAL_PROMPT", "0")
        .args(["clean", "-fdx", "--quiet"])
        .current_dir(target)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    target.join("PKGBUILD").is_file()
}

/// Shallow-clones `<AUR_BASE_URL>/<pkgbase>.git` into `dest_root/<pkgbase>`,
/// or refreshes an existing checkout (persistent cache across runs).
/// Returns `None` on any git failure (network or nonexistent pkgbase --
/// not distinguished, callers fall back to an RPC lookup either way).
pub(crate) fn clone_repo(pkgbase: &str, dest_root: &Path) -> Option<PathBuf> {
    // `pkgbase` can come from the AUR RPC (untrusted, see lookup_pkgbase).
    // Same guard class as the ABS clone path: path separators or a
    // leading dot would clone (and `git clean -fdx`) outside the build
    // cache, and then build_with_sandbox would bind that escaped dir as
    // its only writable location.
    if pkgbase.is_empty()
        || pkgbase.starts_with('.')
        || pkgbase.contains('/')
        || pkgbase.contains('\\')
        || pkgbase.contains("..")
    {
        eprintln!(
            ">>> Warning: suspicious AUR pkgbase '{}', not cloning.",
            pkgbase
        );
        return None;
    }
    let url = format!("{}/{}.git", AUR_BASE_URL, pkgbase);
    let target = dest_root.join(pkgbase);

    // Persistent cache: reuse a previous checkout when possible.
    if target.exists() {
        if update_existing_clone(&target) {
            return Some(target);
        }
        // Broken/partial tree from a crashed run -- wipe and re-clone.
        let _ = std::fs::remove_dir_all(&target);
    }

    let output = Command::new(GIT_BIN).env("GIT_TERMINAL_PROMPT", "0")
        .args(["clone", "--depth=1", "--quiet", &url])
        .arg(&target)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output();
    let ok = match &output {
        Ok(o) => o.status.success(),
        Err(_) => false,
    };
    if !ok {
        // Surface git's stderr (quietly) so a network/TLS failure isn't
        // indistinguishable from a plain "repository not found".
        if let Ok(o) = &output {
            let stderr = String::from_utf8_lossy(&o.stderr);
            let stderr = stderr.trim();
            if !stderr.is_empty() && !stderr.contains("Repository not found") {
                eprintln!(">>> Note: git clone of '{}' failed: {}", pkgbase, stderr);
            }
        }
        return None;
    }
    // AUR's git backend "clones" successfully (exit 0) even for a name
    // never pushed as a package -- an empty repo, no PKGBUILD. Treat that
    // as "doesn't exist" instead of a confusing failure downstream.

    if !target.join("PKGBUILD").is_file() {
        let _ = std::fs::remove_dir_all(&target);
        return None;
    }
    Some(target)
}

/// Looks up a package name's real `pkgbase` via the AUR RPC -- needed
/// for split packages, where the name (e.g. `gcc6-libs`) isn't the git
/// repo name (`gcc6`). `None` on failure or if the name doesn't exist.
pub(crate) fn lookup_pkgbase(pkg: &str) -> Option<String> {
    let url = format!(
        "{}?v=5&type=info&arg[]={}",
        AUR_RPC_INFO_URL,
        urlencode(pkg)
    );
    let body = crate::http::get(&url, 10)?;
    extract_json_string_field(&body, "PackageBase")
}

/// Batched AUR RPC `info` lookup, chunked at `RPC_INFO_BATCH` names per
/// call (the RPC caps `arg[]=` params). A failed chunk is silently
/// skipped; callers treat a missing name as "not found"/"skip".
pub(crate) fn rpc_info(names: &[String]) -> Vec<AurPkgInfo> {
    let mut out = Vec::new();
    for chunk in names.chunks(RPC_INFO_BATCH) {
        let mut url = format!("{}?v=5&type=info", AUR_RPC_INFO_URL);
        for n in chunk {
            url.push_str("&arg[]=");
            url.push_str(&urlencode(n));
        }
        let Some(body) = http_get(&url) else { continue };
        out.extend(parse_pkg_results(&body));
    }
    out
}

/// AUR RPC `search`, by name (`by_desc = false`) or name+description
/// (`by_desc = true`). Always returns a Vec, empty on no-match or
/// failure -- callers don't need to tell those apart.
pub(crate) fn rpc_search(term: &str, by_desc: bool) -> Vec<AurPkgInfo> {
    let by = if by_desc { "name-desc" } else { "name" };
    let url = format!("{}/{}?v=5&by={}", AUR_RPC_SEARCH_URL, urlencode(term), by);
    match http_get(&url) {
        Some(body) => parse_pkg_results(&body),
        None => Vec::new(),
    }
}

fn http_get(url: &str) -> Option<String> {
    crate::http::get(url, 10)
}

/// Resolves a requested package name to (clone directory, real pkgbase).
/// Tries a direct clone first (the common case, name == pkgbase), and
/// only falls back to an RPC lookup for split-package child names.
pub(crate) fn clone_or_resolve(pkg: &str, dest_root: &Path) -> Option<(PathBuf, String)> {
    if let Some(dir) = clone_repo(pkg, dest_root) {
        return Some((dir, pkg.to_string()));
    }
    let pkgbase = lookup_pkgbase(pkg)?;
    if pkgbase == pkg {
        // Already tried this name above -- a real failure, not a
        // split-package mismatch, so retrying won't help.
        return None;
    }
    let dir = clone_repo(&pkgbase, dest_root)?;
    Some((dir, pkgbase))
}

/// Minimal `.SRCINFO` reader: sums `depends`/`makedepends`/`checkdepends`
/// (bare + `_<current_arch>` variants) across all sections, strips version
/// constraints (`foo>=1.2` -> `foo`), dedupes. Other arches' suffixes are
pub(crate) fn srcinfo_dependencies(path: &Path, current_arch: &str) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut out = Vec::new();
    for line in text.lines() {
        let Some((key, value)) = line.trim().split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        let base_key = key.split('_').next().unwrap_or(key);
        if !matches!(base_key, "depends" | "makedepends" | "checkdepends") {
            continue;
        }
        // Bare key, or arch-suffixed for this machine only (e.g. accept
        // "depends_x86_64" when current_arch == "x86_64", skip others).
        if key != base_key && key != format!("{base_key}_{current_arch}") {
            continue;
        }
        let bare = value.split(['<', '>', '=']).next().unwrap_or(value).trim();
        if !bare.is_empty() {
            out.push(bare.to_string());
        }
    }
    out.sort();
    out.dedup();
    Some(out)
}

/// The `pkgbase = ...` value declared in a `.SRCINFO` file, if present.
pub(crate) fn srcinfo_pkgbase(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines().find_map(|l| {
        let (key, value) = l.trim().split_once('=')?;
        (key.trim() == "pkgbase").then(|| value.trim().to_string())
    })
}

/// `[epoch:]pkgver-pkgrel` from a `.SRCINFO`. Static text; for VCS
/// packages the real version only appears after `pkgver()` runs.
pub(crate) fn srcinfo_version(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let (mut epoch, mut ver, mut rel) = (None, None, None);
    for l in text.lines() {
        let Some((k, v)) = l.trim().split_once('=') else {
            continue;
        };
        let v = v.trim().to_string();
        match k.trim() {
            "epoch" if epoch.is_none() => epoch = Some(v),
            "pkgver" if ver.is_none() => ver = Some(v),
            "pkgrel" if rel.is_none() => rel = Some(v),
            _ => {}
        }
    }
    let ver = ver?;
    let mut out = String::new();
    if let Some(e) = epoch.filter(|e| e != "0" && !e.is_empty()) {
        out.push_str(&e);
        out.push(':');
    }
    out.push_str(&ver);
    if let Some(r) = rel {
        out.push('-');
        out.push_str(&r);
    }
    Some(out)
}

/// Every `pkgname = ...` value in a `.SRCINFO` file - usually one, but
/// several for a split package. Used by `--usepkgbuild` to record
/// world entries after a local build (no AUR/ABS resolution step
pub(crate) fn srcinfo_pkgnames(path: &Path) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(path).ok()?;
    let names: Vec<String> = text
        .lines()
        .filter_map(|l| {
            let (key, value) = l.trim().split_once('=')?;
            (key.trim() == "pkgname").then(|| value.trim().to_string())
        })
        .filter(|n| !n.is_empty())
        .collect();
    if names.is_empty() { None } else { Some(names) }
}

fn urlencode(s: &str) -> String {
    // Minimal on purpose: AUR names only use alnum + -_.@+, none of
    // which need escaping in a query string.
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@' | '+') {
                c.to_string()
            } else {
                format!("%{:02X}", c as u32)
            }
        })
        .collect()
}

/// Parses the `"results":[...]` array of an AUR RPC response into
/// `AurPkgInfo`s. Skips objects missing `Name` (hand-rolled parsing,
/// not a real JSON parser -- bail per-object rather than guess).
fn parse_pkg_results(json: &str) -> Vec<AurPkgInfo> {
    let Some(array_body) = extract_results_array(json) else {
        return Vec::new();
    };
    split_json_objects(array_body)
        .into_iter()
        .filter_map(|obj| {
            let name = extract_json_string_field(obj, "Name")?;
            let version = extract_json_string_field(obj, "Version").unwrap_or_default();
            let description = extract_json_string_field(obj, "Description").unwrap_or_default();
            let pkgbase =
                extract_json_string_field(obj, "PackageBase").unwrap_or_else(|| name.clone());
            let num_votes = extract_json_number_field(obj, "NumVotes").unwrap_or(0.0) as i64;
            let popularity = extract_json_number_field(obj, "Popularity").unwrap_or(0.0);
            let out_of_date = extract_json_raw_field(obj, "OutOfDate")
                .map(|v| v.trim() != "null")
                .unwrap_or(false);
            let maintainer = extract_json_string_field(obj, "Maintainer");
            let url = extract_json_string_field(obj, "URL").unwrap_or_default();
            // License is often a JSON array; fall back to empty.
            let license = extract_json_string_field(obj, "License")
                .or_else(|| extract_json_array_join(obj, "License"))
                .unwrap_or_default();
            let depends = extract_json_array_join(obj, "Depends").unwrap_or_default();
            let makedepends = extract_json_array_join(obj, "MakeDepends").unwrap_or_default();
            let provides = extract_json_array_join(obj, "Provides").unwrap_or_default();
            let conflicts = extract_json_array_join(obj, "Conflicts").unwrap_or_default();
            let last_modified =
                extract_json_number_field(obj, "LastModified").unwrap_or(0.0) as i64;
            Some(AurPkgInfo {
                name,
                version,
                description,
                pkgbase,
                num_votes,
                popularity,
                out_of_date,
                maintainer,
                url,
                license,
                depends,
                makedepends,
                provides,
                conflicts,
                last_modified,
            })
        })
        .collect()
}

/// Slices out the contents between the `[` and matching `]` of the
/// top-level `"results":` array, ignoring brackets inside string values.
pub(crate) fn extract_results_array(json: &str) -> Option<&str> {
    let key = "\"results\":";
    let start = json.find(key)? + key.len();
    let rest = &json[start..];
    let open = rest.find('[')?;
    let bytes = rest.as_bytes();
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate().skip(open) {
        let c = b as char;
        if in_string {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&rest[open + 1..i]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Splits a JSON array's inner content (as returned by
/// `extract_results_array`) into its top-level `{...}` object substrings,
/// respecting nested braces and braces inside strings.
pub(crate) fn split_json_objects(array_body: &str) -> Vec<&str> {
    let bytes = array_body.as_bytes();
    let mut objs = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        let c = b as char;
        if in_string {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '{' => {
                if depth == 0 {
                    start = i;
                }
                depth += 1;
            }
            '}' => {
                depth -= 1;
                if depth == 0 {
                    objs.push(&array_body[start..=i]);
                }
            }
            _ => {}
        }
    }
    objs
}

/// Extracts a bare (unquoted) numeric field value, e.g. `"NumVotes":42`.
fn extract_json_number_field(json: &str, field: &str) -> Option<f64> {
    let needle = format!("\"{}\":", field);
    let start = json.find(&needle)? + needle.len();
    let tail = json[start..].trim_start();
    let end = tail.find([',', '}']).unwrap_or(tail.len());
    tail[..end].trim().parse().ok()
}

/// Extracts a field's raw value slice (e.g. `null` or `1700000000` for
/// `OutOfDate`) -- enough to tell "null" from "set" without knowing the type.
fn extract_json_raw_field(json: &str, field: &str) -> Option<String> {
    let needle = format!("\"{}\":", field);
    let start = json.find(&needle)? + needle.len();
    let tail = &json[start..];
    let end = tail.find([',', '}']).unwrap_or(tail.len());
    Some(tail[..end].trim().to_string())
}

/// Extracts a `"Field":"value"` string from a flat JSON blob without a
/// JSON dependency. Honors `\"`/`\\` escapes. `null` is treated as absent.
pub(crate) fn extract_json_string_field(json: &str, field: &str) -> Option<String> {
    let needle = format!("\"{}\":", field);
    let start = json.find(&needle)? + needle.len();
    let tail = json[start..].trim_start();
    if tail.starts_with("null") {
        return None;
    }
    let tail = tail.strip_prefix('"')?;
    let bytes = tail.as_bytes();
    let mut end = None;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        let c = b as char;
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' => escaped = true,
            '"' => {
                end = Some(i);
                break;
            }
            _ => {}
        }
    }
    let raw = &tail[..end?];
    Some(decode_entities_json(raw))
}

/// Join a JSON string array field: `"License":["MIT","GPL"]`  `MIT GPL`.
fn extract_json_array_join(json: &str, field: &str) -> Option<String> {
    let needle = format!("\"{}\":", field);
    let start = json.find(&needle)? + needle.len();
    let tail = json[start..].trim_start();
    if !tail.starts_with('[') {
        return None;
    }
    let end = tail.find(']')?;
    let body = &tail[1..end];
    let parts: Vec<String> = body
        .split(',')
        .filter_map(|s| {
            let s = s.trim().trim_matches('"');
            if s.is_empty() {
                None
            } else {
                Some(s.to_string())
            }
        })
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

/// Decodes the JSON escapes the AUR RPC actually emits (`\" \\ \/ \n \t
/// \uXXXX`) -- not a general decoder, just enough for this data.
fn decode_entities_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('/') => out.push('/'),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('u') => {
                let hex: String = chars.by_ref().take(4).collect();
                if let Ok(cp) = u32::from_str_radix(&hex, 16)
                    && let Some(ch) = char::from_u32(cp)
                {
                    out.push(ch);
                }
            }
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srcinfo_dependencies_sums_strips_versions_and_dedupes() {
        let dir = std::env::temp_dir().join(format!("aur-srcinfo-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".SRCINFO");
        std::fs::write(
            &path,
            "pkgbase = foo\n\tpkgver = 1.0\n\tmakedepends = cmake\n\tdepends = glibc>=2.38\n\npkgname = foo\n\tdepends = zlib\n\tdepends = glibc\n",
        )
        .unwrap();
        let deps = srcinfo_dependencies(&path, "x86_64").unwrap();
        assert_eq!(deps, vec!["cmake", "glibc", "zlib"]);
        assert_eq!(srcinfo_pkgbase(&path), Some("foo".to_string()));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn srcinfo_dependencies_includes_current_arch_suffix_only() {
        let dir = std::env::temp_dir().join(format!("aur-srcinfo-arch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".SRCINFO");
        std::fs::write(
            &path,
            "pkgbase = foo\n\tdepends = glibc\n\tdepends_x86_64 = lib32-glibc\n\tdepends_aarch64 = some-aarch64-only-lib\n",
        )
        .unwrap();
        let deps = srcinfo_dependencies(&path, "x86_64").unwrap();
        assert_eq!(deps, vec!["glibc", "lib32-glibc"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn srcinfo_dependencies_empty_file_is_some_empty() {
        let dir = std::env::temp_dir().join(format!("aur-srcinfo-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".SRCINFO");
        std::fs::write(&path, "pkgbase = bare\n\tpkgver = 1.0\n").unwrap();
        assert_eq!(srcinfo_dependencies(&path, "x86_64"), Some(Vec::new()));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn srcinfo_dependencies_missing_file_is_none() {
        let path = Path::new("/nonexistent/definitely/.SRCINFO");
        assert_eq!(srcinfo_dependencies(path, "x86_64"), None);
    }

    #[test]
    fn extract_json_string_field_finds_value() {
        let json = r#"{"results":[{"Name":"foo","PackageBase":"foo-base"}]}"#;
        assert_eq!(
            extract_json_string_field(json, "PackageBase"),
            Some("foo-base".to_string())
        );
    }

    #[test]
    fn extract_json_string_field_missing_is_none() {
        let json = r#"{"results":[]}"#;
        assert_eq!(extract_json_string_field(json, "PackageBase"), None);
    }

    #[test]
    fn extract_json_string_field_handles_escaped_quotes() {
        let json = r#"{"Description":"A \"quoted\" word, and a slash \/ too"}"#;
        assert_eq!(
            extract_json_string_field(json, "Description"),
            Some("A \"quoted\" word, and a slash / too".to_string())
        );
    }

    #[test]
    fn extract_json_string_field_null_is_none() {
        let json = r#"{"Maintainer":null}"#;
        assert_eq!(extract_json_string_field(json, "Maintainer"), None);
    }

    #[test]
    fn parse_pkg_results_multiple_objects() {
        let json = r#"{"resultcount":2,"results":[
            {"Name":"foo","Version":"1.0-1","PackageBase":"foo","Description":"the foo pkg","NumVotes":10,"Popularity":1.5,"OutOfDate":null,"Maintainer":"alice"},
            {"Name":"bar","Version":"2.0-1","PackageBase":"bar-base","Description":"has a \"quote\"","NumVotes":0,"Popularity":0.0,"OutOfDate":1700000000,"Maintainer":null}
        ],"type":"search"}"#;
        let results = parse_pkg_results(json);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].name, "foo");
        assert_eq!(results[0].version, "1.0-1");
        assert_eq!(results[0].num_votes, 10);
        assert!(!results[0].out_of_date);
        assert_eq!(results[0].maintainer, Some("alice".to_string()));
        assert_eq!(results[1].pkgbase, "bar-base");
        assert_eq!(results[1].description, "has a \"quote\"");
        assert!(results[1].out_of_date);
        assert_eq!(results[1].maintainer, None);
    }

    #[test]
    fn parse_pkg_results_empty_array() {
        let json = r#"{"resultcount":0,"results":[],"type":"search"}"#;
        assert!(parse_pkg_results(json).is_empty());
    }
}
