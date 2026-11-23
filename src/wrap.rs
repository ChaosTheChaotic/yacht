// Runs a program on a new PTY, forwards bytes unchanged and sends OSC 52
// clipboard writes to the daemon. Copies made elsewhere are written back into
// the terminal as OSC 52. A terminals own selection copy never appears in the
// byte stream, so it isnt captured
use crate::{client, osc52::Tap, push};
use std::{
    os::raw::c_int,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};

static WINCH: AtomicBool = AtomicBool::new(false);

extern "C" fn on_winch(_: c_int) {
    WINCH.store(true, Ordering::Relaxed);
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn write_all(fd: c_int, mut b: &[u8]) -> bool {
    while !b.is_empty() {
        let n = unsafe { libc::write(fd, b.as_ptr().cast(), b.len()) };
        if n < 0 {
            if errno() == libc::EINTR {
                continue;
            }
            return false;
        }
        b = &b[n as usize..];
    }
    true
}

// The bare Linux console has no clipboard to fill. YACHT_PUSH=0 or 1 overrides
fn push_enabled() -> bool {
    match std::env::var("YACHT_PUSH").as_deref() {
        Ok("0") => false,
        Ok("1") => true,
        _ => std::env::var("TERM").is_ok_and(|t| t != "linux"),
    }
}

fn copy_winsize(from: c_int, to: c_int) {
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(from, libc::TIOCGWINSZ, &mut ws) == 0 {
            libc::ioctl(to, libc::TIOCSWINSZ, &ws);
        }
    }
}

pub fn run(mut argv: Vec<String>) -> i32 {
    use std::os::unix::process::CommandExt;

    if argv.is_empty() {
        argv.push(std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into()));
    }

    let mut orig: libc::termios = unsafe { std::mem::zeroed() };
    let have_tty = unsafe { libc::tcgetattr(0, &mut orig) } == 0;

    let mut master: c_int = -1;
    let pid = unsafe {
        libc::forkpty(&mut master, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut())
    };
    if pid < 0 {
        eprintln!("yacht wrap: forkpty failed: {}", std::io::Error::last_os_error());
        return 1;
    }
    if pid == 0 {
        let err = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .env("YACHT_WRAPPED", "1")
            .exec();
        eprintln!("yacht wrap: cannot exec {}: {err}", argv[0]);
        unsafe { libc::_exit(127) };
    }

    if have_tty {
        copy_winsize(0, master);
        unsafe {
            let mut raw = orig;
            libc::cfmakeraw(&mut raw);
            libc::tcsetattr(0, libc::TCSANOW, &raw);
        }
    }
    unsafe {
        libc::signal(libc::SIGWINCH, on_winch as *const () as libc::sighandler_t);
    }

    // Unique per wrap so it can skip its own copies when they come back
    let source = format!("osc52-{}", std::process::id());

    // Daemon I/O must never stall the terminal, so it lives on its own thread
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let src = source.clone();
    let worker = thread::spawn(move || {
        for clip in rx {
            let _ = client::put(None, &src, &clip);
        }
    });

    let (ptx, prx) = mpsc::channel::<Vec<u8>>();
    if have_tty && push_enabled() {
        push::spawn(source, ptx);
    }

    let mut tap = Tap::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut stdin_open = true;
    let mut fds = [
        libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: master, events: libc::POLLIN, revents: 0 },
    ];

    loop {
        if WINCH.swap(false, Ordering::Relaxed) && have_tty {
            copy_winsize(0, master);
        }
        fds[0].fd = if stdin_open { 0 } else { -1 };
        let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, 200) };
        if n < 0 {
            if errno() == libc::EINTR {
                continue;
            }
            break;
        }

        // keyboard to child
        if fds[0].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            let r = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
            if r > 0 {
                if !write_all(master, &buf[..r as usize]) {
                    break;
                }
            } else if r == 0 || errno() != libc::EINTR {
                stdin_open = false;
            }
        }

        // child to screen and tap
        if fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            let r = unsafe { libc::read(master, buf.as_mut_ptr().cast(), buf.len()) };
            if r > 0 {
                let chunk = &buf[..r as usize];
                if !write_all(1, chunk) {
                    break;
                }
                for clip in tap.feed(chunk) {
                    let _ = tx.send(clip);
                }
            } else if r == 0 || errno() != libc::EINTR {
                break; // EIO once the child side closes
            }
        }

        // Only while the child is quiet, so a pushed copy never lands inside
        // one of its escape sequences
        if fds[1].revents == 0 {
            while let Ok(seq) = prx.try_recv() {
                let _ = write_all(1, &seq);
            }
        }
    }

    if have_tty {
        unsafe {
            libc::tcsetattr(0, libc::TCSANOW, &orig);
        }
    }
    drop(tx);
    let _ = worker.join();
    unsafe {
        libc::close(master);
        let mut status: c_int = 0;
        libc::waitpid(pid, &mut status, 0);
        if libc::WIFEXITED(status) {
            libc::WEXITSTATUS(status)
        } else if libc::WIFSIGNALED(status) {
            128 + libc::WTERMSIG(status)
        } else {
            1
        }
    }
}
