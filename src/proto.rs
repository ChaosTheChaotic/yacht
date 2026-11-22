// Wire protocol is one JSON header line ending in a newline, then len raw bytes
// if the header sets len. Replies have the same shape. See PROTOCOL.md
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    io::{self, BufRead, Read, Write},
    path::PathBuf,
};

pub type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub const MAX_ENTRY: u64 = 64 << 20;
const MAX_HEADER: u64 = 1 << 20;

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    // Followed by len bytes. A missing mime is sniffed
    Put {
        mime: Option<String>,
        source: Option<String>,
        len: u64,
    },
    // A missing id means newest
    Get { id: Option<i64> },
    List {
        #[serde(default)]
        limit: u32,
        #[serde(default)]
        offset: u32,
        #[serde(default)]
        pinned: bool,
    },
    Search {
        pattern: String,
        #[serde(default)]
        limit: u32,
        #[serde(default)]
        icase: bool,
        #[serde(default)]
        literal: bool,
    },
    Pin { id: i64, pinned: bool },
    Del { id: i64 },
    Wipe {
        #[serde(default)]
        keep_pinned: bool,
    },
    Stats,
    // Turns the connection into a push stream of put events
    Watch,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Item {
    pub id: i64,
    pub mime: String,
    // Uncompressed bytes
    pub size: u64,
    // Bytes on disk
    pub stored: u64,
    pub preview: String,
    pub pinned: bool,
    pub text: bool,
    // Unix ms of the last copy
    pub used_at: i64,
    pub source: String,
}

#[derive(Serialize, Deserialize, Debug, Default)]
pub struct Stats {
    pub entries: u64,
    pub pinned: u64,
    pub raw_bytes: u64,
    pub stored_bytes: u64,
}

#[derive(Serialize, Deserialize, Debug, Default)]
pub struct Response {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dup: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub len: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<Vec<Item>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stats: Option<Stats>,
    // Set on pushed watch messages
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

impl Response {
    pub fn ok() -> Self {
        Self { ok: true, ..Self::default() }
    }
    pub fn err(e: impl std::fmt::Display) -> Self {
        Self { ok: false, error: Some(e.to_string()), ..Self::default() }
    }
}

pub fn write_msg<W: Write, T: Serialize>(w: &mut W, head: &T, body: &[u8]) -> io::Result<()> {
    let mut line = serde_json::to_vec(head).map_err(io::Error::other)?;
    line.push(b'\n');
    w.write_all(&line)?;
    w.write_all(body)?;
    w.flush()
}

// Ok(None) on clean EOF
pub fn read_head<R: BufRead, T: DeserializeOwned>(r: &mut R) -> io::Result<Option<T>> {
    let mut line = Vec::new();
    let n = r.by_ref().take(MAX_HEADER).read_until(b'\n', &mut line)?;
    if n == 0 {
        return Ok(None);
    }
    if line.last() != Some(&b'\n') {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "header truncated or too long"));
    }
    serde_json::from_slice(&line)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

// Must be private to the user
pub fn sock_dir() -> PathBuf {
    match dirs::runtime_dir() {
        Some(d) => d.join("yacht"),
        // No runtime dir on a bare TTY login, so the daemon checks ownership and mode
        None => PathBuf::from(format!("/tmp/yacht-{}", unsafe { libc::geteuid() })),
    }
}

pub fn sock_path() -> PathBuf {
    match std::env::var_os("YACHT_SOCK") {
        Some(p) => p.into(),
        None => sock_dir().join("yacht.sock"),
    }
}

pub fn human(n: u64) -> String {
    const U: [&str; 4] = ["B", "K", "M", "G"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < 3 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{n}B") } else { format!("{v:.1}{}", U[i]) }
}
