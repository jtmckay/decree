//! Reaping orphans when decree is a container's first process (docs/reference/cli.md, Where
//! decree runs). A process whose parent ends is given to pid 1, or to the nearest child
//! subreaper above it, which must `wait` for it, or it stays a zombie. A script may leave
//! such processes behind. A daemon that waited for any child would take the exit status of the
//! scripts it runs from under itself, so decree splits as `tini` and `docker run --init` do:
//! this process keeps the pid, forwards signals and reaps, and a child is the daemon.

/// When this process is one orphans are given to, fork: the daemon goes on in the child
/// (`None`), and this process returns only once that child ended, with its exit code. `None`
/// too when this process is no such one: it is the daemon itself. Call it before any thread
/// is started: only the calling thread goes on in the child.
#[cfg(target_os = "linux")]
pub(crate) fn split() -> std::io::Result<Option<i32>> {
    use std::io::Error;
    if !gets_orphans() {
        return Ok(None);
    }
    // Every signal waits from here on: the parent takes each with `sigwaitinfo`, and the
    // child, below, as it would have.
    // SAFETY: a zeroed `sigset_t` is only written by `sigfillset`, and `sigprocmask` is
    // given two valid sets.
    let (all, before) = unsafe {
        let mut all: libc::sigset_t = std::mem::zeroed();
        let mut before: libc::sigset_t = std::mem::zeroed();
        libc::sigfillset(&mut all);
        if libc::sigprocmask(libc::SIG_SETMASK, &all, &mut before) != 0 {
            return Err(Error::last_os_error());
        }
        (all, before)
    };
    // SAFETY: this process has one thread, so the child is a whole copy of it.
    match unsafe { libc::fork() } {
        -1 => {
            let err = Error::last_os_error();
            // SAFETY: restores the mask read above.
            unsafe { libc::sigprocmask(libc::SIG_SETMASK, &before, std::ptr::null_mut()) };
            Err(err)
        }
        0 => {
            // SAFETY: plain system calls. The daemon ends with the process that stands for it.
            unsafe {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                libc::sigprocmask(libc::SIG_SETMASK, &before, std::ptr::null_mut());
            }
            Ok(None)
        }
        daemon => Ok(Some(reap(daemon, &all))),
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn split() -> std::io::Result<Option<i32>> {
    Ok(None)
}

/// Whether orphans are given to this process: it is pid 1 of its pid namespace, or a child
/// subreaper (`PR_SET_CHILD_SUBREAPER`).
#[cfg(target_os = "linux")]
fn gets_orphans() -> bool {
    let mut subreaper: libc::c_int = 0;
    // SAFETY: writes one int, to the address given.
    let rc = unsafe { libc::prctl(libc::PR_GET_CHILD_SUBREAPER, &mut subreaper) };
    std::process::id() == 1 || (rc == 0 && subreaper != 0)
}

/// Forward each signal to `daemon` and reap every child that ends, until `daemon` does;
/// returns its exit code, 128 and the signal's number if one ended it, as a shell does.
#[cfg(target_os = "linux")]
fn reap(daemon: libc::pid_t, signals: &libc::sigset_t) -> i32 {
    loop {
        // Before the first wait too: the child may have ended by now.
        loop {
            let mut status = 0;
            // SAFETY: writes one int, to the address given.
            let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
            if pid == daemon {
                return if libc::WIFSIGNALED(status) {
                    128 + libc::WTERMSIG(status)
                } else {
                    libc::WEXITSTATUS(status)
                };
            }
            if pid <= 0 {
                break;
            }
        }
        // SAFETY: a zeroed `siginfo_t` is only written by `sigwaitinfo`.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: both point to valid values of their types.
        let signal = unsafe { libc::sigwaitinfo(signals, &mut info) };
        // The kernel sends a terminal's (Ctrl-C) to its whole foreground process group, the
        // daemon with it.
        let from_terminal = info.si_code == libc::SI_KERNEL;
        if signal > 0 && signal != libc::SIGCHLD && !from_terminal {
            // SAFETY: `daemon` is this process's child, not yet waited for.
            unsafe { libc::kill(daemon, signal) };
        }
    }
}
