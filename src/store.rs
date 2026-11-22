// SQLite history with separate writer and read-only connections in WAL mode,
// so a long search never blocks ingestion. Payload is the last column and
// listings never select it, so they skip the overflow pages of big blobs
use crate::proto::{Item, MAX_ENTRY, Res, Stats};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params};
use std::{
    borrow::Cow,
    fs::{File, OpenOptions},
    path::Path,
    sync::{Mutex, MutexGuard},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const SCHEMA_VERSION: i32 = 1;
// Smaller entries stay raw so search needs no decompression
const MIN_COMPRESS: usize = 256;

pub struct Config {
    pub max_entries: usize,
    pub max_bytes: u64,
}

pub struct Store {
    w: Mutex<Connection>,
    r: Mutex<Connection>,
    cfg: Config,
    _lock: File,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn open_private(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600).open(path)
}

impl Store {
    pub fn open(dir: &Path, cfg: Config) -> Res<Self> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;

        // One daemon per database
        let lock = open_private(&dir.join("yacht.lock"))?;
        lock.try_lock().map_err(|e| format!("another yacht daemon owns this database: {e}"))?;

        // Create the file as 0600 before SQLite does, since it would use the umask
        let path = dir.join("hist.db");
        drop(open_private(&path)?);

        let mut w = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        w.busy_timeout(Duration::from_secs(5))?;
        // Only effective on a brand-new database file
        w.execute_batch("PRAGMA page_size = 4096; PRAGMA auto_vacuum = INCREMENTAL;")?;
        let mode: String = w.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(format!("could not enable WAL (got {mode})").into());
        }
        w.execute_batch(
            "PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -16384;
             PRAGMA mmap_size = 268435456;
             PRAGMA journal_size_limit = 4194304;",
        )?;

        let version: i32 = w.pragma_query_value(None, "user_version", |r| r.get(0))?;
        match version {
            0 => migrate_v1(&mut w)?,
            v if v == SCHEMA_VERSION => {}
            v => return Err(format!("unsupported schema version {v}").into()),
        }

        let r = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        r.busy_timeout(Duration::from_secs(5))?;
        r.execute_batch("PRAGMA cache_size = -16384; PRAGMA mmap_size = 268435456;")?;

        Ok(Self { w: Mutex::new(w), r: Mutex::new(r), cfg, _lock: lock })
    }

    // Ok(None) means blank text, which is ignored
    pub fn put(&self, mime: &str, source: &str, data: &[u8]) -> Res<Option<(i64, bool)>> {
        if data.is_empty() || data.len() as u64 > MAX_ENTRY {
            return Err("empty or oversized entry".into());
        }
        let is_text = is_text_mime(mime);
        if is_text && data.iter().all(|b| b.is_ascii_whitespace()) {
            return Ok(None);
        }

        let mut h = blake3::Hasher::new();
        h.update(mime.as_bytes());
        h.update(&[0]);
        h.update(data);
        let full = h.finalize();
        let hash = &full.as_bytes()[..16];
        let now = now_ms();

        // Already stored, so bump it to the top
        {
            let w = lock(&self.w);
            let id: Option<i64> = w
                .query_row(
                    "UPDATE hist SET used_at = ?1 WHERE hash = ?2 RETURNING id",
                    params![now, hash],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(id) = id {
                return Ok(Some((id, true)));
            }
        }

        // Compress outside the writer lock
        let (codec, stored) = encode(mime, data);
        let preview = make_preview(mime, is_text, data);

        let mut w = lock(&self.w);
        let tx = w.transaction()?;
        tx.execute("INSERT OR IGNORE INTO mime(name) VALUES (?1)", [mime])?;
        let mime_id: i64 = tx.query_row("SELECT id FROM mime WHERE name = ?1", [mime], |r| r.get(0))?;
        // ON CONFLICT covers two identical puts racing past the fast path
        let id: i64 = tx.query_row(
            "INSERT INTO hist(hash, mime_id, is_text, created_at, used_at, size, codec, source, preview, payload)
             VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(hash) DO UPDATE SET used_at = excluded.used_at
             RETURNING id",
            params![hash, mime_id, is_text, now, data.len() as i64, codec, source, preview, &*stored],
            |r| r.get(0),
        )?;
        prune(&tx, &self.cfg)?;
        tx.commit()?;
        Ok(Some((id, false)))
    }

    pub fn get(&self, id: Option<i64>) -> Res<Option<(String, Vec<u8>)>> {
        let base = "SELECT m.name, h.codec, h.size, h.payload FROM hist h JOIN mime m ON m.id = h.mime_id";
        let r = lock(&self.r);
        let row = match id {
            Some(id) => r
                .query_row(&format!("{base} WHERE h.id = ?1"), [id], blob_row)
                .optional()?,
            None => r
                .query_row(&format!("{base} ORDER BY h.used_at DESC, h.id DESC LIMIT 1"), [], blob_row)
                .optional()?,
        };
        match row {
            Some((mime, codec, size, blob)) => Ok(Some((mime, decode(codec, size, blob)?))),
            None => Ok(None),
        }
    }

    pub fn list(&self, limit: u32, offset: u32, pinned_only: bool) -> Res<Vec<Item>> {
        let filter = if pinned_only { "WHERE h.pinned = 1" } else { "" };
        let sql = format!("{SEL} {filter} ORDER BY h.used_at DESC, h.id DESC LIMIT ?1 OFFSET ?2");
        let r = lock(&self.r);
        let mut st = r.prepare_cached(&sql)?;
        let rows = st.query_map(params![limit, offset], item)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    // Streams newest first and stops at limit. The regex crate is linear time,
    // so hostile patterns are safe
    pub fn search(&self, pat: &str, literal: bool, icase: bool, limit: usize) -> Res<Vec<Item>> {
        let pat = if literal { regex::escape(pat) } else { pat.to_string() };
        let re = regex::bytes::RegexBuilder::new(&pat)
            .case_insensitive(icase)
            .size_limit(10 << 20)
            .build()?;

        let r = lock(&self.r);
        let mut st = r.prepare_cached(
            "SELECT h.id, m.name, h.size, h.preview, h.pinned, h.used_at, h.source, h.is_text,
                    length(h.payload), h.codec, h.payload
             FROM hist h JOIN mime m ON m.id = h.mime_id
             WHERE h.is_text = 1
             ORDER BY h.used_at DESC, h.id DESC",
        )?;
        let mut rows = st.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let codec: i64 = row.get(9)?;
            let size: i64 = row.get(2)?;
            let blob = row.get_ref(10)?.as_blob()?;
            let hit = if codec == 0 {
                re.is_match(blob) // match in place, no copy
            } else {
                re.is_match(&zstd::bulk::decompress(blob, size as usize)?)
            };
            if hit {
                out.push(item(row)?);
                if out.len() >= limit {
                    break;
                }
            }
        }
        Ok(out)
    }

    pub fn pin(&self, id: i64, pinned: bool) -> Res<()> {
        let n = lock(&self.w).execute("UPDATE hist SET pinned = ?2 WHERE id = ?1", params![id, pinned])?;
        if n == 0 { Err("no such entry".into()) } else { Ok(()) }
    }

    pub fn del(&self, id: i64) -> Res<()> {
        let n = lock(&self.w).execute("DELETE FROM hist WHERE id = ?1", [id])?;
        if n == 0 { Err("no such entry".into()) } else { Ok(()) }
    }

    pub fn wipe(&self, keep_pinned: bool) -> Res<()> {
        let w = lock(&self.w);
        w.execute(if keep_pinned { "DELETE FROM hist WHERE pinned = 0" } else { "DELETE FROM hist" }, [])?;
        w.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA incremental_vacuum;")?;
        Ok(())
    }

    pub fn stats(&self) -> Res<Stats> {
        let r = lock(&self.r);
        Ok(r.query_row(
            "SELECT COUNT(*), COALESCE(SUM(pinned), 0), COALESCE(SUM(size), 0), COALESCE(SUM(length(payload)), 0) FROM hist",
            [],
            |r| {
                Ok(Stats {
                    entries: r.get::<_, i64>(0)? as u64,
                    pinned: r.get::<_, i64>(1)? as u64,
                    raw_bytes: r.get::<_, i64>(2)? as u64,
                    stored_bytes: r.get::<_, i64>(3)? as u64,
                })
            },
        )?)
    }

    // Reclaim free pages and trim the WAL
    pub fn maintain(&self) -> Res<()> {
        lock(&self.w).execute_batch(
            "PRAGMA wal_checkpoint(TRUNCATE); PRAGMA incremental_vacuum(1024); PRAGMA optimize;",
        )?;
        Ok(())
    }
}

