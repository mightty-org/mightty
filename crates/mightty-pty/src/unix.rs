use std::ffi::{c_char, c_int, c_ulong, c_void};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::ptr;
use std::sync::Mutex;

use crate::WindowSize;

#[repr(C)]
struct Winsize {
    ws_row: u16,
    ws_col: u16,
    ws_xpixel: u16,
    ws_ypixel: u16,
}

impl From<WindowSize> for Winsize {
    fn from(s: WindowSize) -> Self {
        Self {
            ws_row: s.rows,
            ws_col: s.cols,
            ws_xpixel: s.pixel_width,
            ws_ypixel: s.pixel_height,
        }
    }
}

#[cfg(target_os = "macos")]
const TIOCSCTTY: c_ulong = 0x2000_7461;
#[cfg(target_os = "macos")]
const TIOCSWINSZ: c_ulong = 0x8008_7467;
#[cfg(target_os = "linux")]
const TIOCSCTTY: c_ulong = 0x540E;
#[cfg(target_os = "linux")]
const TIOCSWINSZ: c_ulong = 0x5414;

const F_SETFD: c_int = 2;
const FD_CLOEXEC: c_int = 1;

#[cfg_attr(target_os = "linux", link(name = "util"))]
unsafe extern "C" {
    fn openpty(
        master: *mut c_int,
        slave: *mut c_int,
        name: *mut c_char,
        termp: *const c_void,
        winp: *const Winsize,
    ) -> c_int;
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn setsid() -> c_int;
    fn tcgetpgrp(fd: c_int) -> c_int;
    fn tcgetattr(fd: c_int, termios: *mut Termios) -> c_int;
    fn signal(signal: c_int, handler: usize) -> usize;
    fn kill(pid: c_int, signal: c_int) -> c_int;
}

const SIG_DFL: usize = 0;
const SIGHUP: c_int = 1;
/// Signals 1 to 31 have the same numbers on macOS and Linux.
const LAST_CLASSIC_SIGNAL: c_int = 31;

/// Held from `openpty` until the descriptors are close-on-exec and the
/// child has its copies, so no other pane's child inherits them.
static SPAWNING: Mutex<()> = Mutex::new(());

/// Hold while starting any other child process with descriptors of its
/// own, until they're close-on-exec, so no pane's child inherits them.
pub fn spawning() -> std::sync::MutexGuard<'static, ()> {
    SPAWNING.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    // libproc, in libSystem.
    fn proc_name(pid: c_int, buffer: *mut c_void, size: u32) -> c_int;
    fn sysctl(
        name: *mut c_int,
        len: u32,
        old: *mut c_void,
        old_len: *mut usize,
        new: *mut c_void,
        new_len: usize,
    ) -> c_int;
}

/// `tcflag_t`.
#[cfg(target_os = "linux")]
type TcFlag = u32;
#[cfg(not(target_os = "linux"))]
type TcFlag = c_ulong;

/// `struct termios`; only the local flags are read.
#[cfg(target_os = "linux")]
#[repr(C)]
#[derive(Default)]
struct Termios {
    iflag: TcFlag,
    oflag: TcFlag,
    cflag: TcFlag,
    lflag: TcFlag,
    line: u8,
    cc: [u8; 32],
    ispeed: u32,
    ospeed: u32,
}
#[cfg(not(target_os = "linux"))]
#[repr(C)]
#[derive(Default)]
struct Termios {
    iflag: TcFlag,
    oflag: TcFlag,
    cflag: TcFlag,
    lflag: TcFlag,
    cc: [u8; 20],
    ispeed: c_ulong,
    ospeed: c_ulong,
}
const ECHO: TcFlag = 0x8;
#[cfg(target_os = "linux")]
const ICANON: TcFlag = 0x2;
#[cfg(not(target_os = "linux"))]
const ICANON: TcFlag = 0x100;

pub struct Pty {
    master: File,
    child: Child,
}

