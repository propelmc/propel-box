//! Stopping cleanly: `SIGINT`, `SIGTERM` and `SIGHUP` (a closed terminal or a lost SSH connection, which
//! counts as `SIGTERM`; on Windows Ctrl-C, Ctrl-Break and a console close) only set [`SIGNAL`]; every
//! blocking wait looks at it ([`crate::ctx::Ctx::stopped`]) every `Ctx::poll` and unwinds through the
//! normal error path, so the instance is killed and a `--no-cache` snapshot removed before the process
//! exits (exit 130 or 143). Windows ends a process whose console closes once its handler returns, so that
//! handler waits (at most the 5 s Windows allows) until `main` says it is [`finished`]. Cleanup itself
//! ignores further signals, and none of its requests may stay silent longer than 30 s
//! (`client::CALM_IDLE`).
//!
//! An HTTP request in flight is abandoned by closing its connection: the engine cancels a build
//! or a spawn whose client went away (`docs/api-v1.md` "Client disconnect cancels"). A
//! `-- <COMMAND>` gets the signal too: the terminal sends Ctrl-C to its whole process group,
//! and a `SIGTERM` sent to Propel Box alone is passed on to the command (`commands/run.rs`).

use std::sync::atomic::{AtomicI32, Ordering};

/// The signal number that asked us to stop; 0 until one did.
pub static SIGNAL: AtomicI32 = AtomicI32::new(0);

/// Set once the program has cleaned up (`main`): a Windows console close waits for it.
pub static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Says the program has cleaned up and is about to exit.
pub fn finished() {
    DONE.store(true, Ordering::SeqCst);
}

pub const SIGINT: i32 = 2;
pub const SIGTERM: i32 = 15;

#[cfg(unix)]
extern "C" fn on_signal(sig: libc::c_int) {
    // Only an atomic store: async-signal-safe.
    let sig = if sig == libc::SIGHUP { SIGTERM } else { sig };
    SIGNAL.store(sig, Ordering::SeqCst);
}

/// Installs the handlers (once, from `main`).
#[cfg(unix)]
pub fn install() {
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: `on_signal` only stores to an atomic; `sa` is fully initialized.
        #[allow(unsafe_code, reason = "sigaction is the only way to catch a signal")]
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_signal as *const () as libc::sighandler_t;
            libc::sigemptyset(&mut sa.sa_mask);
            sa.sa_flags = libc::SA_RESTART;
            let mut was: libc::sigaction = std::mem::zeroed();
            libc::sigaction(sig, &sa, &mut was);
            // Under `nohup` it goes on.
            if sig == libc::SIGHUP && was.sa_sigaction == libc::SIG_IGN {
                libc::sigaction(sig, &was, std::ptr::null_mut());
            }
        }
    }
}

#[cfg(windows)]
mod win {
    use super::*;

    type Handler = unsafe extern "system" fn(u32) -> i32;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<Handler>, add: i32) -> i32;
    }

    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;

    unsafe extern "system" fn on_ctrl(kind: u32) -> i32 {
        let sig = if kind == CTRL_C_EVENT { SIGINT } else { SIGTERM };
        SIGNAL.store(sig, Ordering::SeqCst);
        if kind > CTRL_BREAK_EVENT {
            // A console close, logoff or shutdown ends the process when this returns (Windows
            // allows about 5 s): wait here for the cleanup.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !DONE.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        // Handled: the process lives on to clean up.
        1
    }

    pub fn install() {
        // SAFETY: registers a handler that only stores to an atomic.
        #[allow(unsafe_code, reason = "the console control handler is a Win32 API")]
        unsafe {
            SetConsoleCtrlHandler(Some(on_ctrl), 1);
        }
    }
}

/// Installs the handlers (once, from `main`).
#[cfg(windows)]
pub fn install() {
    win::install();
}

/// Elsewhere: nothing to catch.
#[cfg(not(any(unix, windows)))]
pub fn install() {}

/// Sends `SIGTERM` to process `pid` (a `-- <COMMAND>` Propel Box was asked to stop).
#[cfg(unix)]
pub fn terminate(pid: u32) {
    if let Ok(pid) = libc::pid_t::try_from(pid) {
        // SAFETY: kill(2) with a pid we spawned.
        #[allow(unsafe_code, reason = "kill(2) has no std wrapper for SIGTERM")]
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
    }
}

/// Elsewhere the command got the console's Ctrl-C itself; it is killed if it lingers.
#[cfg(not(unix))]
pub fn terminate(_pid: u32) {}

/// Clears [`SIGNAL`] (tests).
pub fn reset() {
    SIGNAL.store(0, Ordering::SeqCst);
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_signal_sets_the_flag_instead_of_killing() {
        install();
        reset();
        // SAFETY: raising a signal whose handler we installed above.
        #[allow(unsafe_code, reason = "raise(3) in a test")]
        unsafe {
            libc::raise(libc::SIGTERM);
        }
        assert_eq!(SIGNAL.load(Ordering::SeqCst), SIGTERM);
        reset();
        // A closed terminal, too.
        // SAFETY: as above.
        #[allow(unsafe_code, reason = "raise(3) in a test")]
        unsafe {
            libc::raise(libc::SIGHUP);
        }
        assert_eq!(SIGNAL.load(Ordering::SeqCst), SIGTERM);
        reset();
        assert_eq!(SIGNAL.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn finished_is_said_once_done() {
        finished();
        assert!(DONE.load(Ordering::SeqCst));
    }

    #[test]
    fn terminate_signals_a_child() {
        let mut c = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 5"])
            .spawn()
            .unwrap();
        terminate(c.id());
        let s = c.wait().unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(s.signal(), Some(libc::SIGTERM));
        terminate(u32::MAX);
    }
}