const SEL: &str = "SELECT h.id, m.name, h.size, h.preview, h.pinned, h.used_at, h.source, h.is_text, length(h.payload)
                   FROM hist h JOIN mime m ON m.id = h.mime_id";

fn item(r: &Row) -> rusqlite::Result<Item> {
    Ok(Item {
        id: r.get(0)?,
        mime: r.get(1)?,
        size: r.get::<_, i64>(2)? as u64,
        preview: r.get(3)?,
        pinned: r.get(4)?,
        used_at: r.get(5)?,
        source: r.get(6)?,
        text: r.get(7)?,
        stored: r.get::<_, i64>(8)? as u64,
    })
}

fn blob_row(r: &Row) -> rusqlite::Result<(String, i64, i64, Vec<u8>)> {
    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
}

fn migrate_v1(conn: &mut Connection) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    tx.execute_batch(
        "CREATE TABLE mime (
             id   INTEGER PRIMARY KEY,
             name TEXT NOT NULL UNIQUE
         );
         CREATE TABLE hist (
             id         INTEGER PRIMARY KEY,
             hash       BLOB    NOT NULL,                 -- blake3(mime, data)[..16]
             mime_id    INTEGER NOT NULL REFERENCES mime(id),
             is_text    INTEGER NOT NULL,                 -- 1 = searchable text
             pinned     INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1)),
             created_at INTEGER NOT NULL,                 -- unix ms
             used_at    INTEGER NOT NULL,                 -- unix ms, bumped on re-copy
             size       INTEGER NOT NULL,                 -- uncompressed bytes
             codec      INTEGER NOT NULL,                 -- 0 raw, 1 zstd
             source     TEXT    NOT NULL,                 -- who copied it
             preview    TEXT    NOT NULL,
             payload    BLOB    NOT NULL                  -- keep last
         );
         CREATE UNIQUE INDEX hist_hash ON hist(hash);
         CREATE INDEX hist_used ON hist(used_at DESC, id DESC);",
    )?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()
}

