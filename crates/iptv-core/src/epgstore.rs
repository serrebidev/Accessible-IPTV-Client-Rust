//! `SQLite` EPG store (port of the Python client's guide
//! database): the loaded XMLTV guide is mirrored into a database
//! beside the config so now/next, per-channel schedules, and
//! programme search survive restarts and answer from SQL.
//!
//! Imports are per source, like Python's: each source's channels
//! are tracked under the source's key, a re-import replaces only
//! that source's contribution, and a source that fails or is left
//! out of a run keeps its previously stored guide (audit E04).

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension as _};

use crate::epg::{canonicalize_name, strip_noise_words, EpgChannel, EpgGuide, NowNext, Programme};

/// A guide database at one path.
pub struct EpgStore {
    conn: Connection,
}

/// The normalized channel name Python stores beside each guide
/// channel (`canonicalize_name(strip_noise_words(name))`): the
/// main-window EPG search matches channel names against it.
fn norm_name(display_name: &str) -> String {
    canonicalize_name(&strip_noise_words(display_name))
}

/// Rebuild a programmes table written by the Python client
/// (`channel_id` plus UTC text times) in this store's shape
/// (`channel` plus epoch seconds), keeping every parseable row.
/// The two builds share one database path, and the schema batch
/// in `open` indexes `programmes(channel, ...)` — on a Python
/// database that failed every open, so no guide ever loaded.
fn convert_python_programmes(conn: &Connection) -> Result<(), String> {
    let columns: Vec<String> = {
        let mut statement = conn
            .prepare("PRAGMA table_info(programmes)")
            .map_err(|e| e.to_string())?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|e| e.to_string())?;
        let mut names = Vec::new();
        for row in rows {
            names.push(row.map_err(|e| e.to_string())?);
        }
        names
    };
    if !columns.iter().any(|c| c == "channel_id") || columns.iter().any(|c| c == "channel") {
        return Ok(());
    }
    // Python stores UTC as "%Y%m%d%H%M%S" text; rebuild the dashed
    // form SQLite's unixepoch() parses.
    let epoch = |col: &str| {
        format!(
            "CAST(unixepoch(substr({col},1,4)||'-'||substr({col},5,2)||'-'||substr({col},7,2)
             ||' '||substr({col},9,2)||':'||substr({col},11,2)||':'||substr({col},13,2)) AS INTEGER)"
        )
    };
    conn.execute_batch(&format!(
        "ALTER TABLE programmes RENAME TO programmes_python;
         CREATE TABLE programmes (
             channel TEXT NOT NULL,
             start INTEGER NOT NULL,
             stop INTEGER NOT NULL,
             title TEXT NOT NULL,
             description TEXT NOT NULL,
             episode TEXT NOT NULL DEFAULT '',
             subtitle TEXT NOT NULL DEFAULT ''
         );
         INSERT INTO programmes (channel, start, stop, title, description, episode, subtitle)
             SELECT channel_id, {start}, {stop}, COALESCE(title, ''),
                    COALESCE(description, ''), COALESCE(episode, ''), COALESCE(subtitle, '')
             FROM programmes_python
             WHERE length(start) >= 14 AND length(end) >= 14;
         DROP TABLE programmes_python;",
        start = epoch("start"),
        stop = epoch("end"),
    ))
    .map_err(|e| e.to_string())
}