impl Pty {
    /// Spawns `cmd` as a session leader with a new PTY as its controlling terminal.
    pub fn spawn(mut cmd: Command, size: WindowSize) -> io::Result<Self> {
        let (mut master, mut slave) = (-1, -1);
        let ws = Winsize::from(size);
        let _spawning = spawning();
        // SAFETY: out-pointers are valid; name and termios may be null.
        if unsafe { openpty(&mut master, &mut slave, ptr::null_mut(), ptr::null(), &ws) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openpty succeeded, so both descriptors are open and owned by us.
        let (master, slave) =
            unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        set_cloexec(&master)?;
        set_cloexec(&slave)?;

        cmd.stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave))
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .env("TERM_PROGRAM", "mightty")
            .env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));

        // Runs in the child after fork, once stdio is the PTY slave.
        // Only async-signal-safe calls are allowed here.
        let make_controlling_tty = || {
            // SAFETY: plain syscalls on fd 0, which std has set to the slave.
            if unsafe { setsid() } < 0 || unsafe { ioctl(0, TIOCSCTTY, 0 as c_int) } < 0 {
                return Err(io::Error::last_os_error());
            }
            // Signals we ignore (SIGUSR2 reloads the config) would stay
            // ignored through exec; the shell starts with the defaults.
            // Those that can't be changed just fail.
            for n in 1..=LAST_CLASSIC_SIGNAL {
                // SAFETY: signal is async-signal-safe.
                unsafe { signal(n, SIG_DFL) };
            }
            Ok(())
        };
        // SAFETY: the hook only makes async-signal-safe syscalls.
        unsafe { cmd.pre_exec(make_controlling_tty) };

        let child = cmd.spawn()?;
        // Close our copies of the slave so reads on the master end when the child exits.
        drop(cmd);
        Ok(Self {
            master: File::from(master),
            child,
        })
    }

    pub fn resize(&self, size: WindowSize) -> io::Result<()> {
        let ws = Winsize::from(size);
        // SAFETY: valid fd and pointer to a properly laid out winsize.
        if unsafe { ioctl(self.master.as_raw_fd(), TIOCSWINSZ, &ws as *const Winsize) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Output from the child. Reads end with `Ok(0)` or `EIO` once it exits.
    pub fn reader(&self) -> io::Result<File> {
        self.master.try_clone()
    }

    /// Input to the child.
    pub fn writer(&self) -> io::Result<File> {
        self.master.try_clone()
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        self.child.wait()
    }

    pub fn kill(&mut self) -> io::Result<()> {
        self.child.kill()
    }

    /// Sends SIGHUP, as closing a terminal does: shells pass it on to
    /// their jobs, and programs can save before they exit.
    pub fn hangup(&mut self) -> io::Result<()> {
        if self.child.try_wait()?.is_some() {
            return Ok(());
        }
        // SAFETY: plain syscall; the child hasn't been reaped, so the pid is still its own.
        if unsafe { kill(self.child.id() as c_int, SIGHUP) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Whether the program reads whole lines without echoing them: a
    /// password prompt, as sudo and ssh show.
    pub fn hides_input(&self) -> bool {
        let mut termios = Termios::default();
        // SAFETY: a valid fd, and a `struct termios` to fill.
        if unsafe { tcgetattr(self.master.as_raw_fd(), &mut termios) } != 0 {
            return false;
        }
        termios.lflag & ECHO == 0 && termios.lflag & ICANON != 0
    }

    /// The terminal's foreground process group: the shell's, or the
    /// program's it's running.
    pub fn foreground_group(&self) -> Option<i32> {
        // SAFETY: a valid fd.
        let group = unsafe { tcgetpgrp(self.master.as_raw_fd()) };
        (group > 0).then_some(group)
    }

    /// The process the terminal's foreground belongs to: the shell, or the
    /// program it's running. As the process describes itself, so only a hint.
    pub fn foreground(&self) -> Option<Foreground> {
        // SAFETY: a valid fd.
        let group = unsafe { tcgetpgrp(self.master.as_raw_fd()) };
        if group <= 0 {
            return None;
        }
        Some(Foreground {
            name: process_name(group)?,
            args: process_args(group).unwrap_or_default(),
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Foreground {
    /// The executable's name (which may be a version, for a symlinked one).
    pub name: String,
    /// Its first arguments, starting with the name it was run by.
    pub args: Vec<String>,
}

/// How many arguments `foreground` reads.
const ARGS: usize = 2;

#[cfg(target_os = "macos")]
fn process_args(pid: c_int) -> Option<Vec<String>> {
    const CTL_KERN: c_int = 1;
    const KERN_PROCARGS2: c_int = 49;
    let mut mib = [CTL_KERN, KERN_PROCARGS2, pid];
    let mut buf = vec![0u8; 16 * 1024];
    let mut len = buf.len();
    // SAFETY: `buf` is writable for `len` bytes.
    if unsafe {
        sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    // argc, the executable's path, padding, then the arguments, each NUL-terminated.
    let argc = i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?) as usize;
    let mut fields = buf[4..len.min(buf.len())]
        .split(|&b| b == 0)
        .filter(|f| !f.is_empty())
        .skip(1);
    Some(
        fields
            .by_ref()
            .take(argc.min(ARGS))
            .map(|f| String::from_utf8_lossy(f).into_owned())
            .collect(),
    )
}

#[cfg(target_os = "linux")]
fn process_args(pid: c_int) -> Option<Vec<String>> {
    let line = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    Some(
        line.split(|&b| b == 0)
            .filter(|f| !f.is_empty())
            .take(ARGS)
            .map(|f| String::from_utf8_lossy(f).into_owned())
            .collect(),
    )
}

#[cfg(target_os = "macos")]
fn process_name(pid: c_int) -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is writable for its length.
    let len = unsafe { proc_name(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if len > 0 {
        return Some(String::from_utf8_lossy(&buf[..len as usize]).into_owned());
    }
    // libproc won't describe another user's process, such as sudo running
    // as root; the kernel's process table names any, in 16 bytes at most.
    const CTL_KERN: c_int = 1;
    const KERN_PROC: c_int = 14;
    const KERN_PROC_PID: c_int = 1;
    /// `sizeof(struct kinfo_proc)`, and where `kp_proc.p_comm` sits in it.
    const KINFO_PROC: usize = 648;
    const P_COMM: usize = 243;
    let mut mib = [CTL_KERN, KERN_PROC, KERN_PROC_PID, pid];
    let mut info = [0u8; KINFO_PROC];
    let mut len = info.len();
    // SAFETY: `info` is writable for `len` bytes.
    let failed = unsafe {
        sysctl(
            mib.as_mut_ptr(),
            4,
            info.as_mut_ptr().cast(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    } != 0;
    if failed || len != KINFO_PROC {
        return None;
    }
    let comm = &info[P_COMM..P_COMM + 17];
    let name = &comm[..comm.iter().position(|&b| b == 0).unwrap_or(comm.len())];
    (!name.is_empty()).then(|| String::from_utf8_lossy(name).into_owned())
}

#[cfg(target_os = "linux")]
fn process_name(pid: c_int) -> Option<String> {
    let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    Some(name.trim_end().to_owned())
}

fn set_cloexec(fd: &OwnedFd) -> io::Result<()> {
    // SAFETY: valid fd; F_SETFD takes an int argument.
    if unsafe { fcntl(fd.as_raw_fd(), F_SETFD, FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn foreground_process_is_named() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "exec sleep 5"]);
        let mut pty = Pty::spawn(
            cmd,
            WindowSize {
                cols: 80,
                rows: 24,
                ..Default::default()
            },
        )
        .unwrap();
        let mut found = None;
        for _ in 0..100 {
            found = pty.foreground();
            if found.as_ref().is_some_and(|f| f.name == "sleep") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let found = found.unwrap();
        assert_eq!(
            (found.name.as_str(), found.args.as_slice()),
            ("sleep", &["sleep".to_owned(), "5".to_owned()][..])
        );
        pty.kill().unwrap();
    }

    /// Another user's process, as sudo is: launchd runs as root.
    #[cfg(target_os = "macos")]
    #[test]
    fn root_processes_are_named() {
        assert_eq!(process_name(1).as_deref(), Some("launchd"));
    }

    #[test]
    fn password_prompts_hide_input() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "sleep 0.3; stty -echo; exec sleep 5"]);
        let mut pty = Pty::spawn(
            cmd,
            WindowSize {
                cols: 80,
                rows: 24,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!pty.hides_input());
        let hidden = (0..200).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(10));
            pty.hides_input()
        });
        assert!(hidden);
        pty.kill().unwrap();
    }

    #[test]
    fn child_sees_a_tty_with_our_size() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "stty size; tty -s && echo tty"]);
        let mut pty = Pty::spawn(
            cmd,
            WindowSize {
                cols: 77,
                rows: 13,
                ..Default::default()
            },
        )
        .unwrap();
        let mut out = Vec::new();
        let mut reader = pty.reader().unwrap();
        let mut buf = [0; 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
            }
        }
        assert!(pty.wait().unwrap().success());
        assert_eq!(String::from_utf8_lossy(&out), "13 77\r\ntty\r\n");
    }

    #[test]
    fn children_start_with_default_signals_and_hang_up() {
        let mut cmd = Command::new("/bin/sh");
        // A shell can't undo a signal ignored when it started, so with
        // SIGUSR2 still ignored this would sleep.
        cmd.args(["-c", "trap - USR2; kill -USR2 $$; sleep 5"]);
        // SAFETY: ignored as the app does; restored below.
        let before = unsafe { signal(31, 1) };
        let mut pty = Pty::spawn(
            cmd,
            WindowSize {
                cols: 80,
                rows: 24,
                ..Default::default()
            },
        )
        .unwrap();
        // SAFETY: as above.
        unsafe { signal(31, before) };
        // Killed by its own SIGUSR2, not still sleeping.
        let status = pty.wait().unwrap();
        assert!(status.code().is_none(), "{status:?}");

        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "sleep 5"]);
        let mut pty = Pty::spawn(
            cmd,
            WindowSize {
                cols: 80,
                rows: 24,
                ..Default::default()
            },
        )
        .unwrap();
        let start = std::time::Instant::now();
        pty.hangup().unwrap();
        assert!(pty.wait().unwrap().code().is_none());
        assert!(start.elapsed().as_secs() < 2);
        pty.hangup().unwrap();
    }
}