// Drops the oldest unpinned rows beyond max_entries, then beyond max_bytes of
// stored size. Pinned rows are exempt
fn prune(c: &Connection, cfg: &Config) -> rusqlite::Result<usize> {
    let mut n = c.execute(
        "DELETE FROM hist WHERE id IN (
             SELECT id FROM hist WHERE pinned = 0
             ORDER BY used_at DESC, id DESC LIMIT -1 OFFSET ?1)",
        [cfg.max_entries as i64],
    )?;
    n += c.execute(
        "DELETE FROM hist WHERE id IN (
             SELECT id FROM (
                 SELECT id, SUM(length(payload)) OVER (ORDER BY used_at DESC, id DESC) AS run
                 FROM hist WHERE pinned = 0)
             WHERE run > ?1)",
        [cfg.max_bytes as i64],
    )?;
    Ok(n)
}

fn already_compressed(mime: &str, d: &[u8]) -> bool {
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/webp" | "image/gif" | "image/avif" | "image/heic"
    ) || mime.starts_with("video/")
        || mime.starts_with("audio/")
        || d.starts_with(&[0x1f, 0x8b])            // gzip
        || d.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) // zstd
        || d.starts_with(b"PK\x03\x04")            // zip
        || d.starts_with(b"\xfd7zXZ")              // xz
}

