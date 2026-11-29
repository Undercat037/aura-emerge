//! SIGINT / SIGTERM / SIGHUP in the root helper.
//!
//! The helper also gets SIGTERM when its parent dies (`PR_SET_PDEATHSIG`).
//! Without a handler a signal killed it in the middle of a transaction and
//! left `db.lck` behind. Now, like pacman:
//!
//! * while libalpm is **committing**, the transaction is only marked as
//!   interrupted (`alpm_trans_interrupt`): libalpm stops at the next safe
//!   point, the commit returns an error and the normal cleanup releases the
//!   transaction and the lock;
//! * while a transaction is open but not committing (preparing), nothing
//!   has been changed yet: the lock file is removed and the helper exits;
//! * with no transaction it just exits.
//!
//! The handle of the request in progress is registered by `Tracked`, which
//! `pkgdb::open()` returns. Requests run one at a time, so one slot is
//! enough. A panic (the release profile aborts) removes the lock the same
//! way before the process dies.

use std::ffi::{CString, c_void};
use std::ops::{Deref, DerefMut};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicPtr, Ordering};

use alpm::Alpm;

unsafe extern "C" {
    // libalpm is linked by the alpm crate.
    fn alpm_trans_interrupt(handle: *mut c_void) -> libc::c_int;
    fn alpm_trans_get_flags(handle: *mut c_void) -> libc::c_int;
}

/// Handle of the request in progress (null between requests).
static HANDLE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
/// `<dbpath>/db.lck`, as a C string ready for `unlink` in the handler.
static LOCKFILE: OnceLock<CString> = OnceLock::new();

/// An `Alpm` handle that the signal handler knows about for as long as it
/// lives. Derefs to `Alpm`.
pub(crate) struct Tracked {
    alpm: Alpm,
}

impl Tracked {
    /// `db_path` is the database directory from pacman.conf.
    pub(crate) fn new(alpm: Alpm, db_path: &str) -> Tracked {
        if let Ok(c) = CString::new(format!("{}/db.lck", db_path.trim_end_matches('/'))) {
            let _ = LOCKFILE.set(c);
        }
        HANDLE.store(alpm.as_alpm_handle_t().cast(), Ordering::SeqCst);
        Tracked { alpm }
    }
}

impl Deref for Tracked {
    type Target = Alpm;
    fn deref(&self) -> &Alpm {
        &self.alpm
    }
}

impl DerefMut for Tracked {
    fn deref_mut(&mut self) -> &mut Alpm {
        &mut self.alpm
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        // Unregister first, the handle is freed right after.
        HANDLE.store(std::ptr::null_mut(), Ordering::SeqCst);
    }
}

/// Remove the lock if the registered handle has a transaction open.
/// Async-signal-safe: loads, two libalpm getters and `unlink`.
fn drop_lock_if_open() {
    let h = HANDLE.load(Ordering::SeqCst);
    if h.is_null() {
        return;
    }
    // SAFETY: `h` is a live handle (unregistered before it is freed) and
    // this call only reads it; -1 means "no transaction".
    if unsafe { alpm_trans_get_flags(h) } < 0 {
        return;
    }
    if let Some(path) = LOCKFILE.get() {
        // SAFETY: valid NUL-terminated path.
        unsafe { libc::unlink(path.as_ptr()) };
    }
}

extern "C" fn on_signal(sig: libc::c_int) {
    let h = HANDLE.load(Ordering::SeqCst);
    if !h.is_null() {
        // SAFETY: see `drop_lock_if_open`; interrupt only flips a state
        // and fails unless a commit is running.
        if unsafe { alpm_trans_interrupt(h) } == 0 {
            // Committing: libalpm stops at its next safe point and the
            // request ends with an error through the normal path.
            return;
        }
        drop_lock_if_open();
    }
    // SAFETY: _exit is async-signal-safe.
    unsafe { libc::_exit(128 + sig) };
}

/// Install the handlers and the panic hook. Call once, early.
pub(crate) fn install() {
    // SAFETY: sigaction with a zeroed struct, an empty mask and a handler
    // that only uses async-signal-safe calls.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        for s in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::sigaction(s, &sa, std::ptr::null_mut());
        }
    }
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // The release profile aborts without unwinding: nothing would
        // release the lock otherwise.
        drop_lock_if_open();
        prev(info);
    }));
}