impl EpgStore {
    /// Open (creating if needed) the store and ensure the schema,
    /// migrating databases written before per-source tracking.
    ///
    /// # Errors
    /// Returns the `SQLite` error text when the database cannot be
    /// opened or the schema cannot be created.
    pub fn open(path: &Path) -> Result<Self, String> {
        let conn = Connection::open(path).map_err(|e| e.to_string())?;
        let _ = conn.busy_timeout(Duration::from_secs(20));
        // Python's PRAGMA_IMPORT set, applied before the schema so
        // auto_vacuum can take effect on a fresh database. The big
        // page cache, mmap and NORMAL synchronous are what make a
        // several-hundred-thousand-programme import survivable;
        // with SQLite defaults the same import took 773 s where
        // Python's whole parse+import took 290 s (audit 0067).
        // Failures are ignored per statement, as Python does.
        for pragma in [
            "PRAGMA auto_vacuum=INCREMENTAL;",
            "PRAGMA journal_mode=WAL;",
            "PRAGMA synchronous=NORMAL;",
            "PRAGMA temp_store=MEMORY;",
            "PRAGMA mmap_size=268435456;",
            "PRAGMA cache_size=-131072;",
            "PRAGMA wal_autocheckpoint=0;",
        ] {
            let _ = conn.execute_batch(pragma);
        }
        convert_python_programmes(&conn)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS channels (
                 id TEXT PRIMARY KEY,
                 display_name TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS programmes (
                 channel TEXT NOT NULL,
                 start INTEGER NOT NULL,
                 stop INTEGER NOT NULL,
                 title TEXT NOT NULL,
                 description TEXT NOT NULL,
                 episode TEXT NOT NULL DEFAULT '',
                 subtitle TEXT NOT NULL DEFAULT ''
             );
             CREATE INDEX IF NOT EXISTS idx_programmes_channel_start
                 ON programmes(channel, start);
             CREATE INDEX IF NOT EXISTS idx_programmes_title
                 ON programmes(title);
             CREATE TABLE IF NOT EXISTS channel_sources (
                 channel_id TEXT NOT NULL,
                 source_key TEXT NOT NULL,
                 PRIMARY KEY (channel_id, source_key)
             );",
        )
        .map_err(|e| e.to_string())?;
        let store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    /// Add the columns per-source imports need to databases from
    /// older builds, backfill normalized names once, and make
    /// programme slots unique so the upsert can conflict on them.
    ///
    /// Several connections can open the same older database at
    /// once, so the check and the changes share one write lock. A
    /// current database takes none: an import can hold it for long.
    fn migrate(&self) -> Result<(), String> {
        if self.schema_is_current()? {
            return Ok(());
        }
        self.conn
            .execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| e.to_string())?;
        let result = self
            .migrate_locked()
            .and_then(|()| self.conn.execute_batch("COMMIT").map_err(|e| e.to_string()));
        if result.is_err() {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
        result
    }

    fn schema_is_current(&self) -> Result<bool, String> {
        for (table, column) in [
            ("channels", "norm_name"),
            ("channels", "last_seen"),
            ("channels", "xmltv_id"),
            ("programmes", "episode"),
            ("programmes", "subtitle"),
        ] {
            if !self.column_exists(table, column)? {
                return Ok(false);
            }
        }
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index'
                 AND name IN ('idx_programmes_slot', 'idx_programmes_start_cover')",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map(|n| n == 2)
            .map_err(|e| e.to_string())
    }

    #[allow(clippy::too_many_lines)] // one migration per older schema
    fn migrate_locked(&self) -> Result<(), String> {
        let columns: Vec<String> = {
            let mut statement = self
                .conn
                .prepare("PRAGMA table_info(channels)")
                .map_err(|e| e.to_string())?;
            let rows = statement
                .query_map([], |row| row.get::<_, String>(1))
                .map_err(|e| e.to_string())?;
            let mut names = Vec::new();
            for row in rows {
                names.push(row.map_err(|e| e.to_string())?);
            }
            names
        };
        let mut added_norm = false;
        if !columns.iter().any(|c| c == "norm_name") {
            self.conn
                .execute(
                    "ALTER TABLE channels ADD COLUMN norm_name TEXT NOT NULL DEFAULT ''",
                    [],
                )
                .map_err(|e| e.to_string())?;
            added_norm = true;
        }
        if !columns.iter().any(|c| c == "last_seen") {
            self.conn
                .execute("ALTER TABLE channels ADD COLUMN last_seen INTEGER", [])
                .map_err(|e| e.to_string())?;
        }
        // The guide's own id beside a per-source qualified one
        // (Python `channels.xmltv_id`).
        if !self.column_exists("channels", "xmltv_id")? {
            self.conn
                .execute(
                    "ALTER TABLE channels ADD COLUMN xmltv_id TEXT NOT NULL DEFAULT ''",
                    [],
                )
                .map_err(|e| e.to_string())?;
        }
        // Python's store keeps the XMLTV episode number and
        // sub-title (series rerun suppression, guide changes).
        for column in ["episode", "subtitle"] {
            if !self.column_exists("programmes", column)? {
                self.conn
                    .execute(
                        &format!(
                            "ALTER TABLE programmes ADD COLUMN {column} TEXT NOT NULL DEFAULT ''"
                        ),
                        [],
                    )
                    .map_err(|e| e.to_string())?;
            }
        }
        if added_norm {
            let rows: Vec<(String, String)> = {
                let mut statement = self
                    .conn
                    .prepare("SELECT id, display_name FROM channels")
                    .map_err(|e| e.to_string())?;
                let rows = statement
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(|e| e.to_string())?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row.map_err(|e| e.to_string())?);
                }
                out
            };
            let mut update = self
                .conn
                .prepare("UPDATE channels SET norm_name = ?2 WHERE id = ?1")
                .map_err(|e| e.to_string())?;
            for (id, display) in &rows {
                update
                    .execute([id, &norm_name(display)])
                    .map_err(|e| e.to_string())?;
            }
        }
        // Python's upsert keys programmes by (channel, start, stop);
        // older databases can hold duplicate slots, so keep the
        // newest row per slot before enforcing uniqueness. Only a
        // legacy database without the slot index pays for the scan:
        // running it on every open cost 46.8 s on a 672k-programme
        // database where Python opens in 0.08 s (audit 0067) — the
        // same every-open-repair trap Python gates behind version
        // stamps in its own store.
        let slot_index_exists = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'index' AND name = 'idx_programmes_slot'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .is_ok_and(|n| n > 0);
        if !slot_index_exists {
            self.conn
                .execute(
                    "DELETE FROM programmes WHERE rowid NOT IN (
                         SELECT MAX(rowid) FROM programmes GROUP BY channel, start, stop
                     )",
                    [],
                )
                .map_err(|e| e.to_string())?;
        }
        self.conn
            .execute_batch(
                "CREATE UNIQUE INDEX IF NOT EXISTS idx_programmes_slot
                     ON programmes(channel, start, stop);
                 CREATE INDEX IF NOT EXISTS idx_programmes_start_cover
                     ON programmes(start, stop, channel, title);",
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Whether a source other than `source_key` lists `channel_id`.
    fn listed_elsewhere(&self, channel_id: &str, source_key: &str) -> Result<bool, String> {
        self.conn
            .query_row(
                "SELECT 1 FROM channel_sources WHERE channel_id = ?1 AND source_key != ?2 LIMIT 1",
                [channel_id, source_key],
                |_| Ok(()),
            )
            .optional()
            .map(|row| row.is_some())
            .map_err(|e| e.to_string())
    }

    fn column_exists(&self, table: &str, column: &str) -> Result<bool, String> {
        let mut statement = self
            .conn
            .prepare(&format!("PRAGMA table_info({table})"))
            .map_err(|e| e.to_string())?;
        let mut rows = statement.query([]).map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            if row.get::<_, String>(1).map_err(|e| e.to_string())? == column {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Commit one batch of programmes and PASSIVE-checkpoint the
    /// WAL (Python's per-batch cadence during import).
    fn flush_programme_batch(&mut self, batch: &[&Programme]) -> Result<usize, String> {
        let tx = self.conn.transaction().map_err(|e| e.to_string())?;
        let count = insert_programmes(&tx, batch)?;
        tx.commit().map_err(|e| e.to_string())?;
        let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
        Ok(count)
    }

    /// Replace the stored guide with the given one, in a single
    /// transaction. Returns the imported programme count.
    ///
    /// # Errors
    /// Returns the `SQLite` error text on any failed write (the
    /// transaction rolls back, keeping the previous guide).
    pub fn import_guide(&mut self, guide: &EpgGuide) -> Result<usize, String> {
        let tx = self.conn.transaction().map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM channels", [])
            .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM programmes", [])
            .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM channel_sources", [])
            .map_err(|e| e.to_string())?;
        let count = insert_guide_rows(&tx, guide, None, 0)?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(count)
    }

    /// Import one source's guide under its key (Python's
    /// per-source import): this source's channels and programmes
    /// are upserted, channels it no longer lists are forgotten
    /// (deleted only when no other source lists them), programmes
    /// over 14 days old are pruned, and channels no import has
    /// listed for 14 days are retired. Other sources' rows are
    /// never touched. Returns the imported programme count.
    ///
    /// # Errors
    /// Returns the `SQLite` error text on any failed write. Like
    /// Python's importer, batches commit as they complete, so a
    /// failure leaves the batches written so far in place.
    pub fn import_source(
        &mut self,
        source_key: &str,
        guide: &EpgGuide,
        now: i64,
    ) -> Result<usize, String> {
        let listed: Vec<String> = {
            let mut statement = self
                .conn
                .prepare("SELECT channel_id FROM channel_sources WHERE source_key = ?1")
                .map_err(|e| e.to_string())?;
            let rows = statement
                .query_map([source_key], |row| row.get::<_, String>(0))
                .map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| e.to_string())?);
            }
            out
        };
        // Channels first, in their own transaction; programmes
        // follow in Python's batch size (EPG_IMPORT_BATCH), each
        // batch committing and PASSIVE-checkpointing the WAL. One
        // giant transaction over a whole guide is what made a
        // fresh import take 773 s against Python's 290 s combined
        // parse+import (audit 0067).
        let internal = {
            let tx = self.conn.transaction().map_err(|e| e.to_string())?;
            let internal = insert_channels(&tx, guide, Some(source_key), now)?;
            tx.commit().map_err(|e| e.to_string())?;
            internal
        };
        let keep: std::collections::HashSet<&str> = internal.values().map(String::as_str).collect();
        // Programmes go to the source's own copy of their channel; a
        // feed's programmes for a channel it never declared must not
        // overwrite another source's guide (Python's import).
        let mut routed: Vec<Programme> = Vec::new();
        for (raw, programmes) in &guide.programmes {
            let target = match internal.get(raw) {
                Some(target) => target.clone(),
                None if self.listed_elsewhere(raw, source_key)? => continue,
                None => raw.clone(),
            };
            routed.extend(programmes.iter().map(|programme| Programme {
                channel_id: target.clone(),
                ..programme.clone()
            }));
        }
        let mut count = 0_usize;
        let mut batch: Vec<&Programme> = Vec::with_capacity(IMPORT_BATCH);
        for programme in &routed {
            batch.push(programme);
            if batch.len() == IMPORT_BATCH {
                count += self.flush_programme_batch(&batch)?;
                batch.clear();
            }
        }
        if !batch.is_empty() {
            count += self.flush_programme_batch(&batch)?;
        }
        let tx = self.conn.transaction().map_err(|e| e.to_string())?;
        // Forget this source's listing of channels it no longer
        // defines; delete a channel only when no source lists it
        // any more (Python's `_drop_channels_missing_from`).
        for id in listed.iter().filter(|id| !keep.contains(id.as_str())) {
            tx.execute(
                "DELETE FROM channel_sources WHERE channel_id = ?1 AND source_key = ?2",
                [id, source_key],
            )
            .map_err(|e| e.to_string())?;
            let remaining: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM channel_sources WHERE channel_id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .map_err(|e| e.to_string())?;
            if remaining == 0 {
                delete_channel(&tx, id)?;
            }
        }
        // Retire channels no import has listed for 14 days, and
        // prune programmes that ended over 14 days ago (Python's
        // post-import maintenance).
        let cutoff = now - 14 * 86_400;
        let stale: Vec<String> = {
            let mut statement = tx
                .prepare("SELECT id FROM channels WHERE last_seen IS NOT NULL AND last_seen < ?1")
                .map_err(|e| e.to_string())?;
            let rows = statement
                .query_map([cutoff], |row| row.get::<_, String>(0))
                .map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| e.to_string())?);
            }
            out
        };
        for id in &stale {
            delete_channel(&tx, id)?;
        }
        tx.execute("DELETE FROM programmes WHERE stop < ?1", [cutoff])
            .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(count)
    }

    /// Stored channel and programme counts.
    ///
    /// # Errors
    /// Returns the `SQLite` error text when a count query fails.
    pub fn counts(&self) -> Result<(usize, usize), String> {
        let channels: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM channels", [], |row| row.get(0))
            .map_err(|e| e.to_string())?;
        let programmes: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM programmes", [], |row| row.get(0))
            .map_err(|e| e.to_string())?;
        Ok((
            usize::try_from(channels).unwrap_or(0),
            usize::try_from(programmes).unwrap_or(0),
        ))
    }

    /// Whether the store holds any programme at all (Python's
    /// `epg_database_has_programmes`).
    ///
    /// # Errors
    /// Returns the `SQLite` error text when the query fails.
    pub fn has_programmes(&self) -> Result<bool, String> {
        let found: Option<i64> = self
            .conn
            .query_row("SELECT 1 FROM programmes LIMIT 1", [], |row| row.get(0))
            .optional()
            .map_err(|e| e.to_string())?;
        Ok(found.is_some())
    }

    /// Whether the store holds a programme that has not ended,
    /// joined to a known channel (Python's
    /// `epg_database_has_usable_data`): the guide-freshness input
    /// to the automatic-import decision.
    ///
    /// # Errors
    /// Returns the `SQLite` error text when the query fails.
    pub fn has_usable_data(&self, now: i64) -> Result<bool, String> {
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM programmes p JOIN channels c ON c.id = p.channel
                 WHERE p.stop > ?1 LIMIT 1",
                [now],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        Ok(found.is_some())
    }

    /// Every stored guide channel, in first-import order.
    ///
    /// # Errors
    /// Returns the `SQLite` error text when the query fails.
    pub fn channels(&self) -> Result<Vec<EpgChannel>, String> {
        let mut statement = self
            .conn
            .prepare("SELECT id, display_name FROM channels ORDER BY rowid")
            .map_err(|e| e.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok(EpgChannel {
                    id: row.get(0)?,
                    display_name: row.get(1)?,
                })
            })
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| e.to_string())?);
        }
        Ok(out)
    }

    /// The (current, next) programmes for a channel at a time.
    ///
    /// # Errors
    /// Returns the `SQLite` error text when a query fails.
    pub fn now_next(
        &self,
        channel_id: &str,
        at: i64,
    ) -> Result<(Option<Programme>, Option<Programme>), String> {
        let current = self.query_one(
            "SELECT channel, start, stop, title, description FROM programmes
             WHERE channel = ?1 AND start <= ?2 AND stop > ?2
             ORDER BY start DESC LIMIT 1",
            channel_id,
            at,
        )?;
        let next = self.query_one(
            "SELECT channel, start, stop, title, description FROM programmes
             WHERE channel = ?1 AND start > ?2
             ORDER BY start ASC LIMIT 1",
            channel_id,
            at,
        )?;
        Ok((current, next))
    }

    /// Now/next for every stored channel (the store twin of
    /// `EpgGuide::bulk_now_next`, for guides that live only in the
    /// database after a restart): a faithful port of Python's
    /// `get_all_now_next`. One range scan over
    /// `idx_programmes_start_cover` bounded to the window Python
    /// uses — start within [at - 24 h, at + 6 h], stop after `at`
    /// ("a programme airing now cannot have started more than ~a
    /// day ago") — reduced in Rust: per channel, the current
    /// programme is the row with the greatest start not after `at`
    /// (first scanned wins a tie), the next is the first row
    /// starting after `at`. Descriptions of the winning rows are
    /// fetched afterwards by slot, the way Python fetches them by
    /// id, so the scan itself never leaves the covering index.
    ///
    /// Audit 0068: the previous Rust scan ran out to a 31-day
    /// horizon and materialized every programme in it — 4.7 s at
    /// a real-world 813,600 programmes, on the UI thread, after
    /// every playlist load.
    ///
    /// # Errors
    /// Returns the `SQLite` error text when a query fails.
    pub fn all_now_next(&self, at: i64) -> Result<Vec<(EpgChannel, NowNext)>, String> {
        let floor = at - 24 * 3_600;
        let horizon = at + 6 * 3_600;
        let mut statement = self
            .conn
            .prepare(
                "SELECT channel, start, stop, title FROM programmes
                 WHERE start >= ?1 AND start <= ?2 AND stop > ?3
                 ORDER BY start ASC, stop ASC",
            )
            .map_err(|e| e.to_string())?;
        let rows = statement
            .query_map(rusqlite::params![floor, horizon, at], |row| {
                Ok(Programme {
                    channel_id: row.get(0)?,
                    start: row.get(1)?,
                    stop: row.get(2)?,
                    title: row.get(3)?,
                    description: String::new(),
                    episode: String::new(),
                    subtitle: String::new(),
                })
            })
            .map_err(|e| e.to_string())?;
        let mut by_channel: std::collections::HashMap<String, NowNext> =
            std::collections::HashMap::new();
        for row in rows {
            let programme = row.map_err(|e| e.to_string())?;
            let entry = by_channel.entry(programme.channel_id.clone()).or_default();
            if programme.start <= at {
                let replace = entry
                    .current
                    .as_ref()
                    .is_none_or(|current| programme.start > current.start);
                if replace {
                    entry.current = Some(programme);
                }
            } else if entry.next.is_none() {
                entry.next = Some(programme);
            }
        }
        drop(statement);
        // Descriptions for the winning rows only, by unique slot.
        let mut description_statement = self
            .conn
            .prepare(
                "SELECT description FROM programmes
                 WHERE channel = ?1 AND start = ?2 AND stop = ?3",
            )
            .map_err(|e| e.to_string())?;
        for entry in by_channel.values_mut() {
            for slot in [&mut entry.current, &mut entry.next] {
                if let Some(programme) = slot.as_mut() {
                    programme.description = description_statement
                        .query_row(
                            rusqlite::params![
                                programme.channel_id,
                                programme.start,
                                programme.stop
                            ],
                            |row| row.get(0),
                        )
                        .optional()
                        .map_err(|e| e.to_string())?
                        .unwrap_or_default();
                }
            }
        }
        drop(description_statement);
        let mut names_statement = self
            .conn
            .prepare("SELECT id, display_name FROM channels")
            .map_err(|e| e.to_string())?;
        let name_rows = names_statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| e.to_string())?;
        let mut names: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        for row in name_rows {
            let (id, name) = row.map_err(|e| e.to_string())?;
            names.insert(id, name);
        }
        let mut out: Vec<(EpgChannel, NowNext)> = by_channel
            .into_iter()
            .filter_map(|(id, entry)| {
                names.get(&id).map(|name| {
                    (
                        EpgChannel {
                            id: id.clone(),
                            display_name: name.clone(),
                        },
                        entry,
                    )
                })
            })
            .collect();
        out.sort_by(|a, b| a.0.id.cmp(&b.0.id));
        Ok(out)
    }

    /// Programmes on a channel starting in [from, to], by start then
    /// stop (Python `start BETWEEN ? AND ?`), with episode fields.
    ///
    /// # Errors
    /// Returns the `SQLite` error text when the query fails.
    pub fn programmes_starting(
        &self,
        channel_id: &str,
        from: i64,
        to: i64,
    ) -> Result<Vec<Programme>, String> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT channel, start, stop, title, description, episode, subtitle FROM programmes
                 WHERE channel = ?1 AND start BETWEEN ?2 AND ?3
                 ORDER BY start, stop",
            )
            .map_err(|e| e.to_string())?;
        let rows = statement
            .query_map(rusqlite::params![channel_id, from, to], row_programme)
            .map_err(|e| e.to_string())?;
        collect_rows(rows)
    }

    /// Programmes on any channel starting in (from, to] whose
    /// trimmed title equals `title` ignoring ASCII case, by start,
    /// channel, stop. Callers compare the full case-folded title.
    ///
    /// # Errors
    /// Returns the `SQLite` error text when the query fails.
    pub fn programmes_titled(
        &self,
        title: &str,
        from: i64,
        to: i64,
    ) -> Result<Vec<Programme>, String> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT channel, start, stop, title, description, episode, subtitle FROM programmes
                 WHERE start > ?2 AND start <= ?3 AND lower(trim(title)) = lower(trim(?1))
                 ORDER BY start, channel, stop",
            )
            .map_err(|e| e.to_string())?;
        let rows = statement
            .query_map(rusqlite::params![title, from, to], row_programme)
            .map_err(|e| e.to_string())?;
        collect_rows(rows)
    }

    /// Python `programme_details`: one slot's sub-title, episode and
    /// description, or `None` when the slot is gone.
    ///
    /// # Errors
    /// Returns the `SQLite` error text when the query fails.
    pub fn programme_details(
        &self,
        channel_id: &str,
        start: i64,
        stop: i64,
        title: &str,
    ) -> Result<Option<Programme>, String> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT channel, start, stop, title, description, episode, subtitle FROM programmes
                 WHERE channel = ?1 AND start = ?2 AND stop = ?3 AND title = ?4",
            )
            .map_err(|e| e.to_string())?;
        let rows = statement
            .query_map(
                rusqlite::params![channel_id, start, stop, title],
                row_programme,
            )
            .map_err(|e| e.to_string())?;
        Ok(collect_rows(rows)?.into_iter().next())
    }

    /// Programmes for a channel in [from, to), by start.
    ///
    /// # Errors
    /// Returns the `SQLite` error text when the query fails.
    pub fn programmes_between(
        &self,
        channel_id: &str,
        from: i64,
        to: i64,
    ) -> Result<Vec<Programme>, String> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT channel, start, stop, title, description, episode, subtitle FROM programmes
                 WHERE channel = ?1 AND stop > ?2 AND start < ?3
                 ORDER BY start ASC",
            )
            .map_err(|e| e.to_string())?;
        let rows = statement
            .query_map(rusqlite::params![channel_id, from, to], row_programme)
            .map_err(|e| e.to_string())?;
        collect_rows(rows)
    }

    /// Main-window EPG search (port of `get_channels_with_show`
    /// with `include_title_search=False`): programmes on channels
    /// whose normalized name matches the query — never a broad
    /// title scan. On-air rows come first, then future rows,
    /// deduplicated per channel and title, capped at `limit`.
    /// Returns (channel display name, programme) pairs.
    ///
    /// # Errors
    /// Returns the `SQLite` error text when a query fails.
    pub fn channels_with_show(
        &self,
        query: &str,
        now: i64,
        limit: usize,
    ) -> Result<Vec<(String, Programme)>, String> {
        let normalized = norm_name(query);
        if normalized.is_empty() {
            return Ok(Vec::new());
        }
        let limit = i64::try_from(limit.max(1)).unwrap_or(100);
        let pattern = format!(
            "%{}%",
            normalized
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        );
        let channel_ids: Vec<String> = {
            let mut statement = self
                .conn
                .prepare("SELECT id FROM channels WHERE norm_name LIKE ?1 ESCAPE '\\' LIMIT ?2")
                .map_err(|e| e.to_string())?;
            let rows = statement
                .query_map(rusqlite::params![pattern, limit], |row| {
                    row.get::<_, String>(0)
                })
                .map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| e.to_string())?);
            }
            out
        };
        if channel_ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = vec!["?"; channel_ids.len()].join(",");
        let sql = format!(
            "SELECT c.display_name, p.channel, p.start, p.stop, p.title, p.description
             FROM programmes p JOIN channels c ON c.id = p.channel
             WHERE p.channel IN ({placeholders}) AND p.stop >= ?{}
             ORDER BY p.start ASC LIMIT ?{}",
            channel_ids.len() + 1,
            channel_ids.len() + 2
        );
        let mut statement = self.conn.prepare(&sql).map_err(|e| e.to_string())?;
        let mut params: Vec<rusqlite::types::Value> =
            channel_ids.iter().cloned().map(Into::into).collect();
        params.push(now.into());
        params.push(limit.into());
        let rows = statement
            .query_map(rusqlite::params_from_iter(params), |row| {
                let programme = Programme {
                    channel_id: row.get(1)?,
                    start: row.get(2)?,
                    stop: row.get(3)?,
                    title: row.get(4)?,
                    description: row.get(5)?,
                    episode: String::new(),
                    subtitle: String::new(),
                };
                Ok((row.get::<_, String>(0)?, programme))
            })
            .map_err(|e| e.to_string())?;
        let mut found: Vec<(String, Programme)> = Vec::new();
        let mut seen_slots: std::collections::HashSet<(String, i64, i64, String)> =
            std::collections::HashSet::new();
        for row in rows {
            let (name, programme) = row.map_err(|e| e.to_string())?;
            let slot = (
                programme.channel_id.clone(),
                programme.start,
                programme.stop,
                programme.title.clone(),
            );
            if seen_slots.insert(slot) {
                found.push((name, programme));
            }
        }
        // On-air first, then future; one row per (channel, title).
        let mut ordered: Vec<(String, Programme)> = Vec::new();
        let mut seen_titles: std::collections::HashSet<(String, String)> =
            std::collections::HashSet::new();
        for want_future in [false, true] {
            for (name, programme) in &found {
                let is_future = programme.start > now;
                if is_future != want_future {
                    continue;
                }
                if !(want_future || (programme.start <= now && now < programme.stop)) {
                    continue; // already over: neither on-air nor future
                }
                if seen_titles.insert((programme.channel_id.clone(), programme.title.clone())) {
                    ordered.push((name.clone(), programme.clone()));
                }
            }
        }
        ordered.truncate(usize::try_from(limit).unwrap_or(100));
        Ok(ordered)
    }

    /// Title search across all channels: (channel display name,
    /// programme) pairs by start, capped at `limit`.
    ///
    /// # Errors
    /// Returns the `SQLite` error text when the query fails.
    pub fn search_titles(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<(String, Programme)>, String> {
        let pattern = format!("%{}%", query.replace('%', "\\%").replace('_', "\\_"));
        let mut statement = self
            .conn
            .prepare(
                "SELECT c.display_name, p.channel, p.start, p.stop, p.title, p.description
                 FROM programmes p JOIN channels c ON c.id = p.channel
                 WHERE p.title LIKE ?1 ESCAPE '\\'
                 ORDER BY p.start ASC LIMIT ?2",
            )
            .map_err(|e| e.to_string())?;
        let rows = statement
            .query_map(
                rusqlite::params![pattern, i64::try_from(limit).unwrap_or(500)],
                |row| {
                    let programme = Programme {
                        channel_id: row.get(1)?,
                        start: row.get(2)?,
                        stop: row.get(3)?,
                        title: row.get(4)?,
                        description: row.get(5)?,
                        episode: String::new(),
                        subtitle: String::new(),
                    };
                    Ok((row.get::<_, String>(0)?, programme))
                },
            )
            .map_err(|e| e.to_string())?;
        let mut results = Vec::new();
        for row in rows {
            results.push(row.map_err(|e| e.to_string())?);
        }
        Ok(results)
    }

    /// Saved-programme-search rows (Python `saved_searches.scan`):
    /// programmes in the window whose title (and, when `description`
    /// is set, description) contains `query`, case-insensitive,
    /// starting within `from..=to`, ordered by start then channel.
    ///
    /// # Errors
    /// Returns the `SQLite` error text when the query cannot run.
    pub fn saved_search_programmes(
        &self,
        query: &str,
        description: bool,
        from: i64,
        to: i64,
    ) -> Result<Vec<Programme>, String> {
        // `instr(lower(x), lower(?))` is SQLite's casefold for this
        // port (Python's `search_fold`); the query text travels as a
        // bound value, never interpolated into the SQL.
        let where_clause = if description {
            "instr(lower(title), lower(?1)) > 0 OR instr(lower(description), lower(?1)) > 0"
        } else {
            "instr(lower(title), lower(?1)) > 0"
        };
        let sql = format!(
            "SELECT channel, start, stop, title, description, episode, subtitle FROM programmes
             WHERE start >= ?2 AND start <= ?3 AND ({where_clause})
             ORDER BY start ASC, channel ASC, title ASC"
        );
        let mut statement = self.conn.prepare(&sql).map_err(|e| e.to_string())?;
        let rows = statement
            .query_map(rusqlite::params![query, from, to], row_programme)
            .map_err(|e| e.to_string())?;
        collect_rows(rows)
    }

    fn query_one(&self, sql: &str, channel_id: &str, at: i64) -> Result<Option<Programme>, String> {
        let mut statement = self.conn.prepare(sql).map_err(|e| e.to_string())?;
        let mut rows = statement
            .query_map(rusqlite::params![channel_id, at], row_programme)
            .map_err(|e| e.to_string())?;
        match rows.next() {
            Some(row) => Ok(Some(row.map_err(|e| e.to_string())?)),
            None => Ok(None),
        }
    }
}