fn encode<'a>(mime: &str, data: &'a [u8]) -> (i64, Cow<'a, [u8]>) {
    if data.len() < MIN_COMPRESS || already_compressed(mime, data) {
        return (0, Cow::Borrowed(data));
    }
    // Slower, tighter levels for small entries
    let level = match data.len() {
        0..=262_144 => 19,
        262_145..=4_194_304 => 12,
        _ => 6,
    };
    match zstd::bulk::compress(data, level) {
        // Keep only if we save at least ~6%
        Ok(c) if c.len() + c.len() / 16 < data.len() => (1, Cow::Owned(c)),
        _ => (0, Cow::Borrowed(data)),
    }
}

fn decode(codec: i64, size: i64, blob: Vec<u8>) -> Res<Vec<u8>> {
    match codec {
        0 => Ok(blob),
        1 => Ok(zstd::bulk::decompress(&blob, size as usize)?),
        c => Err(format!("unknown codec {c}").into()),
    }
}

pub fn is_text_mime(m: &str) -> bool {
    m.starts_with("text/")
        || m.ends_with("+json")
        || m.ends_with("+xml")
        || matches!(m, "application/json" | "application/xml" | "application/javascript" | "application/x-sh")
}

pub fn sniff_mime(d: &[u8]) -> &'static str {
    if d.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if d.starts_with(&[0xff, 0xd8, 0xff]) {
        "image/jpeg"
    } else if d.starts_with(b"GIF87a") || d.starts_with(b"GIF89a") {
        "image/gif"
    } else if d.len() >= 12 && &d[..4] == b"RIFF" && &d[8..12] == b"WEBP" {
        "image/webp"
    } else if std::str::from_utf8(d).is_ok() {
        "text/plain;charset=utf-8"
    } else {
        "application/octet-stream"
    }
}

fn make_preview(mime: &str, is_text: bool, d: &[u8]) -> String {
    if is_text {
        let s = String::from_utf8_lossy(&d[..d.len().min(1024)]);
        let (mut out, mut n, mut gap) = (String::new(), 0usize, false);
        for ch in s.chars() {
            if ch.is_whitespace() {
                gap = !out.is_empty();
                continue;
            }
            if gap {
                out.push(' ');
                gap = false;
                n += 1;
            }
            out.push(if ch.is_control() { '\u{fffd}' } else { ch });
            n += 1;
            if n >= 200 {
                break;
            }
        }
        out
    } else if d.len() >= 24 && d.starts_with(b"\x89PNG\r\n\x1a\n") {
        let w = u32::from_be_bytes([d[16], d[17], d[18], d[19]]);
        let h = u32::from_be_bytes([d[20], d[21], d[22], d[23]]);
        format!("[{mime} {w}x{h}]")
    } else {
        format!("[{mime}]")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_dedupe_search() {
        let dir = std::env::temp_dir().join(format!("yacht-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s = Store::open(&dir, Config { max_entries: 100, max_bytes: 1 << 30 }).unwrap();

        let big = "hello world foo bar baz\n".repeat(200);
        let (id, dup) = s.put("text/plain", "t", big.as_bytes()).unwrap().unwrap();
        assert!(!dup);
        let (id2, dup2) = s.put("text/plain", "t", big.as_bytes()).unwrap().unwrap();
        assert!(dup2 && id == id2);

        s.put("text/plain", "t", b"short needle text").unwrap();
        s.put("image/png", "t", b"\x89PNG\r\n\x1a\n0000000000000000").unwrap();

        let st = s.stats().unwrap();
        assert_eq!(st.entries, 3);
        assert!(st.stored_bytes < st.raw_bytes);

        let (_, data) = s.get(Some(id)).unwrap().unwrap();
        assert_eq!(data, big.as_bytes());

        let hits = s.search("n.edle", false, false, 10).unwrap();
        assert_eq!(hits.len(), 1);
        let hits = s.search("FOO\\s+BAR", false, true, 10).unwrap();
        assert_eq!(hits.len(), 1); // found inside the zstd-compressed row
        let _ = std::fs::remove_dir_all(&dir);
    }
}
