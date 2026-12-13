use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use rusqlite::{params, Connection, OptionalExtension};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Mutex;

const COMPRESS_THRESHOLD: usize = 512;

pub struct CacheDb {
    conn: Mutex<Connection>,
}

fn encode_payload(payload: &[u8]) -> Result<(i64, Vec<u8>), String> {
    if payload.len() > COMPRESS_THRESHOLD {
        let mut enc = GzEncoder::new(Vec::with_capacity(payload.len() / 2), Compression::fast());
        enc.write_all(payload)
            .map_err(|e| format!("gzip encode error: {e}"))?;
        let out = enc
            .finish()
            .map_err(|e| format!("gzip finish error: {e}"))?;
        Ok((1, out))
    } else {
        Ok((0, payload.to_vec()))
    }
}

fn decode_payload(compressed: i64, raw: Vec<u8>) -> Option<Vec<u8>> {
    if compressed == 0 {
        Some(raw)
    } else {
        let mut dec = GzDecoder::new(&raw[..]);
        let mut out = Vec::with_capacity(raw.len().saturating_mul(2));
        dec.read_to_end(&mut out).ok()?;
        Some(out)
    }
}

impl CacheDb {
    pub fn open(data_dir: &Path) -> Result<Self, String> {
        if !data_dir.as_os_str().is_empty() {
            std::fs::create_dir_all(data_dir)
                .map_err(|e| format!("create_dir_all({}): {e}", data_dir.display()))?;
        }
        let db_path = data_dir.join("cache.db");
        let conn = Connection::open(&db_path)
            .map_err(|e| format!("open({}): {e}", db_path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA temp_store=MEMORY;
             PRAGMA cache_size=-16000;
             CREATE TABLE IF NOT EXISTS kv_cache (
                 ns TEXT NOT NULL,
                 k TEXT NOT NULL,
                 updated_at INTEGER NOT NULL,
                 last_used INTEGER NOT NULL,
                 compressed INTEGER NOT NULL,
                 payload BLOB NOT NULL,
                 PRIMARY KEY (ns, k)
             );
             CREATE INDEX IF NOT EXISTS idx_kv_lru ON kv_cache(ns, last_used);",
        )
        .map_err(|e| format!("sqlite init error: {e}"))?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn get(&self, ns: &str, k: &str, touch_ms: i64) -> Option<(i64, Vec<u8>)> {
        let conn = self.conn.lock().unwrap();
        let row: Option<(i64, i64, i64, Vec<u8>)> = conn
            .query_row(
                "SELECT updated_at, last_used, compressed, payload FROM kv_cache WHERE ns = ?1 AND k = ?2",
                params![ns, k],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .ok()?;
        let (updated_at, last_used, compressed, raw) = row?;
        let payload = decode_payload(compressed, raw)?;
        if touch_ms > last_used {
            let _ = conn.execute(
                "UPDATE kv_cache SET last_used = ?1 WHERE ns = ?2 AND k = ?3",
                params![touch_ms, ns, k],
            );
        }
        Some((updated_at, payload))
    }

    pub fn put(&self, ns: &str, k: &str, updated_at: i64, payload: &[u8]) -> Result<(), String> {
        let (compressed, blob) = encode_payload(payload)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO kv_cache (ns, k, updated_at, last_used, compressed, payload)
             VALUES (?1, ?2, ?3, ?3, ?4, ?5)
             ON CONFLICT(ns, k) DO UPDATE SET
                 updated_at = excluded.updated_at,
                 last_used = excluded.last_used,
                 compressed = excluded.compressed,
                 payload = excluded.payload",
            params![ns, k, updated_at, compressed, blob],
        )
        .map_err(|e| format!("sqlite put error: {e}"))?;
        Ok(())
    }

    pub fn put_batch(&self, ns: &str, rows: &[(String, i64, Vec<u8>)]) -> Result<(), String> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut prepared_rows: Vec<(&str, i64, i64, Vec<u8>)> = Vec::with_capacity(rows.len());
        for (k, updated_at, payload) in rows {
            let (compressed, blob) = encode_payload(payload)?;
            prepared_rows.push((k.as_str(), *updated_at, compressed, blob));
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn
            .transaction()
            .map_err(|e| format!("sqlite tx start error: {e}"))?;
        {
            let mut stmt = tx
                .prepare_cached(
                    "INSERT INTO kv_cache (ns, k, updated_at, last_used, compressed, payload)
                     VALUES (?1, ?2, ?3, ?3, ?4, ?5)
                     ON CONFLICT(ns, k) DO UPDATE SET
                         updated_at = excluded.updated_at,
                         last_used = excluded.last_used,
                         compressed = excluded.compressed,
                         payload = excluded.payload",
                )
                .map_err(|e| format!("sqlite prepare error: {e}"))?;
            for (k, updated_at, compressed, blob) in &prepared_rows {
                stmt.execute(params![ns, *k, *updated_at, *compressed, blob])
                    .map_err(|e| format!("sqlite batch insert error: {e}"))?;
            }
        }
        tx.commit()
            .map_err(|e| format!("sqlite tx commit error: {e}"))?;
        Ok(())
    }

    pub fn prune_ns(&self, ns: &str, max_entries: usize, cutoff_ms: i64) -> usize {
        let conn = self.conn.lock().unwrap();
        let mut deleted = conn
            .execute(
                "DELETE FROM kv_cache WHERE ns = ?1 AND updated_at < ?2",
                params![ns, cutoff_ms],
            )
            .unwrap_or(0);
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM kv_cache WHERE ns = ?1",
                params![ns],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let count_usize = count.max(0) as usize;
        if count_usize > max_entries {
            let excess = (count_usize - max_entries) as i64;
            deleted += conn
                .execute(
                    "DELETE FROM kv_cache
                     WHERE rowid IN (
                         SELECT rowid FROM kv_cache
                         WHERE ns = ?1
                         ORDER BY last_used ASC, updated_at ASC
                         LIMIT ?2
                     )",
                    params![ns, excess],
                )
                .unwrap_or(0);
        }
        deleted
    }

    pub fn count_ns(&self, ns: &str) -> usize {
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM kv_cache WHERE ns = ?1",
                params![ns],
                |r| r.get(0),
            )
            .unwrap_or(0);
        count.max(0) as usize
    }

    pub fn checkpoint_truncate(&self) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tv_cache_db_test_{tag}_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn open_put_get_handles_uncompressed_and_compressed_payloads() {
        let dir = temp_dir("put_get");
        let db = CacheDb::open(&dir).expect("open cache.db");
        assert!(dir.join("cache.db").exists());

        let small = br#"{"ok":true}"#;
        db.put("tmdb", "small", 1000, small).unwrap();
        let (ts_small, got_small) = db.get("tmdb", "small", 1100).expect("small hit");
        assert_eq!(ts_small, 1000);
        assert_eq!(got_small, small);

        let large = "large-json-payload-".repeat(80);
        assert!(large.len() > COMPRESS_THRESHOLD);
        db.put("tmdb", "large", 2000, large.as_bytes()).unwrap();
        {
            let conn = db.conn.lock().unwrap();
            let comp: i64 = conn
                .query_row(
                    "SELECT compressed FROM kv_cache WHERE ns = 'tmdb' AND k = 'large'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(comp, 1, "payload > 512 bytes should be gzip-compressed");
        }
        let (ts_large, got_large) = db.get("tmdb", "large", 2100).expect("large hit");
        assert_eq!(ts_large, 2000);
        assert_eq!(got_large, large.as_bytes());

        // Upsert overwrites cleanly
        db.put("tmdb", "small", 3000, b"updated").unwrap();
        let (ts_upd, got_upd) = db.get("tmdb", "small", 3100).expect("updated hit");
        assert_eq!(ts_upd, 3000);
        assert_eq!(got_upd, b"updated");
        assert_eq!(db.count_ns("tmdb"), 2);
        assert_eq!(db.count_ns("other"), 0);

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn put_batch_and_prune_ns_enforce_ttl_and_lru() {
        let dir = temp_dir("batch_prune");
        let db = CacheDb::open(&dir).expect("open cache.db");

        let rows = vec![
            ("expired".to_string(), 100, b"old".to_vec()),
            ("k1".to_string(), 1000, b"v1".to_vec()),
            ("k2".to_string(), 1010, b"v2".to_vec()),
            ("k3".to_string(), 1020, b"v3".to_vec()),
            ("k4".to_string(), 1030, b"v4".to_vec()),
        ];
        db.put_batch("tmdb", &rows).unwrap();
        assert_eq!(db.count_ns("tmdb"), 5);

        // Touch k1 so its last_used becomes newest (2000), making k2 the oldest LRU among fresh entries
        let (_, v1) = db.get("tmdb", "k1", 2000).expect("k1 hit");
        assert_eq!(v1, b"v1");

        // Unrelated namespace must not be affected
        db.put("other", "keep", 50, b"stay").unwrap();

        // Prune: cutoff 500 removes "expired" (100 < 500), max_entries 3 evicts "k2" (oldest last_used=1010)
        let deleted = db.prune_ns("tmdb", 3, 500);
        assert_eq!(deleted, 2);
        assert_eq!(db.count_ns("tmdb"), 3);
        assert!(db.get("tmdb", "expired", 3000).is_none());
        assert!(db.get("tmdb", "k2", 3000).is_none());
        assert!(db.get("tmdb", "k1", 3000).is_some());
        assert!(db.get("tmdb", "k3", 3000).is_some());
        assert!(db.get("tmdb", "k4", 3000).is_some());
        assert_eq!(db.count_ns("other"), 1);

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn checkpoint_truncate_compacts_wal() {
        let dir = temp_dir("checkpoint_wal");
        let db = CacheDb::open(&dir).expect("open cache.db");

        let payload = "wal-compact-payload-".repeat(60);
        let rows: Vec<(String, i64, Vec<u8>)> = (0..120)
            .map(|i| (format!("k{i}"), 1000 + i, payload.as_bytes().to_vec()))
            .collect();
        db.put_batch("tmdb", &rows).unwrap();
        db.checkpoint_truncate();

        let wal_len = std::fs::metadata(dir.join("cache.db-wal"))
            .map(|m| m.len())
            .unwrap_or(0);
        assert_eq!(wal_len, 0, "cache.db-wal should be compacted to 0 bytes");

        let (ts, got) = db.get("tmdb", "k42", 2000).expect("k42 readable after checkpoint");
        assert_eq!(ts, 1042);
        assert_eq!(got, payload.as_bytes());

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
