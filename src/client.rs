use crate::proto::{Request, Res, Response, read_head, sock_path, write_msg};
use std::{
    io::{BufReader, Read},
    os::unix::net::UnixStream,
};

pub fn call(req: &Request, body: &[u8]) -> Res<(Response, Vec<u8>)> {
    let s = UnixStream::connect(sock_path()).map_err(|e| {
        format!("cannot reach yacht daemon at {}: {e} (is `yacht daemon` running?)", sock_path().display())
    })?;
    let mut rd = BufReader::new(s.try_clone()?);
    let mut wr = s;
    write_msg(&mut wr, req, body)?;
    let resp: Response = read_head(&mut rd)?.ok_or("daemon closed the connection")?;
    let mut data = Vec::new();
    if let Some(n) = resp.len {
        data = vec![0u8; n as usize];
        rd.read_exact(&mut data)?;
    }
    if !resp.ok {
        return Err(resp.error.unwrap_or_else(|| "unknown daemon error".into()).into());
    }
    Ok((resp, data))
}

// A None mime is sniffed by the daemon. Returns None when the daemon ignores
// blank text
pub fn put(mime: Option<String>, source: &str, data: &[u8]) -> Res<Option<i64>> {
    let req = Request::Put { mime, source: Some(source.to_string()), len: data.len() as u64 };
    Ok(call(&req, data)?.0.id)
}
