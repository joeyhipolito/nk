//! Two things the room (`nk-room`, `nk room run`) needs that cannot be done without `unsafe`:
//! the free space of a volume (`statvfs`), and running a command that the person's Ctrl-C does not
//! take down with it.

use std::io;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};

/// Free space, in bytes, that a person who is not root may use on the volume that holds `path`
/// (`statvfs`: available blocks times the block size). `None` when it cannot be read. It can block
/// for as long as a hung network volume does: a caller that must not wait puts a limit on it.
pub fn free_bytes_on(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `statvfs` is a plain struct of numbers, for which all zeroes is a valid value.
    let mut info: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `name` is a NUL-ended string that lives through the call, and `info` is a struct
    // this call may write to.
    let asked = unsafe { libc::statvfs(name.as_ptr(), &mut info) };
    if asked != 0 {
        return None;
    }
    // The widths of these two differ between systems, so both are made 64 bits wide.
    #[allow(clippy::unnecessary_cast)]
    let (blocks, size) = (info.f_bavail as u64, info.f_frsize as u64);
    blocks.checked_mul(size)
}

/// The signals waiting for the one command that [`run_shielded`] is running, as a mask of signal
/// numbers, and that command's process id (0 while there is none).
static PENDING: AtomicU32 = AtomicU32::new(0);
static CHILD: AtomicI32 = AtomicI32::new(0);
/// One shielded command at a time in a process: the handlers are the process's own.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// The handler of the signals that are passed on: sent to the command at once, or kept until it
/// has started. Only async-signal-safe things happen here: atomics and `kill`.
extern "C" fn pass_on(signal: libc::c_int) {
    let child = CHILD.load(Ordering::SeqCst);
    if child > 0 {
        // SAFETY: `kill` takes two integers and touches no memory of this process.
        unsafe {
            libc::kill(child, signal);
        }
    } else if (0..32).contains(&signal) {
        PENDING.fetch_or(1 << signal, Ordering::SeqCst);
    }
}

/// What one signal did before this process changed it.
struct Saved {
    signal: libc::c_int,
    action: libc::sigaction,
}

/// Sets what a signal does (`handler` is `SIG_IGN`, `SIG_DFL` or the address of a handler) and
/// returns what it did before, or `None` when it could not be set.
fn set_action(signal: libc::c_int, handler: libc::sighandler_t) -> Option<Saved> {
    // SAFETY: a `sigaction` is a plain struct of numbers, for which all zeroes is a valid value.
    let mut new: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: `sigaction` is given two structs of this process's own.
    let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
    new.sa_sigaction = handler;
    new.sa_flags = libc::SA_RESTART;
    // SAFETY: `new.sa_mask` is a struct of this process's own.
    unsafe {
        libc::sigemptyset(&mut new.sa_mask);
    }
    // SAFETY: both structs are valid for the call; `signal` is a number of a signal.
    let asked = unsafe { libc::sigaction(signal, &new, &mut old) };
    (asked == 0).then_some(Saved { signal, action: old })
}

/// Puts a signal's action back.
fn put_back(saved: &Saved) {
    // SAFETY: `saved.action` is what `sigaction` itself gave back.
    unsafe {
        libc::sigaction(saved.signal, &saved.action, std::ptr::null_mut());
    }
}

/// Runs `command` to its end and gives its exit status, as `Command::status` does (it has this
/// process's terminal), with these differences while it runs, as `system(3)` has them:
///
/// - Ctrl-C (`SIGINT`) and quit (`SIGQUIT`) are ignored by this process, so that the command is
///   the one that decides what they mean and this process is still there to say how it ended.
///   The command itself starts with these two as they were before.
/// - Terminate (`SIGTERM`) and hang-up (`SIGHUP`) sent to this process are sent on to the command.
///
/// Everything is put back as it was when the command has ended. Only one command at a time is run
/// this way in a process; a second caller waits for the first.
pub fn run_shielded(command: &mut Command) -> io::Result<ExitStatus> {
    let _only = ONE_AT_A_TIME.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    PENDING.store(0, Ordering::SeqCst);
    CHILD.store(0, Ordering::SeqCst);
    let mut saved: Vec<Saved> = Vec::new();
    let mut before_start: Vec<(libc::c_int, libc::sigaction)> = Vec::new();
    for signal in [libc::SIGINT, libc::SIGQUIT] {
        if let Some(old) = set_action(signal, libc::SIG_IGN) {
            before_start.push((signal, old.action));
            saved.push(old);
        }
    }
    let handler = pass_on as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for signal in [libc::SIGTERM, libc::SIGHUP] {
        saved.extend(set_action(signal, handler));
    }
    // SAFETY: the closure runs in the child between fork and exec, where only async-signal-safe
    // calls are allowed. `sigaction` is one, and the closure touches nothing else but numbers it
    // owns (`before_start` is moved into it).
    unsafe {
        command.pre_exec(move || {
            for (signal, action) in &before_start {
                libc::sigaction(*signal, action, std::ptr::null_mut());
            }
            Ok(())
        });
    }
    let ended = (|| {
        let mut child = command.spawn()?;
        CHILD.store(i32::try_from(child.id()).unwrap_or(0), Ordering::SeqCst);
        // A signal that came before the command had started is sent now.
        let early = PENDING.swap(0, Ordering::SeqCst);
        for signal in 1..32 {
            if early & (1 << signal) != 0 {
                pass_on(signal);
            }
        }
        child.wait()
    })();
    CHILD.store(0, Ordering::SeqCst);
    for each in saved.iter().rev() {
        put_back(each);
    }
    ended
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_free_space_of_a_folder_is_read_and_a_missing_one_is_not() {
        let dir = std::env::temp_dir();
        assert!(free_bytes_on(&dir).is_some_and(|bytes| bytes > 0), "the temporary folder's volume has free space");
        assert_eq!(free_bytes_on(Path::new("/no/such/folder/for/nk-proc")), None);
    }

    #[test]
    fn a_shielded_command_gives_its_own_exit_status() {
        let status = run_shielded(Command::new("sh").args(["-c", "exit 7"])).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(status.code(), Some(7));
        assert!(run_shielded(&mut Command::new("/no/such/program-for-nk-proc")).is_err());
    }
}