/// Insert one guide's channels and programmes inside `tx`, with
/// Programmes per import transaction (Python's `EPG_IMPORT_BATCH`):
/// each batch commits and runs a PASSIVE WAL checkpoint.
const IMPORT_BATCH: usize = 15_000;

/// Python's upserts: a channel whose normalized name changed was
/// renumbered (its stored programmes go), programmes delete the
/// stored rows they overlap, and an exact slot keeps the newer
/// title and the longer description. When `source_key` is given,
/// the channels are recorded under it and stamped `last_seen`.
fn insert_guide_rows(
    tx: &rusqlite::Transaction<'_>,
    guide: &EpgGuide,
    source_key: Option<&str>,
    now: i64,
) -> Result<usize, String> {
    let _ = insert_channels(tx, guide, source_key, now)?;
    let mut count = 0_usize;
    for programmes in guide.programmes.values() {
        let refs: Vec<&Programme> = programmes.iter().collect();
        count += insert_programmes(tx, &refs)?;
    }
    Ok(count)
}

/// Store a guide's channels; returns each guide id's stored id. With
/// a source, an id another source already defines under a different
/// name (or one this source already qualified) is stored as
/// `epg:<source>:<id>` and this source's listing of the shared id is
/// dropped (Python `insert_channel`): existing identities stay stable
/// and only colliding ids split.
fn insert_channels(
    tx: &rusqlite::Transaction<'_>,
    guide: &EpgGuide,
    source_key: Option<&str>,
    now: i64,
) -> Result<std::collections::HashMap<String, String>, String> {
    let mut internal = std::collections::HashMap::new();
    {
        let mut read_norm = tx
            .prepare("SELECT norm_name FROM channels WHERE id = ?1")
            .map_err(|e| e.to_string())?;
        let mut insert_channel = tx
            .prepare(
                "INSERT OR REPLACE INTO channels (id, display_name, norm_name, last_seen, xmltv_id)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )
            .map_err(|e| e.to_string())?;
        let mut read_name = tx
            .prepare("SELECT display_name FROM channels WHERE id = ?1")
            .map_err(|e| e.to_string())?;
        let mut other_source = tx
            .prepare(
                "SELECT 1 FROM channel_sources WHERE channel_id = ?1 AND source_key != ?2 LIMIT 1",
            )
            .map_err(|e| e.to_string())?;
        let mut insert_source = tx
            .prepare(
                "INSERT OR IGNORE INTO channel_sources (channel_id, source_key)
                 VALUES (?1, ?2)",
            )
            .map_err(|e| e.to_string())?;
        for channel in &guide.channels {
            let mut id = channel.id.clone();
            if let Some(key) = source_key {
                let qualified = format!("epg:{key}:{}", channel.id);
                let existing = read_name
                    .query_row([&qualified], |_| Ok(()))
                    .optional()
                    .map_err(|e| e.to_string())?
                    .is_some();
                let old_name: Option<String> = read_name
                    .query_row([&channel.id], |row| row.get::<_, String>(0))
                    .optional()
                    .map_err(|e| e.to_string())?;
                let shared = other_source
                    .query_row([channel.id.as_str(), key], |_| Ok(()))
                    .optional()
                    .map_err(|e| e.to_string())?
                    .is_some();
                if existing || (shared && old_name.is_some_and(|name| name != channel.display_name))
                {
                    tx.execute(
                        "DELETE FROM channel_sources WHERE channel_id = ?1 AND source_key = ?2",
                        [channel.id.as_str(), key],
                    )
                    .map_err(|e| e.to_string())?;
                    id = qualified;
                }
            }
            let new_norm = norm_name(&channel.display_name);
            let stored: Option<String> = read_norm
                .query_row([&id], |row| row.get::<_, String>(0))
                .optional()
                .map_err(|e| e.to_string())?;
            if let Some(stored) = stored {
                if !stored.is_empty() && !new_norm.is_empty() && stored != new_norm {
                    tx.execute("DELETE FROM programmes WHERE channel = ?1", [&id])
                        .map_err(|e| e.to_string())?;
                }
            }
            let seen: Option<i64> = source_key.map(|_| now);
            insert_channel
                .execute(rusqlite::params![
                    id,
                    channel.display_name,
                    new_norm,
                    seen,
                    channel.id
                ])
                .map_err(|e| e.to_string())?;
            if let Some(key) = source_key {
                insert_source
                    .execute([&id, key])
                    .map_err(|e| e.to_string())?;
            }
            internal.insert(channel.id.clone(), id);
        }
    }
    Ok(internal)
}

fn insert_programmes(
    tx: &rusqlite::Transaction<'_>,
    programmes: &[&Programme],
) -> Result<usize, String> {
    let mut count = 0_usize;
    {
        let mut delete_overlap = tx
            .prepare(
                "DELETE FROM programmes
                 WHERE channel = ?1 AND start < ?3 AND stop > ?2
                   AND NOT (start = ?2 AND stop = ?3)",
            )
            .map_err(|e| e.to_string())?;
        let mut upsert = tx
            .prepare(
                "INSERT INTO programmes (channel, start, stop, title, description, episode, subtitle)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(channel, start, stop) DO UPDATE SET
                   title = excluded.title,
                   episode = CASE
                     WHEN programmes.title != excluded.title THEN excluded.episode
                     WHEN coalesce(programmes.episode, '') = '' THEN excluded.episode
                     ELSE programmes.episode END,
                   subtitle = CASE
                     WHEN programmes.title != excluded.title THEN excluded.subtitle
                     WHEN coalesce(programmes.subtitle, '') = '' THEN excluded.subtitle
                     ELSE programmes.subtitle END,
                   description = CASE
                     WHEN programmes.title != excluded.title THEN excluded.description
                     WHEN length(excluded.description) > length(coalesce(programmes.description, ''))
                       THEN excluded.description
                     ELSE programmes.description END
                 WHERE programmes.title != excluded.title
                    OR length(excluded.description) > length(coalesce(programmes.description, ''))
                    OR (coalesce(programmes.episode, '') = '' AND excluded.episode != '')
                    OR (coalesce(programmes.subtitle, '') = '' AND excluded.subtitle != '')",
            )
            .map_err(|e| e.to_string())?;
        for programme in programmes {
            delete_overlap
                .execute(rusqlite::params![
                    programme.channel_id,
                    programme.start,
                    programme.stop
                ])
                .map_err(|e| e.to_string())?;
            upsert
                .execute(rusqlite::params![
                    programme.channel_id,
                    programme.start,
                    programme.stop,
                    programme.title,
                    programme.description,
                    programme.episode,
                    programme.subtitle
                ])
                .map_err(|e| e.to_string())?;
            count += 1;
        }
    }
    Ok(count)
}

/// Delete one channel with its programmes and source listings.
fn delete_channel(tx: &rusqlite::Transaction<'_>, id: &str) -> Result<(), String> {
    tx.execute("DELETE FROM programmes WHERE channel = ?1", [id])
        .map_err(|e| e.to_string())?;
    tx.execute("DELETE FROM channel_sources WHERE channel_id = ?1", [id])
        .map_err(|e| e.to_string())?;
    tx.execute("DELETE FROM channels WHERE id = ?1", [id])
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// A programme row: channel, start, stop, title, description,
/// then optionally episode and sub-title (queries that do not
/// select them read them as empty).
fn row_programme(row: &rusqlite::Row<'_>) -> rusqlite::Result<Programme> {
    Ok(Programme {
        channel_id: row.get(0)?,
        start: row.get(1)?,
        stop: row.get(2)?,
        title: row.get(3)?,
        description: row.get(4)?,
        episode: row.get(5).unwrap_or_default(),
        subtitle: row.get(6).unwrap_or_default(),
    })
}

/// Python `programmes_at`'s channel labels for a scoped
/// result: a channel name shared by several rows gains
/// "({guide channel id})"; a label still repeated after
/// that gains " — {source alias, }Source {number}", the
/// number being the row's position inside its repeated
/// group and the alias coming from `source_names` for the
/// row's provider-id or playlist-id. `rows` are
/// (channel name, guide channel id, source) triples in
/// result order; `source_template` is the translated
/// "Source {number}" supplied by the app.
#[must_use]
pub fn at_channel_labels(
    rows: &[(String, String, Option<String>)],
    aliases: &std::collections::BTreeMap<String, String>,
    source_template: &str,
) -> Vec<String> {
    use std::collections::HashMap;
    let mut counts: HashMap<String, usize> = HashMap::new();
    for (name, _, _) in rows {
        *counts.entry(name.to_lowercase()).or_default() += 1;
    }
    let mut labels: Vec<String> = rows
        .iter()
        .map(|(name, channel_id, _)| {
            if counts[&name.to_lowercase()] > 1 {
                format!("{name} ({channel_id})")
            } else {
                name.clone()
            }
        })
        .collect();
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, label) in labels.iter().enumerate() {
        groups.entry(label.to_lowercase()).or_default().push(index);
    }
    for group in groups.values() {
        if group.len() < 2 {
            continue;
        }
        for (position, &index) in group.iter().enumerate() {
            let alias = rows[index]
                .2
                .as_ref()
                .and_then(|source| aliases.get(source))
                .filter(|alias| !alias.is_empty());
            let ordinal = source_template.replace("{number}", &(position + 1).to_string());
            labels[index] = match alias {
                Some(alias) => format!("{} — {}, {}", labels[index], alias, ordinal),
                None => format!("{} — {}", labels[index], ordinal),
            };
        }
    }
    labels
}

fn collect_rows(
    rows: rusqlite::MappedRows<'_, impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<Programme>>,
) -> Result<Vec<Programme>, String> {
    let mut programmes = Vec::new();
    for row in rows {
        programmes.push(row.map_err(|e| e.to_string())?);
    }
    Ok(programmes)
}

// ---------------------------------------------------------------------------
// Cross-process import lock (port of playlist.py's file lock)
// ---------------------------------------------------------------------------

/// The lock and owner files for a store: `{stem}.import.lock`
/// and `{stem}.import.pid` beside the database.
fn import_lock_paths(db_path: &Path) -> (PathBuf, PathBuf) {
    let base_dir = db_path
        .parent()
        .map_or_else(std::env::temp_dir, Path::to_path_buf);
    let fname = db_path
        .file_stem()
        .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned());
    (
        base_dir.join(format!("{fname}.import.lock")),
        base_dir.join(format!("{fname}.import.pid")),
    )
}

