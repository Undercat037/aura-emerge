//! Root-side init service control (`svcctl`): enable / disable services
//! and sockets during a profile switch between init systems.
//!
//! Two tools are whitelisted (`systemctl`, `rc-update`); everything else
//! is plain symlink surgery under fixed `/etc` prefixes with names that
//! already passed `validate::unit_name` (one component, no path, no
//! option-looking shapes). A disable only ever removes a symlink, never
//! a real file.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Enable or disable `units` for `kind` (one of `validate::INIT_KINDS`).
pub(crate) fn ctl(enable: bool, kind: &str, units: &[String]) -> io::Result<()> {
    match kind {
        "systemd" => systemctl(enable, units),
        "openrc" => rc_update(enable, units),
        "runit" => link_kind(
            enable,
            units,
            Path::new("/etc/runit/sv"),
            Path::new("/etc/runit/runsvdir/default"),
        ),
        "s6" => link_kind(
            enable,
            units,
            Path::new("/etc/s6/sv"),
            Path::new("/etc/s6-rc/source/default/contents.d"),
        ),
        "dinit" => link_kind(
            enable,
            units,
            Path::new("/etc/dinit.d"),
            Path::new("/etc/dinit.d/boot.d"),
        ),
        _ => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("unknown init kind: {kind}"),
        )),
    }
}

fn systemctl(enable: bool, units: &[String]) -> io::Result<()> {
    let flag = if enable { "enable" } else { "disable" };
    // enable: hard failure (the new init must actually come up with its
    // services). disable: systemctl exits non-zero for units that are not
    // enabled / not installed at all - normal during a migration, so it
    // is reported as a note, not an error.
    let st = Command::new("systemctl").arg(flag).args(units).status()?;
    if !st.success() {
        if enable {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!("systemctl {flag} failed ({})", st),
            ));
        }
        eprintln!("emerge helper: systemctl {flag}: not applied for some units ({})", st);
    }
    Ok(())
}

fn rc_update(enable: bool, units: &[String]) -> io::Result<()> {
    let verb = if enable { "add" } else { "del" };
    let missing = enable; // add must succeed; del tolerates absence
    for u in units {
        // `del` without a runlevel would leave boot-runlevel entries;
        // try the runlevels AE manages and ignore "not there".
        let runlevels: [&str; 2] = ["default", "boot"];
        let mut done = false;
        for rl in runlevels {
            let st = Command::new("rc-update").arg(verb).arg(u).arg(rl).status()?;
            if st.success() {
                done = true;
                if enable {
                    break;
                }
            }
        }
        if !done && missing {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!("rc-update {verb} {u} failed"),
            ));
        }
    }
    Ok(())
}

/// runit / s6 / dinit family: `<src_root>/<name>` must exist (the owning
/// package installed it), enabling drops a symlink into
/// `<dst_root>/<name>`, disabling removes that symlink (only symlinks).
fn link_kind(
    enable: bool,
    units: &[String],
    src_root: &Path,
    dst_root: &Path,
) -> io::Result<()> {
    if enable && !dst_root.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} does not exist (init not installed?)", dst_root.display()),
        ));
    }
    for u in units {
        let src: PathBuf = src_root.join(u);
        let dst = dst_root.join(u);
        if enable {
            if !src.symlink_metadata().map(|m| m.is_dir()).unwrap_or(false)
                && !src.is_file()
            {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("no {} service: {}", kind_root(src_root), src.display()),
                ));
            }
            if dst.symlink_metadata().is_ok() {
                continue; // already enabled
            }
            std::os::unix::fs::symlink(&src, &dst)?;
        } else {
            match dst.symlink_metadata() {
                Ok(md) if md.file_type().is_symlink() => {
                    std::fs::remove_file(&dst)?;
                }
                Ok(_) => {
                    // Never touch a real file/directory here.
                    return Err(io::Error::new(
                        io::ErrorKind::Other,
                        format!("{} is not a symlink; refusing", dst.display()),
                    ));
                }
                Err(_) => continue, // already disabled
            }
        }
    }
    Ok(())
}

fn kind_root(p: &Path) -> String {
    p.components()
        .next_back()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("ae-svcctl-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn enable_disable_roundtrip() {
        let root = tmp("rt");
        let src_root = root.join("sv");
        let dst_root = root.join("boot.d");
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::create_dir_all(&dst_root).unwrap();
        std::fs::create_dir_all(src_root.join("sshd")).unwrap();

        link_kind(true, &["sshd".to_string()], &src_root, &dst_root).unwrap();
        let dst = dst_root.join("sshd");
        assert!(dst.symlink_metadata().unwrap().file_type().is_symlink());

        // enabling twice is fine
        link_kind(true, &["sshd".to_string()], &src_root, &dst_root).unwrap();

        link_kind(false, &["sshd".to_string()], &src_root, &dst_root).unwrap();
        assert!(dst.symlink_metadata().is_err());

        // disabling again is fine
        link_kind(false, &["sshd".to_string()], &src_root, &dst_root).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn refuses_missing_service_and_real_file() {
        let root = tmp("refuse");
        let src_root = root.join("sv");
        let dst_root = root.join("boot.d");
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::create_dir_all(&dst_root).unwrap();

        // no such service
        assert!(link_kind(true, &["ghost".to_string()], &src_root, &dst_root).is_err());

        // real file in dst: never removed
        std::fs::write(dst_root.join("real"), "data").unwrap();
        std::fs::create_dir_all(src_root.join("real")).unwrap();
        assert!(link_kind(false, &["real".to_string()], &src_root, &dst_root).is_err());
        assert!(dst_root.join("real").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn enable_without_dst_root_fails_cleanly() {
        let root = tmp("nodst");
        let src_root = root.join("sv");
        std::fs::create_dir_all(src_root.join("sshd")).unwrap();
        let dst_root = root.join("missing");
        assert!(link_kind(true, &["sshd".to_string()], &src_root, &dst_root).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unknown_kind_is_unsupported() {
        assert!(ctl(true, "sysvinit", &["sshd".to_string()]).is_err());
    }
}
