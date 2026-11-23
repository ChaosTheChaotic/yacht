// Mirrors daemon copies into the terminals own clipboard over OSC 52, so a
// copy made on one TTY or bcon shows up on every other wrapped one. A wrap
// that starts later syncs the newest entry on connect, so a fresh login has
// the clipboard too
use crate::{
    client, osc52,
    proto::{Request, Res, Response, read_head, sock_path, write_msg},
    store::is_text_mime,
};
use std::{
    io::BufReader,
    os::unix::net::UnixStream,
    sync::mpsc::Sender,
    thread::{self, sleep},
    time::{Duration, Instant},
};

// Terminals cap OSC 52 payloads, so bigger entries are left alone
const MAX_PUSH: usize = 1 << 20;
// A terminal may feed a pushed copy back to the daemon, which must not loop
const ECHO_WINDOW: Duration = Duration::from_secs(2);

// Sequences go out on tx and the caller writes them to the terminal
pub fn spawn(source: String, tx: Sender<Vec<u8>>) {
    thread::spawn(move || {
        let mut recent = Vec::new();
        loop {
            // Errors mean the daemon is down or hung up, so keep retrying
            let _ = session(&source, &tx, &mut recent);
            sleep(Duration::from_secs(2));
        }
    });
}

fn session(source: &str, tx: &Sender<Vec<u8>>, recent: &mut Vec<(i64, Instant)>) -> Res<()> {
    let s = UnixStream::connect(sock_path())?;
    let mut rd = BufReader::new(s.try_clone()?);
    let mut wr = s;
    // Subscribe before the first sync so a copy made in between is not missed
    write_msg(&mut wr, &Request::Watch, &[])?;
    read_head::<_, Response>(&mut rd)?.ok_or("daemon closed the connection")?;

    let (resp, _) = client::call(&Request::List { limit: 1, offset: 0, pinned: false }, &[])?;
    if let Some(it) = resp.items.and_then(|v| v.into_iter().next()) {
        deliver(it.id, &it.mime, tx, recent);
    }
    while let Some(ev) = read_head::<_, Response>(&mut rd)? {
        let (Some("put"), Some(id), Some(mime)) = (ev.event.as_deref(), ev.id, ev.mime.as_deref()) else {
            continue;
        };
        // The terminal already has copies this wrap tapped itself
        if ev.source.as_deref() != Some(source) {
            deliver(id, mime, tx, recent);
        }
    }
    Err("daemon closed the connection".into())
}

fn deliver(id: i64, mime: &str, tx: &Sender<Vec<u8>>, recent: &mut Vec<(i64, Instant)>) {
    recent.retain(|(_, t)| t.elapsed() < ECHO_WINDOW);
    // OSC 52 carries text only
    if !is_text_mime(mime) || recent.iter().any(|(i, _)| *i == id) {
        return;
    }
    if let Ok((_, data)) = client::call(&Request::Get { id: Some(id) }, &[]) {
        if data.len() <= MAX_PUSH {
            recent.push((id, Instant::now()));
            let _ = tx.send(osc52::encode(&data));
        }
    }
}