/// Whether a process exists, where the platform can say:
/// `None` when it cannot be checked (Python's psutil-missing
/// fallback, which falls back to the lock's age alone).
#[cfg(windows)]
#[allow(unsafe_code)] // audited exception: see Cargo.toml lints note
#[allow(clippy::unnecessary_wraps)] // shared signature: other platforms may not know
fn pid_exists(pid: u32) -> Option<bool> {
    // PROCESS_QUERY_LIMITED_INFORMATION: enough to learn the
    // process is alive without any access to it.
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }
    // SAFETY: OpenProcess either returns a live handle for the
    // pid or null; the handle is closed exactly once below and
    // nothing else is done with it.
    let handle = unsafe { OpenProcess(0x1000, 0, pid) };
    if handle.is_null() {
        return Some(false);
    }
    unsafe {
        CloseHandle(handle);
    }
    Some(true)
}

#[cfg(unix)]
#[allow(unsafe_code)] // audited exception: see Cargo.toml lints note
fn pid_exists(pid: u32) -> Option<bool> {
    // kill(pid, 0) sends no signal; it only probes whether the
    // process exists and may be signalled — the check psutil's
    // pid_exists makes on unix.
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return None;
    };
    // SAFETY: signal 0 performs error checking only; no signal
    // is delivered and no memory is involved.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return Some(true);
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(code) if code == libc::ESRCH => Some(false),
        Some(code) if code == libc::EPERM => Some(true),
        _ => None,
    }
}

