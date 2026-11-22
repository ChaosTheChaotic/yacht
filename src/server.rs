use crate::{
    proto::{MAX_ENTRY, Request, Res, Response, read_head, write_msg},
    store::{Store, sniff_mime},
};
use std::{
    fs,
    io::{self, BufReader, Read},
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::Path,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

// Store plus watch subscribers. Every put goes through ingest so all
// subscribers hear about it
pub struct Hub {
    pub store: Store,
    subs: Mutex<Vec<UnixStream>>,
}

impl Hub {
    pub fn new(store: Store) -> Self {
        Self { store, subs: Mutex::new(Vec::new()) }
    }

    pub fn ingest(&self, mime: &str, source: &str, data: &[u8]) -> Res<Option<(i64, bool)>> {
        let r = self.store.put(mime, source, data)?;
        if let Some((id, dup)) = r {
            let ev = Response {
                event: Some("put".into()),
                id: Some(id),
                dup: Some(dup),
                mime: Some(mime.to_string()),
                source: Some(source.to_string()),
                ..Response::ok()
            };
            let mut subs = self.subs.lock().unwrap_or_else(|e| e.into_inner());
            // Dead subscribers fail the write and are dropped here
            subs.retain_mut(|s| write_msg(s, &ev, &[]).is_ok());
        }
        Ok(r)
    }

    fn subscribe(&self, s: UnixStream) {
        // A stuck subscriber must not stall ingestion
        let _ = s.set_write_timeout(Some(Duration::from_millis(200)));
        self.subs.lock().unwrap_or_else(|e| e.into_inner()).push(s);
    }
}

// Refuses a directory we dont own, since the /tmp fallback could be
// pre-created by someone else
fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let md = fs::symlink_metadata(dir)?;
    if !md.is_dir() || md.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::other(format!("{} is not a directory owned by you", dir.display())));
    }
    if md.mode() & 0o077 != 0 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub fn serve(hub: Arc<Hub>, sock: &Path) -> io::Result<()> {
    let dir = sock.parent().ok_or_else(|| io::Error::other("socket path has no parent"))?;
    ensure_private_dir(dir)?;
    // The database lock means any existing socket file is stale
    let _ = fs::remove_file(sock);
    let listener = UnixListener::bind(sock)?;
    fs::set_permissions(sock, fs::Permissions::from_mode(0o600))?;

    {
        let h = hub.clone();
        thread::spawn(move || {
            loop {
                thread::sleep(Duration::from_secs(300));
                if let Err(e) = h.store.maintain() {
                    warn!("maintenance failed: {e}");
                }
            }
        });
    }

    for conn in listener.incoming() {
        match conn {
            Ok(c) => {
                let h = hub.clone();
                thread::spawn(move || {
                    if let Err(e) = handle(&h, c) {
                        if !matches!(e.kind(), io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe) {
                            warn!("client error: {e}");
                        }
                    }
                });
            }
            Err(e) => warn!("accept failed: {e}"),
        }
    }
    Ok(())
}

fn handle(hub: &Hub, stream: UnixStream) -> io::Result<()> {
    let mut rd = BufReader::new(stream.try_clone()?);
    let mut wr = stream;
    loop {
        let req: Request = match read_head(&mut rd) {
            Ok(Some(r)) => r,
            Ok(None) => return Ok(()),
            Err(e) => {
                let _ = write_msg(&mut wr, &Response::err(&e), &[]);
                return Err(e);
            }
        };
        match req {
            Request::Put { mime, source, len } => {
                if len > MAX_ENTRY {
                    // Cant resync the stream after refusing a body, so hang up
                    write_msg(&mut wr, &Response::err("entry too large"), &[])?;
                    return Ok(());
                }
                let mut buf = vec![0u8; len as usize];
                rd.get_ref().set_read_timeout(Some(Duration::from_secs(30)))?;
                rd.read_exact(&mut buf)?;
                rd.get_ref().set_read_timeout(None)?;
                let mime = mime.unwrap_or_else(|| sniff_mime(&buf).to_string());
                let src = source.as_deref().unwrap_or("unknown");
                let resp = match hub.ingest(&mime, src, &buf) {
                    Ok(Some((id, dup))) => Response { id: Some(id), dup: Some(dup), ..Response::ok() },
                    Ok(None) => Response::ok(),
                    Err(e) => Response::err(e),
                };
                write_msg(&mut wr, &resp, &[])?;
            }
            Request::Watch => {
                write_msg(&mut wr, &Response::ok(), &[])?;
                hub.subscribe(wr.try_clone()?);
                // Block until the client hangs up
                while let Ok(Some(_)) = read_head::<_, Request>(&mut rd) {}
                return Ok(());
            }
            other => match dispatch(&hub.store, other) {
                Ok((resp, body)) => write_msg(&mut wr, &resp, &body)?,
                Err(e) => write_msg(&mut wr, &Response::err(e), &[])?,
            },
        }
    }
}

fn or50(n: u32) -> u32 {
    if n == 0 { 50 } else { n }
}

fn dispatch(s: &Store, req: Request) -> Res<(Response, Vec<u8>)> {
    let mut resp = Response::ok();
    let mut body = Vec::new();
    match req {
        Request::Get { id } => match s.get(id)? {
            Some((mime, data)) => {
                resp.mime = Some(mime);
                resp.len = Some(data.len() as u64);
                body = data;
            }
            None => return Err("not found".into()),
        },
        Request::List { limit, offset, pinned } => resp.items = Some(s.list(or50(limit), offset, pinned)?),
        Request::Search { pattern, limit, icase, literal } => {
            resp.items = Some(s.search(&pattern, literal, icase, or50(limit) as usize)?)
        }
        Request::Pin { id, pinned } => s.pin(id, pinned)?,
        Request::Del { id } => s.del(id)?,
        Request::Wipe { keep_pinned } => s.wipe(keep_pinned)?,
        Request::Stats => resp.stats = Some(s.stats()?),
        Request::Put { .. } | Request::Watch => return Err("unexpected request".into()),
    }
    Ok((resp, body))
}
