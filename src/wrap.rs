// Runs a program on a new PTY, forwards bytes unchanged and sends OSC 52
// clipboard writes to the daemon. Copies made elsewhere are written back into
// the terminal as OSC 52. A terminals own selection copy never appears in the
// byte stream, so it isnt captured
//
// Some programs cannot live on the PTY: a framebuffer app needs the real VT as
// its controlling terminal. The wrap process still sits on that terminal, so
// `yacht handoff` asks it to run such a program there, and waits for it
use crate::{
    client,
    osc52::Tap,
    proto::{Res, read_head, sock_dir, write_msg},
    push,
};
use serde::{Deserialize, Serialize};
use std::{
    io::BufReader,
    os::{
        raw::c_int,
        unix::{
            fs::{DirBuilderExt, MetadataExt, PermissionsExt},
            io::AsRawFd,
            net::{UnixListener, UnixStream},
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::PathBuf,
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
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

// One JSON line from `yacht handoff` to the wrap process
#[derive(Serialize, Deserialize)]
struct HandoffReq {
    argv: Vec<String>, // argv[0] is an absolute path
    cwd: String,
    env: Vec<(String, String)>,
}

// One JSON line back, once the program has ended
#[derive(Serialize, Deserialize)]
struct HandoffRes {
    code: i32,
    error: Option<String>,
}

type TtyState<'a> = Option<(&'a libc::termios, &'a libc::termios)>; // (cooked, raw)

// Socket the wrapped shell reaches us on. Lives in the private yacht dir
fn handoff_listener() -> Option<(UnixListener, PathBuf)> {
    let dir = sock_dir();
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .ok()?;
    // The /tmp fallback could have been created by someone else
    let md = std::fs::symlink_metadata(&dir).ok()?;
    if !md.is_dir() || md.uid() != unsafe { libc::geteuid() } || md.mode() & 0o077 != 0 {
        return None;
    }
    let path = dir.join(format!("wrap-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let l = UnixListener::bind(&path).ok()?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).ok()?;
    Some((l, path))
}

// Wrap side: read one request, run it on the real terminal, report the result
fn handoff_serve(conn: UnixStream, tty: TtyState, master: c_int) {
    let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
    let Ok(clone) = conn.try_clone() else { return };
    let mut rd = BufReader::new(clone);
    let mut wr = conn;
    let req: HandoffReq = match read_head(&mut rd) {
        Ok(Some(r)) => r,
        _ => return,
    };
    let res = handoff_run(&req, tty, master);
    let _ = write_msg(&mut wr, &res, &[]);
}

fn handoff_run(req: &HandoffReq, tty: TtyState, master: c_int) -> HandoffRes {
    let Some((prog, args)) = req.argv.split_first() else {
        return HandoffRes {
            code: 1,
            error: Some("empty command".into()),
        };
    };

    // The program gets the terminal the way the login left it, not raw
    if let Some((cooked, _)) = tty {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, cooked) };
    }
    // Like system(3): Ctrl-C belongs to the program, not to us
    let old_int = unsafe { libc::signal(libc::SIGINT, libc::SIG_IGN) };
    let old_quit = unsafe { libc::signal(libc::SIGQUIT, libc::SIG_IGN) };

    let mut cmd = Command::new(prog);
    cmd.args(args)
        .env_clear()
        .envs(req.env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    if !req.cwd.is_empty() {
        cmd.current_dir(&req.cwd);
    }
    // Ignored signals survive exec, so give the program the defaults back.
    // stdin, stdout and stderr are inherited: the real terminal, same session
    // and process group as us
    unsafe {
        cmd.pre_exec(|| {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::signal(libc::SIGQUIT, libc::SIG_DFL);
            Ok(())
        });
    }

    let res = match cmd.spawn() {
        Ok(mut child) => match child.wait() {
            Ok(st) => HandoffRes {
                code: st.code().unwrap_or_else(|| 128 + st.signal().unwrap_or(0)),
                error: None,
            },
            Err(e) => HandoffRes {
                code: 1,
                error: Some(e.to_string()),
            },
        },
        Err(e) => HandoffRes {
            code: 127,
            error: Some(format!("cannot run {prog}: {e}")),
        },
    };

    unsafe {
        libc::signal(libc::SIGINT, old_int);
        libc::signal(libc::SIGQUIT, old_quit);
    }
    if let Some((_, raw)) = tty {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, raw) };
        copy_winsize(0, master);
    }
    res
}

// Client side: first PATH match, since the wrap process cannot see the
// shell's PATH or its functions
fn resolve(name: &str) -> PathBuf {
    if name.contains('/') {
        return name.into();
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let p = dir.join(name);
            if let Ok(md) = p.metadata() {
                if md.is_file() && md.permissions().mode() & 0o111 != 0 {
                    return p;
                }
            }
        }
    }
    name.into()
}

fn handoff_call(stream: UnixStream, req: &HandoffReq) -> Res<HandoffRes> {
    let mut rd = BufReader::new(stream.try_clone()?);
    let mut wr = stream;
    write_msg(&mut wr, req, &[])?;
    // No timeout, the program may run for hours
    read_head::<_, HandoffRes>(&mut rd)?
        .ok_or_else(|| "the wrap process closed the connection".into())
}

// `yacht handoff -- cmd args...`. Under `yacht wrap` the program runs on the
// real terminal and this returns its exit code. Anywhere else it simply execs
pub fn handoff(argv: Vec<String>) -> i32 {
    if argv.is_empty() {
        eprintln!("yacht handoff: no command given");
        return 2;
    }
    let prog = resolve(&argv[0]);

    let stream = std::env::var_os("YACHT_HANDOFF_SOCK").and_then(|p| UnixStream::connect(p).ok());
    let Some(stream) = stream else {
        let err = Command::new(&prog).args(&argv[1..]).exec();
        eprintln!("yacht handoff: cannot exec {}: {err}", argv[0]);
        return 127;
    };

    let req = HandoffReq {
        argv: std::iter::once(prog.to_string_lossy().into_owned())
            .chain(argv[1..].iter().cloned())
            .collect(),
        cwd: std::env::current_dir()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default(),
        env: std::env::vars_os()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect(),
    };
    match handoff_call(stream, &req) {
        Ok(res) => {
            if let Some(e) = res.error {
                eprintln!("yacht handoff: {e}");
            }
            res.code
        }
        Err(e) => {
            eprintln!("yacht handoff: {e}");
            1
        }
    }
}

pub fn run(mut argv: Vec<String>) -> i32 {
    if argv.is_empty() {
        argv.push(std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into()));
    }

    let mut orig: libc::termios = unsafe { std::mem::zeroed() };
    let have_tty = unsafe { libc::tcgetattr(0, &mut orig) } == 0;

    // Bound before the fork so the child can be told where it is
    let listener = if have_tty { handoff_listener() } else { None };

    let mut master: c_int = -1;
    let pid = unsafe {
        libc::forkpty(
            &mut master,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if pid < 0 {
        eprintln!(
            "yacht wrap: forkpty failed: {}",
            std::io::Error::last_os_error()
        );
        if let Some((_, p)) = &listener {
            let _ = std::fs::remove_file(p);
        }
        return 1;
    }
    if pid == 0 {
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..]).env("YACHT_WRAPPED", "1");
        if let Some((_, p)) = &listener {
            cmd.env("YACHT_HANDOFF_SOCK", p);
        }
        let err = cmd.exec();
        eprintln!("yacht wrap: cannot exec {}: {err}", argv[0]);
        unsafe { libc::_exit(127) };
    }

    let mut raw = orig;
    if have_tty {
        copy_winsize(0, master);
        unsafe {
            libc::cfmakeraw(&mut raw);
            libc::tcsetattr(0, libc::TCSANOW, &raw);
        }
    }
    let tty_state: TtyState = if have_tty { Some((&orig, &raw)) } else { None };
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
        libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: master,
            events: libc::POLLIN,
            revents: 0,
        },
        // A negative fd is ignored by poll, so no listener just means no handoff
        libc::pollfd {
            fd: listener.as_ref().map_or(-1, |(l, _)| l.as_raw_fd()),
            events: libc::POLLIN,
            revents: 0,
        },
    ];

    loop {
        if WINCH.swap(false, Ordering::Relaxed) && have_tty {
            copy_winsize(0, master);
        }
        fds[0].fd = if stdin_open { 0 } else { -1 };
        let n = unsafe { libc::poll(fds.as_mut_ptr(), 3, 200) };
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

        // A handoff request. Everything else waits while the program runs,
        // which is what we want: the shell is idle and the program has the
        // terminal
        if fds[2].revents & libc::POLLIN != 0 {
            if let Some((l, _)) = &listener {
                if let Ok((conn, _)) = l.accept() {
                    handoff_serve(conn, tty_state, master);
                }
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

    if let Some((_, p)) = &listener {
        let _ = std::fs::remove_file(p);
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