#[cfg(not(any(windows, unix)))]
fn pid_exists(_pid: u32) -> Option<bool> {
    None
}

/// Whether the process now holding `pid` started after the lock
/// file was written. A live pid is not proof of ownership: pids
/// are reused, and a dead importer's recycled pid (an unrelated
/// `cmd.exe` here) made `pid_exists` vouch for a stale lock
/// forever, so every import waited out its 30-minute timeout.
#[cfg(windows)]
#[allow(unsafe_code)] // audited exception: see Cargo.toml lints note
fn pid_started_after(pid: u32, lock_written: std::time::SystemTime) -> Option<bool> {
    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        fn GetProcessTimes(
            handle: *mut std::ffi::c_void,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
    }
    // SAFETY: handles and out-parameters as in pid_exists; the
    // creation time is read once and the handle closed once.
    let handle = unsafe { OpenProcess(0x1000, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let mut creation = FileTime { low: 0, high: 0 };
    let mut exit = FileTime { low: 0, high: 0 };
    let mut kernel = FileTime { low: 0, high: 0 };
    let mut user = FileTime { low: 0, high: 0 };
    let ok = unsafe {
        GetProcessTimes(
            handle,
            &raw mut creation,
            &raw mut exit,
            &raw mut kernel,
            &raw mut user,
        )
    };
    unsafe {
        CloseHandle(handle);
    }
    if ok == 0 {
        return None;
    }
    // FILETIME ticks are 100 ns since 1601; the Unix epoch starts
    // 11,644,473,600 seconds later.
    let ticks = (u64::from(creation.high) << 32) | u64::from(creation.low);
    let unix_ticks = ticks.checked_sub(116_444_736_000_000_000)?;
    let started = std::time::SystemTime::UNIX_EPOCH
        + Duration::new(
            unix_ticks / 10_000_000,
            u32::try_from((unix_ticks % 10_000_000) * 100).ok()?,
        );
    Some(started > lock_written + Duration::from_secs(2))
}

#[cfg(all(unix, target_os = "linux"))]
fn pid_started_after(pid: u32, lock_written: std::time::SystemTime) -> Option<bool> {
    // /proc/<pid> directory mtime is the process start on Linux.
    let started = std::fs::metadata(format!("/proc/{pid}"))
        .and_then(|meta| meta.modified())
        .ok()?;
    Some(started > lock_written + Duration::from_secs(2))
}

/// Parse `ps -o etime=` output (`[[dd-]hh:]mm:ss`) into a duration.
#[cfg(all(unix, not(target_os = "linux")))]
fn parse_ps_etime(text: &str) -> Option<Duration> {
    let text = text.trim();
    let (days, rest) = match text.split_once('-') {
        Some((days, rest)) => (days.parse::<u64>().ok()?, rest),
        None => (0, text),
    };
    let mut parts = rest.split(':').rev();
    let seconds: u64 = parts.next()?.parse().ok()?;
    let minutes: u64 = parts.next()?.parse().ok()?;
    let hours: u64 = match parts.next() {
        Some(hours) => hours.parse().ok()?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    let total = days
        .checked_mul(86_400)?
        .checked_add(hours.checked_mul(3_600)?)?
        .checked_add(minutes.checked_mul(60)?)?
        .checked_add(seconds)?;
    Some(Duration::new(total, 0))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn pid_started_after(pid: u32, lock_written: std::time::SystemTime) -> Option<bool> {
    // No /proc off Linux (macOS has none, which left recycled-pid
    // locks unreclaimable there): `ps` reports the process's
    // elapsed time in every locale, and the start instant is
    // now minus that. Running ps once per lock-wait second while
    // an import is contended is the cheap moment to pay for it.
    let output = crate::hidden_command("ps")
        .args(["-o", "etime=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let elapsed = parse_ps_etime(&String::from_utf8_lossy(&output.stdout))?;
    let lock_age = std::time::SystemTime::now()
        .duration_since(lock_written)
        .ok()?;
    Some(elapsed + Duration::from_secs(2) < lock_age)
}

#[cfg(not(any(windows, unix)))]
fn pid_started_after(_pid: u32, _lock_written: std::time::SystemTime) -> Option<bool> {
    None
}

/// Try to take the import lock, waiting up to `max_wait` for a
/// live owner. A lock whose owner has exited (checked after it
/// is a second old, as in Python) is reclaimed at once; a lock
/// whose owner cannot be checked is reclaimed only after two
/// hours — the age fallback must never take a live import's
/// lock, because an import that runs for hours is still an
/// import. An unexpected error acquiring means NOT acquired.
fn try_acquire_import_lock(db_path: &Path, max_wait: Duration) -> Option<ImportLockGuard> {
    let (lock_path, pid_path) = import_lock_paths(db_path);
    let deadline = std::time::Instant::now() + max_wait;
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(mut file) => {
                use std::io::Write as _;
                let _ = file.write_all(b"locked");
                let _ = std::fs::write(&pid_path, std::process::id().to_string());
                return Some(ImportLockGuard {
                    lock_path,
                    pid_path,
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let lock_written = std::fs::metadata(&lock_path)
                    .and_then(|meta| meta.modified())
                    .ok();
                let age = lock_written
                    .and_then(|modified| modified.elapsed().ok())
                    .unwrap_or(Duration::ZERO);
                let owner = std::fs::read_to_string(&pid_path)
                    .ok()
                    .and_then(|text| text.trim().parse::<u32>().ok());
                let owner_known = owner.and_then(pid_exists);
                // A live pid that only started after the lock was
                // written is a recycled pid, not the lock's owner.
                let pid_reused = match (owner, lock_written) {
                    (Some(pid), Some(written)) => pid_started_after(pid, written),
                    _ => None,
                };
                let owner_exited = (matches!(owner_known, Some(false)) || pid_reused == Some(true))
                    && age > Duration::from_secs(1);
                let stale =
                    owner_exited || (owner_known.is_none() && age > Duration::from_hours(2));
                if stale {
                    let _ = std::fs::remove_file(&lock_path);
                    let _ = std::fs::remove_file(&pid_path);
                    continue;
                }
                if std::time::Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            Err(_) => return None,
        }
    }
}

/// The held import lock; dropping it releases the lock, but
/// only while it is still ours — a lock that was reclaimed (or
/// taken by another copy of the app) belongs to whoever holds
/// it now.
pub struct ImportLockGuard {
    lock_path: PathBuf,
    pid_path: PathBuf,
}

impl Drop for ImportLockGuard {
    fn drop(&mut self) {
        if let Ok(text) = std::fs::read_to_string(&self.pid_path) {
            if let Ok(owner) = text.trim().parse::<u32>() {
                if owner != std::process::id() {
                    return;
                }
            }
        }
        let _ = std::fs::remove_file(&self.lock_path);
        let _ = std::fs::remove_file(&self.pid_path);
    }
}

/// Block until the cross-process import lock can be acquired
/// (Python's `_wait_for_import_lock`): polls silently and
/// gives up after 30 minutes so a wedged peer can never block
/// imports forever.
///
/// # Errors
/// Returns Python's timeout message when the lock is still
/// held after 30 minutes.
pub fn wait_for_import_lock(db_path: &Path) -> Result<ImportLockGuard, String> {
    let mut waited = Duration::ZERO;
    loop {
        if let Some(guard) = try_acquire_import_lock(db_path, Duration::from_secs(10)) {
            return Ok(guard);
        }
        waited += Duration::from_secs(10);
        if waited >= Duration::from_mins(30) {
            return Err("Timed out waiting for the EPG import lock".to_string());
        }
    }
}

/// Columns this build's queries require but the store at
/// `path` lacks (Python's `EPGDatabase._check_schema`, checked
/// against `programmes.description`): the database is opened
/// read-only and never created or migrated here, so a database
/// written before descriptions were stored reports them
/// instead of dying with "no such column" in every EPG view.
/// A missing or unreadable file reports nothing missing — the
/// ordinary error paths own those cases.
#[must_use]
pub fn store_missing_columns(path: &Path) -> Vec<String> {
    if !path.exists() {
        return Vec::new();
    }
    let Ok(conn) = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return Vec::new();
    };
    let Ok(mut statement) = conn.prepare("PRAGMA table_info(programmes)") else {
        return Vec::new();
    };
    let Ok(rows) = statement.query_map([], |row| row.get::<_, String>(1)) else {
        return Vec::new();
    };
    let columns: Vec<String> = rows.filter_map(Result::ok).collect();
    ["description"]
        .iter()
        .filter(|required| !columns.iter().any(|column| column == *required))
        .map(ToString::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{at_channel_labels, EpgStore};
    use crate::epg::{EpgChannel, EpgGuide, Programme};
    use std::collections::HashMap;

    #[test]
    fn several_connections_can_open_an_older_store_at_once() {
        let dir = std::env::temp_dir().join(format!("epg-open-race-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("folder");
        for round in 0..20 {
            let path = dir.join(format!("{round}.db"));
            rusqlite::Connection::open(&path)
                .and_then(|conn| {
                    conn.execute_batch(
                        "CREATE TABLE channels (id TEXT PRIMARY KEY, display_name TEXT NOT NULL);
                         INSERT INTO channels VALUES ('one', 'Channel One');",
                    )
                })
                .expect("older store");
            let barrier = std::sync::Barrier::new(4);
            std::thread::scope(|scope| {
                for _ in 0..4 {
                    scope.spawn(|| {
                        barrier.wait();
                        let store = EpgStore::open(&path).expect("open");
                        let name: String = store
                            .conn
                            .query_row("SELECT norm_name FROM channels", [], |row| row.get(0))
                            .expect("name");
                        assert!(!name.is_empty());
                    });
                }
            });
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn at_channel_labels_disambiguate_like_python() {
        let rows: Vec<(String, String, Option<String>)> = vec![
            ("News".into(), "n1".into(), Some("a".into())),
            ("News".into(), "n2".into(), Some("b".into())),
            ("Film".into(), "f1".into(), None),
        ];
        let aliases: std::collections::BTreeMap<String, String> =
            [("a".to_string(), "First".to_string())]
                .into_iter()
                .collect();
        // Shared names gain the guide id; unique names stay plain.
        assert_eq!(
            at_channel_labels(&rows, &aliases, "Source {number}"),
            vec!["News (n1)", "News (n2)", "Film"]
        );
        // Same name AND same guide id from two sources: the
        // Source pass separates them, alias first when known.
        let rows: Vec<(String, String, Option<String>)> = vec![
            ("News".into(), "n1".into(), Some("a".into())),
            ("News".into(), "n1".into(), Some("b".into())),
        ];
        assert_eq!(
            at_channel_labels(&rows, &aliases, "Source {number}"),
            vec!["News (n1) — First, Source 1", "News (n1) — Source 2"]
        );
    }

    fn sample_guide() -> EpgGuide {
        let programmes = vec![
            Programme {
                channel_id: "c1".into(),
                start: 100,
                stop: 200,
                title: "Morning Show".into(),
                description: "Wake up.".into(),
                episode: String::new(),
                subtitle: String::new(),
            },
            Programme {
                channel_id: "c1".into(),
                start: 200,
                stop: 300,
                title: "Midday News".into(),
                description: String::new(),
                episode: String::new(),
                subtitle: String::new(),
            },
        ];
        EpgGuide {
            channels: vec![EpgChannel {
                id: "c1".into(),
                display_name: "Channel One".into(),
            }],
            programmes: HashMap::from([("c1".to_string(), programmes)]),
        }
    }

    #[test]
    fn import_and_query_round_trip() {
        let mut store = EpgStore::open(std::path::Path::new(":memory:")).unwrap();
        assert_eq!(store.import_guide(&sample_guide()).unwrap(), 2);
        assert_eq!(store.counts().unwrap(), (1, 2));
        let (current, next) = store.now_next("c1", 150).unwrap();
        assert_eq!(current.unwrap().title, "Morning Show");
        assert_eq!(next.unwrap().title, "Midday News");
        let window = store.programmes_between("c1", 150, 250).unwrap();
        assert_eq!(window.len(), 2);
        let hits = store.search_titles("news", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, "Channel One");
        // Re-import replaces rather than duplicating.
        assert_eq!(store.import_guide(&sample_guide()).unwrap(), 2);
        assert_eq!(store.counts().unwrap(), (1, 2));
    }

    /// Python's `get_all_now_next` restated independently as the
    /// equivalence oracle for `all_now_next`: window start to
    /// [at - 24 h, at + 6 h] with stop after `at`, rows taken in
    /// (start, stop) order, current replaced only by a strictly
    /// later start, next is the first future row.
    fn all_now_next_python_oracle(
        store: &EpgStore,
        at: i64,
    ) -> Vec<(EpgChannel, crate::epg::NowNext)> {
        let floor = at - 24 * 3_600;
        let horizon = at + 6 * 3_600;
        let mut statement = store
            .conn
            .prepare("SELECT channel, start, stop, title, description FROM programmes")
            .unwrap();
        let rows = statement
            .query_map([], |row| {
                Ok(Programme {
                    channel_id: row.get(0)?,
                    start: row.get(1)?,
                    stop: row.get(2)?,
                    title: row.get(3)?,
                    description: row.get(4)?,
                    episode: String::new(),
                    subtitle: String::new(),
                })
            })
            .unwrap();
        let mut programmes: Vec<Programme> = rows.map(|row| row.unwrap()).collect();
        programmes.retain(|p| p.start >= floor && p.start <= horizon && p.stop > at);
        programmes.sort_by_key(|p| (p.start, p.stop));
        let mut by_channel: std::collections::HashMap<String, crate::epg::NowNext> =
            std::collections::HashMap::new();
        for programme in programmes {
            let entry = by_channel.entry(programme.channel_id.clone()).or_default();
            if programme.start <= at {
                let replace = entry
                    .current
                    .as_ref()
                    .is_none_or(|current| programme.start > current.start);
                if replace {
                    entry.current = Some(programme);
                }
            } else if entry.next.is_none() {
                entry.next = Some(programme);
            }
        }
        let all_channels = store.channels().unwrap();
        let mut out: Vec<(EpgChannel, crate::epg::NowNext)> = by_channel
            .into_iter()
            .map(|(id, entry)| {
                let name = all_channels
                    .iter()
                    .find(|c| c.id == id)
                    .map(|c| c.display_name.clone())
                    .unwrap_or_default();
                (
                    EpgChannel {
                        id,
                        display_name: name,
                    },
                    entry,
                )
            })
            .collect();
        out.sort_by(|a, b| a.0.id.cmp(&b.0.id));
        out
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn all_now_next_matches_python_window_semantics() {
        // Audit 0068: the store snapshot follows Python's
        // get_all_now_next window and reduction exactly, including
        // ties, the 24 h floor, and the 6 h horizon.
        let mut store = EpgStore::open(std::path::Path::new(":memory:")).unwrap();
        let mut guide = sample_guide();
        guide.channels.push(EpgChannel {
            id: "c2".into(),
            display_name: "Past Only".into(),
        });
        guide
            .programmes
            .insert("c2".to_string(), vec![prog("c2", 10, 20, "Long Gone", "")]);
        guide.channels.push(EpgChannel {
            id: "c3".into(),
            display_name: "Future Only".into(),
        });
        guide.programmes.insert(
            "c3".to_string(),
            vec![
                prog("c3", 500, 600, "Later", ""),
                prog("c3", 700, 800, "Even Later", ""),
            ],
        );
        guide.channels.push(EpgChannel {
            id: "c4".into(),
            display_name: "Far Horizon".into(),
        });
        guide.programmes.insert(
            "c4".to_string(),
            vec![
                prog("c4", 100, 900, "Long Runner", ""),
                prog("c4", 150 + 40 * 86_400, 200 + 40 * 86_400, "Beyond", ""),
            ],
        );
        guide.channels.push(EpgChannel {
            id: "c5".into(),
            display_name: "Overlaps And Ties".into(),
        });
        guide.programmes.insert(
            "c5".to_string(),
            vec![
                prog("c5", 100, 200, "Tie Short", ""),
                prog("c5", 100, 400, "Tie Long", ""),
                prog("c5", 200, 250, "Tie Next Short", ""),
                prog("c5", 200, 300, "Tie Next Long", ""),
                prog("c5", 500, 600, "After", ""),
            ],
        );
        // A deterministic spread for bulk equivalence.
        let mut bulk: Vec<Programme> = Vec::new();
        for i in 0..120_i64 {
            bulk.push(prog("c6", i * 100, i * 100 + 150, &format!("Bulk {i}"), ""));
        }
        guide.channels.push(EpgChannel {
            id: "c6".into(),
            display_name: "Bulk".into(),
        });
        guide.programmes.insert("c6".to_string(), bulk);
        // The window edges, probed at at = 100_000 below: a next
        // five hours out counts, one seven hours out does not; a
        // programme that started 25 h ago and is still airing is
        // NOT current (Python's floor), while one that started
        // 23 h ago is.
        guide.channels.push(EpgChannel {
            id: "c7".into(),
            display_name: "Horizon".into(),
        });
        guide.programmes.insert(
            "c7".to_string(),
            vec![
                prog("c7", 99_000, 101_000, "On Now", ""),
                prog(
                    "c7",
                    100_000 + 7 * 3_600,
                    100_000 + 8 * 3_600,
                    "Too Far",
                    "",
                ),
                prog(
                    "c7",
                    100_000 + 5 * 3_600,
                    100_000 + 6 * 3_600,
                    "In Reach",
                    "",
                ),
            ],
        );
        guide.channels.push(EpgChannel {
            id: "c8".into(),
            display_name: "Marathon".into(),
        });
        guide.programmes.insert(
            "c8".to_string(),
            vec![
                prog(
                    "c8",
                    100_000 - 25 * 3_600,
                    100_000 + 3_600,
                    "Started Yesterday",
                    "",
                ),
                prog(
                    "c8",
                    100_000 - 23 * 3_600,
                    100_000 + 3_600,
                    "Started 23h Ago",
                    "",
                ),
            ],
        );
        store.import_guide(&guide).unwrap();
        for at in [
            0_i64, 15, 99, 100, 150, 199, 200, 250, 450, 599, 5_000, 11_999, 100_000,
        ] {
            assert_eq!(
                store.all_now_next(at).unwrap(),
                all_now_next_python_oracle(&store, at),
                "store and Python semantics disagree at {at}"
            );
        }
        // Named expectations for the window edges at at = 100_000.
        let bulk = store.all_now_next(100_000).unwrap();
        let c7 = bulk.iter().find(|(c, _)| c.id == "c7").unwrap();
        assert_eq!(c7.1.current.as_ref().unwrap().title, "On Now");
        assert_eq!(c7.1.next.as_ref().unwrap().title, "In Reach");
        let c8 = bulk.iter().find(|(c, _)| c.id == "c8").unwrap();
        assert_eq!(c8.1.current.as_ref().unwrap().title, "Started 23h Ago");
    }

    fn guide_with(channel: &str, name: &str, programmes: Vec<Programme>) -> EpgGuide {
        EpgGuide {
            channels: vec![EpgChannel {
                id: channel.into(),
                display_name: name.into(),
            }],
            programmes: HashMap::from([(channel.to_string(), programmes)]),
        }
    }

    fn prog(channel: &str, start: i64, stop: i64, title: &str, description: &str) -> Programme {
        Programme {
            channel_id: channel.into(),
            start,
            stop,
            title: title.into(),
            description: description.into(),
            episode: String::new(),
            subtitle: String::new(),
        }
    }

    fn episode_prog(title: &str, episode: &str, subtitle: &str) -> Programme {
        Programme {
            episode: episode.into(),
            subtitle: subtitle.into(),
            ..prog("c1", 100, 200, title, "")
        }
    }

    /// Python's upsert: an empty stored episode or sub-title is
    /// filled, a filled one is kept, and a changed title replaces
    /// both.
    #[test]
    fn store_round_trips_episode_fields() {
        let mut store = EpgStore::open(std::path::Path::new(":memory:")).unwrap();
        let import = |store: &mut EpgStore, p: Programme| {
            store
                .import_source("k", &guide_with("c1", "One", vec![p]), 1_000)
                .unwrap();
            store.programmes_between("c1", 0, 400).unwrap().remove(0)
        };
        let row = import(&mut store, episode_prog("Show", "", ""));
        assert_eq!((row.episode.as_str(), row.subtitle.as_str()), ("", ""));
        let row = import(&mut store, episode_prog("Show", "0.4.", "Pilot"));
        assert_eq!(
            (row.episode.as_str(), row.subtitle.as_str()),
            ("0.4.", "Pilot")
        );
        let row = import(&mut store, episode_prog("Show", "0.9.", "Other"));
        assert_eq!(
            (row.episode.as_str(), row.subtitle.as_str()),
            ("0.4.", "Pilot")
        );
        let row = import(&mut store, episode_prog("Renamed", "1.0.", ""));
        assert_eq!((row.episode.as_str(), row.subtitle.as_str()), ("1.0.", ""));
    }

    /// A database from a build without the columns gains them, and
    /// its rows read back with empty episode and sub-title.
    #[test]
    fn migrates_old_store_without_episode_columns() {
        let path = std::env::temp_dir().join(format!(
            "iptv-epg-old-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE channels (id TEXT PRIMARY KEY, display_name TEXT NOT NULL);
                 CREATE TABLE programmes (channel TEXT NOT NULL, start INTEGER NOT NULL,
                     stop INTEGER NOT NULL, title TEXT NOT NULL, description TEXT NOT NULL);
                 INSERT INTO channels VALUES ('c1', 'One');
                 INSERT INTO programmes VALUES ('c1', 100, 200, 'Old', 'Kept.');",
            )
            .unwrap();
        }
        let store = EpgStore::open(&path).unwrap();
        let rows = store.programmes_between("c1", 0, 400).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].description, "Kept.");
        assert_eq!(
            (rows[0].episode.as_str(), rows[0].subtitle.as_str()),
            ("", "")
        );
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn opens_python_shaped_store_and_converts_programmes() {
        let path = std::env::temp_dir().join(format!(
            "iptv-epg-python-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE channels (id TEXT PRIMARY KEY, display_name TEXT,
                     norm_name TEXT, group_tag TEXT, last_seen INTEGER);
                 CREATE TABLE programmes (id INTEGER PRIMARY KEY AUTOINCREMENT,
                     channel_id TEXT, title TEXT, start TEXT, end TEXT,
                     description TEXT, episode TEXT, subtitle TEXT,
                     FOREIGN KEY(channel_id) REFERENCES channels(id),
                     UNIQUE(channel_id, start, end));
                 CREATE TABLE channel_sources (channel_id TEXT, source_key TEXT,
                     PRIMARY KEY (channel_id, source_key));
                 INSERT INTO channels VALUES ('160285', 'CNN', 'cnn', '', 1);
                 INSERT INTO programmes (channel_id, title, start, end, description, episode, subtitle)
                     VALUES ('160285', 'CNN Newsroom', '20261101050000', '20261101053000', 'News.', '', '');",
            )
            .unwrap();
        }
        let store = EpgStore::open(&path).unwrap();
        // 2026-11-01 05:00 UTC = 1793509200; the row must survive
        // the conversion, not just the open.
        let rows = store
            .programmes_between("160285", 1_793_509_200, 1_793_511_000)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "CNN Newsroom");
        assert_eq!(
            (rows[0].start, rows[0].stop),
            (1_793_509_200, 1_793_511_000)
        );
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    /// Python `insert_channel`: an id two sources define with
    /// different names is split, the later source's copy qualified as
    /// `epg:<source>:<id>`; a shared id with the same name stays one;
    /// a feed's undeclared programmes never land on another source's
    /// channel. Matching picks the copy by name.
    #[test]
    fn colliding_guide_ids_are_scoped_per_source() {
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let mut store = EpgStore::open(std::path::Path::new(":memory:")).unwrap();
        store
            .import_source(
                &a,
                &guide_with("news", "Hír TV", vec![prog("news", 100, 200, "A Show", "")]),
                1_000,
            )
            .unwrap();
        store
            .import_source(
                &b,
                &guide_with(
                    "news",
                    "News 24",
                    vec![prog("news", 100, 200, "B Show", "")],
                ),
                1_000,
            )
            .unwrap();
        let qualified = format!("epg:{b}:news");
        let ids: Vec<String> = store
            .channels()
            .unwrap()
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert!(
            ids.contains(&"news".to_string()) && ids.contains(&qualified),
            "{ids:?}"
        );
        assert_eq!(
            store.programmes_between("news", 0, 300).unwrap()[0].title,
            "A Show"
        );
        assert_eq!(
            store.programmes_between(&qualified, 0, 300).unwrap()[0].title,
            "B Show"
        );

        // Re-importing B keeps using its qualified copy.
        store
            .import_source(
                &b,
                &guide_with(
                    "news",
                    "News 24",
                    vec![prog("news", 200, 300, "B Next", "")],
                ),
                2_000,
            )
            .unwrap();
        assert!(store
            .programmes_between(&qualified, 150, 350)
            .unwrap()
            .iter()
            .any(|p| p.title == "B Next"));
        assert_eq!(store.programmes_between("news", 0, 300).unwrap().len(), 1);

        let indexes = crate::epg::GuideIndexes::build(&store.channels().unwrap());
        let channel = |name: &str| crate::Channel {
            name: name.to_string(),
            tvg_id: "news".to_string(),
            ..crate::Channel::default()
        };
        let find = |c: &crate::Channel| {
            crate::epg::match_guide_channel(c, &indexes, Some(&indexes.known_ids))
        };
        assert_eq!(find(&channel("News 24")), Some(qualified.clone()));
        assert_eq!(find(&channel("Hír TV")), Some("news".to_string()));
        assert_eq!(find(&channel("Something else")), None);

        // A third source sharing the id under the same name joins it.
        let c = "c".repeat(40);
        store
            .import_source(&c, &guide_with("news", "Hír TV", vec![]), 3_000)
            .unwrap();
        assert!(!store
            .channels()
            .unwrap()
            .iter()
            .any(|ch| ch.id == format!("epg:{c}:news")));

        // An undeclared programme for an id another source owns is dropped.
        let d = "d".repeat(40);
        let mut stray = guide_with("other", "Other", vec![]);
        stray.programmes.insert(
            "news".to_string(),
            vec![prog("news", 400, 500, "Stray", "")],
        );
        store.import_source(&d, &stray, 4_000).unwrap();
        assert!(store
            .programmes_between("news", 350, 600)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn partial_imports_preserve_other_sources() {
        // Audit E04: import A and B, re-import only A, then let B
        // fail (no run at all): B's stored guide must survive.
        let mut store = EpgStore::open(std::path::Path::new(":memory:")).unwrap();
        let a = guide_with("a1", "Alpha", vec![prog("a1", 100, 200, "A Show", "")]);
        let b = guide_with("b1", "Beta", vec![prog("b1", 100, 200, "B Show", "")]);
        store.import_source("key-a", &a, 1_000).unwrap();
        store.import_source("key-b", &b, 1_000).unwrap();
        assert_eq!(store.counts().unwrap(), (2, 2));
        // Re-import A with a corrected slot; B is untouched.
        let a2 = guide_with("a1", "Alpha", vec![prog("a1", 150, 250, "A Show 2", "")]);
        store.import_source("key-a", &a2, 2_000).unwrap();
        let (current, _) = store.now_next("b1", 150).unwrap();
        assert_eq!(current.unwrap().title, "B Show");
        let (current, _) = store.now_next("a1", 160).unwrap();
        assert_eq!(current.unwrap().title, "A Show 2");
        // A drops its channel entirely: only A's rows go.
        let a3 = guide_with("a2", "Alpha Two", vec![prog("a2", 100, 200, "New", "")]);
        store.import_source("key-a", &a3, 3_000).unwrap();
        assert_eq!(store.now_next("a1", 150).unwrap(), (None, None));
        let (current, _) = store.now_next("b1", 150).unwrap();
        assert_eq!(current.unwrap().title, "B Show");
    }

    #[test]
    fn overlapping_slots_replace_and_descriptions_enrich() {
        // Audit E07: a corrected overlapping slot replaces the old
        // row; an exact slot keeps the longer description.
        let mut store = EpgStore::open(std::path::Path::new(":memory:")).unwrap();
        let first = guide_with(
            "c1",
            "One",
            vec![
                prog("c1", 100, 200, "Show", "Short."),
                prog("c1", 200, 300, "Next", ""),
            ],
        );
        store.import_source("k", &first, 1_000).unwrap();
        let second = guide_with(
            "c1",
            "One",
            vec![
                prog("c1", 100, 200, "Show", "A much longer synopsis."),
                prog("c1", 150, 250, "Corrected", ""),
            ],
        );
        store.import_source("k", &second, 2_000).unwrap();
        let rows = store.programmes_between("c1", 0, 400).unwrap();
        let titles: Vec<&str> = rows.iter().map(|p| p.title.as_str()).collect();
        assert_eq!(titles, ["Corrected"], "{rows:?}");
        let third = guide_with(
            "c1",
            "One",
            vec![prog("c1", 150, 250, "Corrected", "Full synopsis here.")],
        );
        store.import_source("k", &third, 3_000).unwrap();
        let rows = store.programmes_between("c1", 0, 400).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].description, "Full synopsis here.");
    }

    #[test]
    fn reimport_with_a_newer_window_keeps_older_programmes() {
        // Dispatcharr's EPG retention fix: a refreshed guide
        // whose upstream window starts later must not erase the
        // archive history an earlier import stored — catch-up
        // browsing reaches back beyond the latest window. Only
        // programmes the new window actually overlaps are
        // replaced.
        let mut store = EpgStore::open(std::path::Path::new(":memory:")).unwrap();
        let now = 1_780_000_000_i64;
        let day = 86_400_i64;
        let first = guide_with(
            "c1",
            "One",
            vec![
                prog(
                    "c1",
                    now - 3 * day,
                    now - 3 * day + 3_600,
                    "Old Archive Show",
                    "",
                ),
                prog("c1", now - 3_600, now, "Recent Show", ""),
            ],
        );
        store.import_source("src", &first, now).unwrap();
        // The refresh's window covers only the last day.
        let second = guide_with(
            "c1",
            "One",
            vec![prog("c1", now - 1_800, now + 1_800, "Fresh Show", "")],
        );
        store.import_source("src", &second, now).unwrap();
        let rows = store
            .programmes_between("c1", now - 4 * day, now + day)
            .unwrap();
        let titles: Vec<&str> = rows.iter().map(|p| p.title.as_str()).collect();
        assert!(titles.contains(&"Old Archive Show"), "{titles:?}");
        assert!(titles.contains(&"Fresh Show"), "{titles:?}");
    }

    #[test]
    fn usable_data_and_channels_with_show() {
        // Audits E02/E03/E08: freshness checks and the bounded
        // channel-name programme search over the stored guide.
        let mut store = EpgStore::open(std::path::Path::new(":memory:")).unwrap();
        assert!(!store.has_usable_data(1_000).unwrap());
        assert!(!store.has_programmes().unwrap());
        let guide = guide_with(
            "n1",
            "News Channel HD",
            vec![
                prog("n1", 100, 200, "Old News", ""),
                prog("n1", 900, 1_100, "News at Nine", ""),
                prog("n1", 1_100, 1_200, "News at Nine", ""),
                prog("n1", 1_200, 1_300, "Later Show", ""),
            ],
        );
        store.import_source("k", &guide, 500).unwrap();
        assert!(store.has_programmes().unwrap());
        assert!(store.has_usable_data(1_000).unwrap());
        assert!(!store.has_usable_data(99_999).unwrap());
        // "news" matches the channel name; on-air first, the repeat
        // collapses to one row per (channel, title).
        let hits = store.channels_with_show("news", 1_000, 100).unwrap();
        let titles: Vec<&str> = hits.iter().map(|(_, p)| p.title.as_str()).collect();
        assert_eq!(titles, ["News at Nine", "Later Show"], "{hits:?}");
        assert_eq!(hits[0].0, "News Channel HD");
        // A title-only query finds nothing on this route.
        assert!(store
            .channels_with_show("later", 1_000, 100)
            .unwrap()
            .is_empty());
        // Bulk now/next from the store alone: next is the first
        // programme starting after now (Python's get_all_now_next),
        // here the same-title continuation.
        let bulk = store.all_now_next(1_000).unwrap();
        assert_eq!(bulk.len(), 1);
        assert_eq!(bulk[0].1.current.as_ref().unwrap().title, "News at Nine");
        assert_eq!(bulk[0].1.next.as_ref().unwrap().title, "News at Nine");
        assert_eq!(bulk[0].1.next.as_ref().unwrap().start, 1_100);
        let bulk = store.all_now_next(1_150).unwrap();
        assert_eq!(bulk[0].1.current.as_ref().unwrap().start, 1_100);
        assert_eq!(bulk[0].1.next.as_ref().unwrap().title, "Later Show");
    }

    fn lock_test_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "iptv-epgstore-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn import_lock_excludes_and_releases() {
        use std::time::Duration;
        let dir = lock_test_dir("lock");
        let db_path = dir.join("epg.db");
        let guard = super::wait_for_import_lock(&db_path).unwrap();
        let (lock_path, pid_path) = super::import_lock_paths(&db_path);
        assert!(lock_path.exists());
        assert_eq!(
            std::fs::read_to_string(&pid_path).unwrap().trim(),
            std::process::id().to_string()
        );
        // A second acquirer cannot take a live lock.
        assert!(super::try_acquire_import_lock(&db_path, Duration::ZERO).is_none());
        drop(guard);
        assert!(!lock_path.exists());
        assert!(!pid_path.exists());
        // And the lock is free to take again.
        let guard = super::wait_for_import_lock(&db_path).unwrap();
        drop(guard);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn import_lock_reclaims_a_dead_owners_lock() {
        use std::time::{Duration, SystemTime};
        let dir = lock_test_dir("stale");
        let db_path = dir.join("epg.db");
        let (lock_path, pid_path) = super::import_lock_paths(&db_path);
        // A lock left by a process that no longer exists, old
        // enough that its owner can be checked (Python: age > 1 s
        // plus a dead pid reclaims at once).
        std::fs::write(&lock_path, b"locked").unwrap();
        std::fs::write(&pid_path, "999999").unwrap();
        // Write access: Windows refuses SetFileTime on a
        // read-only handle.
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&lock_path)
            .unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(10))
            .unwrap();
        drop(file);
        let guard = super::try_acquire_import_lock(&db_path, Duration::ZERO)
            .expect("a dead owner's lock is reclaimed");
        assert_eq!(
            std::fs::read_to_string(&pid_path).unwrap().trim(),
            std::process::id().to_string()
        );
        drop(guard);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn import_lock_reclaims_a_recycled_pids_lock() {
        use std::time::{Duration, SystemTime};
        // A live process whose pid was recycled: it started just
        // now, but the lock it supposedly owns was written earlier.
        #[cfg(windows)]
        let mut child = crate::hidden_command("cmd")
            .args(["/c", "ping", "-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        #[cfg(not(windows))]
        let mut child = crate::hidden_command("sleep").arg("30").spawn().unwrap();
        let dir = lock_test_dir("recycled");
        let db_path = dir.join("epg.db");
        let (lock_path, pid_path) = super::import_lock_paths(&db_path);
        std::fs::write(&lock_path, b"locked").unwrap();
        std::fs::write(&pid_path, child.id().to_string()).unwrap();
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&lock_path)
            .unwrap();
        file.set_modified(SystemTime::now() - Duration::from_mins(1))
            .unwrap();
        drop(file);
        let guard = super::try_acquire_import_lock(&db_path, Duration::ZERO)
            .expect("a recycled pid's lock is reclaimed");
        drop(guard);
        let _ = child.kill();
        let _ = child.wait();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    #[test]
    fn ps_etime_parses_all_shapes() {
        // [[dd-]hh:]mm:ss, as macOS ps prints it.
        use std::time::Duration;
        assert_eq!(
            super::parse_ps_etime("  01:23"),
            Some(Duration::from_secs(83))
        );
        assert_eq!(
            super::parse_ps_etime("02:03:04"),
            Some(Duration::from_secs(7_384))
        );
        assert_eq!(
            super::parse_ps_etime("1-10:02:03"),
            Some(Duration::from_secs(86_400 + 36_123))
        );
        assert_eq!(super::parse_ps_etime(""), None);
        assert_eq!(super::parse_ps_etime("1-2:3:4:5"), None);
        assert_eq!(super::parse_ps_etime("ab:cd"), None);
    }

    #[test]
    fn missing_columns_reports_only_a_real_gap() {
        let dir = lock_test_dir("schema");
        // A database written before descriptions were stored.
        let old_path = dir.join("old.db");
        let conn = rusqlite::Connection::open(&old_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE programmes (
                 channel TEXT NOT NULL, start INTEGER NOT NULL,
                 stop INTEGER NOT NULL, title TEXT NOT NULL
             );",
        )
        .unwrap();
        drop(conn);
        assert_eq!(super::store_missing_columns(&old_path), ["description"]);
        // A current store has nothing missing, and a file that
        // does not exist is not a repair case.
        let new_path = dir.join("epg.db");
        let store = EpgStore::open(&new_path).unwrap();
        drop(store);
        assert!(super::store_missing_columns(&new_path).is_empty());
        assert!(super::store_missing_columns(&dir.join("absent.db")).is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }
}
