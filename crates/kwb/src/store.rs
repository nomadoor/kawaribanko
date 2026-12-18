//! The queue on disk: one SQLite file in the owner-only state folder.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension, Row};
use serde_json::Value;

use crate::procs::process_start;

pub const MAX_ETA: f64 = 30.0 * 24.0 * 3600.0;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS jobs (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  submit_id TEXT UNIQUE, token TEXT NOT NULL,
  label TEXT, key TEXT, cmd TEXT NOT NULL, cwd TEXT NOT NULL, env TEXT NOT NULL,
  session TEXT, light INTEGER NOT NULL DEFAULT 0, after INTEGER, eta_declared REAL,
  state TEXT NOT NULL, submitted_at REAL NOT NULL, started_at REAL, ended_at REAL,
  exit_code INTEGER, pid INTEGER, pid_start TEXT, cancel INTEGER NOT NULL DEFAULT 0, log TEXT,
  reason TEXT, uses TEXT, serve TEXT, ready TEXT, vram_left INTEGER, ready_at REAL
);
CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
";

const INDEXES: &str = "
CREATE INDEX IF NOT EXISTS jobs_state ON jobs(state);
CREATE INDEX IF NOT EXISTS jobs_key ON jobs(key, state, ended_at);
CREATE INDEX IF NOT EXISTS jobs_ended ON jobs(ended_at);
";

/// Columns added after the first databases were made, with what old rows get. Those databases
/// exist only on the owner's own PC, from before the first commit; nothing was ever published.
const ADDED_COLUMNS: [(&str, &str); 21] = [
    ("submit_id", "TEXT"),
    ("token", "TEXT"),
    ("label", "TEXT"),
    ("key", "TEXT"),
    ("session", "TEXT"),
    ("light", "INTEGER NOT NULL DEFAULT 0"),
    ("after", "INTEGER"),
    ("eta_declared", "REAL"),
    ("started_at", "REAL"),
    ("ended_at", "REAL"),
    ("exit_code", "INTEGER"),
    ("pid", "INTEGER"),
    ("pid_start", "TEXT"),
    ("cancel", "INTEGER NOT NULL DEFAULT 0"),
    ("log", "TEXT"),
    ("reason", "TEXT"),
    ("uses", "TEXT"),
    ("serve", "TEXT"),
    ("ready", "TEXT"),
    ("vram_left", "INTEGER"),
    ("ready_at", "REAL"),
];

pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("the system gives no random bytes");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// One row of `jobs`, read by column name (old databases have their columns in another order).
#[derive(Clone, Debug)]
pub struct Job {
    pub id: i64,
    pub token: String,
    pub label: Option<String>,
    pub key: Option<String>,
    pub cmd: Vec<String>,
    pub cwd: String,
    pub env: String,
    pub session: Option<String>,
    pub light: bool,
    pub after: Option<i64>,
    pub eta_declared: Option<f64>,
    pub state: String,
    pub submitted_at: f64,
    pub started_at: Option<f64>,
    pub ended_at: Option<f64>,
    pub exit_code: Option<i64>,
    pub pid: Option<i64>,
    pub pid_start: Option<String>,
    pub cancel: i64,
    pub log: Option<String>,
    pub reason: Option<String>,
    /// The holder this job works through (see `daemon::Core::holders`): left loaded at its start.
    pub uses: Option<String>,
    /// For `kwb serve`: the holder name the server becomes once it is ready.
    pub serve: Option<String>,
    /// For `kwb serve`: the shell command that succeeds once the server is ready.
    pub ready: Option<String>,
    /// MiB the card held more after the job than at its lowest while it ran, when that is a lot:
    /// something it started kept its memory (a server left behind).
    pub vram_left: Option<i64>,
}

impl Job {
    fn from_row(r: &Row) -> rusqlite::Result<Job> {
        let cmd: String = r.get("cmd")?;
        Ok(Job {
            id: r.get("id")?,
            token: r.get("token")?,
            label: r.get("label")?,
            key: r.get("key")?,
            cmd: serde_json::from_str(&cmd).unwrap_or_default(),
            cwd: r.get("cwd")?,
            env: r.get("env")?,
            session: r.get("session")?,
            light: r.get::<_, i64>("light")? != 0,
            after: r.get("after")?,
            eta_declared: r.get("eta_declared")?,
            state: r.get("state")?,
            submitted_at: r.get("submitted_at")?,
            started_at: r.get("started_at")?,
            ended_at: r.get("ended_at")?,
            exit_code: r.get("exit_code")?,
            pid: r.get("pid")?,
            pid_start: r.get("pid_start")?,
            cancel: r.get("cancel")?,
            log: r.get("log")?,
            reason: r.get("reason")?,
            uses: r.get("uses")?,
            serve: r.get("serve")?,
            ready: r.get("ready")?,
            vram_left: r.get("vram_left")?,
        })
    }

    /// The leader (the supervisor the daemon launched) is the process it was, and alive.
    pub fn leader_alive_by_pid(&self) -> bool {
        match (self.pid, &self.pid_start) {
            (Some(pid), Some(start)) if pid > 0 => process_start(pid as i32).as_ref() == Some(start),
            _ => false,
        }
    }
}

pub struct Store {
    pub db: Connection,
}

pub type Result<T> = rusqlite::Result<T>;

impl Store {
    pub fn open(path: &Path) -> Result<Store> {
        let db = Connection::open(path)?;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))?;
        db.execute_batch("PRAGMA secure_delete=ON")?; // erased environments leave no copy in free pages
        db.execute_batch(SCHEMA)?;
        let store = Store { db };
        store.migrate()?;
        store.db.execute_batch(INDEXES)?;
        Ok(store)
    }

    fn migrate(&self) -> Result<()> {
        let have: Vec<String> = self
            .db
            .prepare("PRAGMA table_info(jobs)")?
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<Result<_>>()?;
        for (name, decl) in ADDED_COLUMNS {
            if !have.iter().any(|h| h == name) {
                self.db.execute_batch(&format!("ALTER TABLE jobs ADD COLUMN {name} {decl}"))?;
            }
        }
        self.db.execute_batch("CREATE UNIQUE INDEX IF NOT EXISTS jobs_submit_id ON jobs(submit_id)")?;
        let ids: Vec<i64> = self
            .db
            .prepare("SELECT id FROM jobs WHERE token IS NULL OR token=''")?
            .query_map([], |r| r.get(0))?
            .collect::<Result<_>>()?;
        for id in ids {
            self.db.execute("UPDATE jobs SET token=? WHERE id=?", params![random_hex(16), id])?;
        }
        let leaders: Vec<(i64, i64)> = self
            .db
            .prepare("SELECT id, pid FROM jobs WHERE state IN ('starting','running','serving') AND pid IS NOT NULL AND pid_start IS NULL")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_>>()?;
        for (id, pid) in leaders {
            self.db.execute("UPDATE jobs SET pid_start=? WHERE id=?", params![process_start(pid as i32), id])?;
        }
        // Only a waiting job still needs its environment; older versions could leave it behind.
        self.db.execute("UPDATE jobs SET env='{}' WHERE state != 'queued' AND env != '{}'", [])?;
        self.db.execute(
            "UPDATE jobs SET eta_declared=NULL WHERE eta_declared IS NOT NULL
             AND (typeof(eta_declared) NOT IN ('real','integer') OR eta_declared < 0 OR eta_declared > ?)",
            params![MAX_ETA],
        )?;
        Ok(())
    }

    pub fn jobs(&self, where_sql: &str, args: impl rusqlite::Params) -> Result<Vec<Job>> {
        self.db.prepare(&format!("SELECT * FROM jobs {where_sql}"))?.query_map(args, Job::from_row)?.collect()
    }

    pub fn job(&self, id: i64) -> Result<Option<Job>> {
        self.db.query_row("SELECT * FROM jobs WHERE id=?", [id], Job::from_row).optional()
    }

    pub fn ids(&self, sql: &str, args: impl rusqlite::Params) -> Result<Vec<i64>> {
        self.db.prepare(sql)?.query_map(args, |r| r.get(0))?.collect()
    }

    pub fn exec(&self, sql: &str, args: impl rusqlite::Params) -> Result<usize> {
        self.db.execute(sql, args)
    }

    /// Several writes that must land together.
    pub fn tx<T>(&self, f: impl FnOnce(&Store) -> Result<T>) -> Result<T> {
        /// Rolls back unless committed, also when `f` panics.
        struct Open<'a>(&'a Connection);
        impl Drop for Open<'_> {
            fn drop(&mut self) {
                if !self.0.is_autocommit() {
                    let _ = self.0.execute_batch("ROLLBACK");
                }
            }
        }
        self.db.execute_batch("BEGIN IMMEDIATE")?;
        let open = Open(&self.db);
        let v = f(self)?;
        self.db.execute_batch("COMMIT")?; // a failed COMMIT (disk full) is rolled back by `open`
        drop(open);
        Ok(v)
    }

    pub fn meta(&self, k: &str) -> Result<Option<Value>> {
        let v: Option<String> = self.db.query_row("SELECT v FROM meta WHERE k=?", [k], |r| r.get(0)).optional()?;
        Ok(v.and_then(|s| serde_json::from_str(&s).ok()))
    }

    pub fn set_meta(&self, k: &str, v: &Value) -> Result<()> {
        self.db.execute(
            "INSERT INTO meta(k, v) VALUES(?, ?) ON CONFLICT(k) DO UPDATE SET v=excluded.v",
            params![k, v.to_string()],
        )?;
        Ok(())
    }

    pub fn hold(&self) -> Result<bool> {
        Ok(self.meta("hold")?.is_some_and(|v| v.as_bool().unwrap_or(false)))
    }

    pub fn mode(&self) -> Result<String> {
        Ok(self.meta("mode")?.and_then(|v| v.as_str().map(str::to_string)).unwrap_or_else(|| "auto".into()))
    }

    pub fn manual(&self) -> Result<Vec<i64>> {
        Ok(self
            .meta("manual")?
            .and_then(|v| v.as_array().map(|a| a.iter().filter_map(Value::as_i64).collect()))
            .unwrap_or_default())
    }

    pub fn version(&self) -> Result<i64> {
        Ok(self.meta("version")?.and_then(|v| v.as_i64()).unwrap_or(0))
    }

    pub fn bump_version(&self) -> Result<()> {
        self.set_meta("version", &Value::from(self.version()? + 1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_database_from_before_tokens_is_brought_up_to_date() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("k.db");
        let old = Connection::open(&path).unwrap();
        old.execute_batch(
            "CREATE TABLE jobs (id INTEGER PRIMARY KEY AUTOINCREMENT, label TEXT, key TEXT,
             cmd TEXT NOT NULL, cwd TEXT NOT NULL, env TEXT NOT NULL, light INTEGER NOT NULL DEFAULT 0,
             after INTEGER, eta_declared REAL, state TEXT NOT NULL, submitted_at REAL NOT NULL,
             started_at REAL, ended_at REAL, exit_code INTEGER, pid INTEGER);
             INSERT INTO jobs(cmd, cwd, env, eta_declared, state, submitted_at)
               VALUES('[\"true\"]', '/tmp', '{\"A\":\"b\"}', 1e999, 'queued', 1.0);
             INSERT INTO jobs(cmd, cwd, env, state, submitted_at)
               VALUES('[\"true\"]', '/tmp', '{\"KEY\":\"secret\"}', 'done', 1.0);",
        )
        .unwrap();
        drop(old);
        let s = Store::open(&path).unwrap();
        let a = s.job(1).unwrap().unwrap();
        assert_eq!(a.token.len(), 32);
        assert_eq!(a.eta_declared, None); // an infinite declaration is dropped
        assert_eq!(a.env, "{\"A\":\"b\"}"); // still waiting: it keeps its environment
        assert_eq!(s.job(2).unwrap().unwrap().env, "{}");
    }

    #[test]
    fn meta_values_round_trip_and_the_version_grows() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("k.db")).unwrap();
        assert_eq!(s.version().unwrap(), 0);
        s.tx(|s| s.bump_version()).unwrap();
        s.bump_version().unwrap();
        assert_eq!(s.version().unwrap(), 2);
        assert!(!s.hold().unwrap());
        s.set_meta("manual", &serde_json::json!([3, 1])).unwrap();
        assert_eq!(s.manual().unwrap(), vec![3, 1]);
        let failed: Result<()> = s.tx(|s| {
            s.bump_version()?;
            Err(rusqlite::Error::InvalidQuery)
        });
        assert!(failed.is_err());
        assert_eq!(s.version().unwrap(), 2); // rolled back
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = s.tx(|s| -> Result<()> {
                s.bump_version()?;
                panic!("in the middle");
            });
        }));
        assert!(panicked.is_err());
        assert_eq!(s.version().unwrap(), 2); // rolled back, and the next one can begin
        s.tx(|s| s.bump_version()).unwrap();
        assert_eq!(s.version().unwrap(), 3);
    }
}
