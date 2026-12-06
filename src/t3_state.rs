use crate::token::sha256_hex;
use chrono::{DateTime, NaiveDateTime, Utc};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const TERMINAL_RUN_STATUSES: [&str; 5] = [
    "completed",
    "failed",
    "cancelled",
    "interrupted",
    "rolled_back",
];

const IDLE_PROVIDER_THREAD_STATUSES: [&str; 6] = [
    "idle",
    "stopped",
    "closed",
    "archived",
    "completed",
    "failed",
];

pub fn parse_iso_timestamp(val: &str) -> Option<f64> {
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.timestamp() as f64 + (dt.timestamp_subsec_nanos() as f64 / 1e9));
    }
    let normalized = if let Some(stripped) = trimmed.strip_suffix('Z') {
        format!("{stripped}+00:00")
    } else {
        trimmed.to_string()
    };
    if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
        return Some(dt.timestamp() as f64 + (dt.timestamp_subsec_nanos() as f64 / 1e9));
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S%.f"))
        .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S"))
        .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S"))
    {
        let dt = DateTime::<Utc>::from_naive_utc_and_offset(ndt, Utc);
        return Some(dt.timestamp() as f64 + (dt.timestamp_subsec_nanos() as f64 / 1e9));
    }
    None
}

pub fn now_epoch_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

const ALL_ANTIGRAVITY_CTE: &str = "WITH agy_threads AS (
     SELECT * FROM orchestration_v2_projection_provider_threads
     WHERE driver = 'antigravity' OR provider = 'antigravity' OR provider_instance_id = 'antigravity'
 ), agy_instances AS (
     SELECT value FROM json_each(?1)
     UNION SELECT provider_instance_id FROM agy_threads
     UNION SELECT provider FROM agy_threads
 ), agy_runs AS (
     SELECT thread_id, status FROM orchestration_v2_projection_runs
     WHERE provider = 'antigravity' OR provider_instance_id = 'antigravity'
        OR provider_instance_id IN agy_instances OR provider IN agy_instances
 )";

const MANAGED_ANTIGRAVITY_CTE: &str = "WITH matched_instances AS (
     SELECT value FROM json_each(?1)
 ), agy_threads AS (
     SELECT * FROM orchestration_v2_projection_provider_threads
     WHERE COALESCE(NULLIF(provider_instance_id, ''), provider) IN matched_instances
        OR (NULLIF(provider_instance_id, '') IS NULL
            AND NULLIF(provider, '') IS NULL
            AND driver = 'antigravity')
 ), agy_runs AS (
     SELECT thread_id, status FROM orchestration_v2_projection_runs
     WHERE COALESCE(NULLIF(provider_instance_id, ''), provider) IN matched_instances
        OR thread_id IN (SELECT thread_id FROM agy_threads)
 )";

const ANTIGRAVITY_BUSY_SELECT_TAIL: &str = "
 SELECT EXISTS (
     SELECT 1 FROM agy_runs WHERE status IS NULL OR status NOT IN (?2, ?3, ?4, ?5, ?6)
 ) OR EXISTS (
     SELECT 1 FROM agy_threads
     WHERE status IS NULL OR status NOT IN (?7, ?8, ?9, ?10, ?11, ?12)
        OR COALESCE(json_type(payload_json), '') <> 'object'
        OR COALESCE(json_type(payload_json, '$.pendingBackgroundTasks'), 'array') <> 'array'
        OR json_array_length(payload_json, '$.pendingBackgroundTasks') > 0
 ) OR EXISTS (
     SELECT 1 FROM orchestration_v2_projection_runtime_requests
     WHERE (resolved_at IS NULL OR status IS NULL OR status = 'pending')
       AND thread_id IN (SELECT thread_id FROM agy_runs UNION SELECT thread_id FROM agy_threads)
 )";

#[derive(Clone, Debug, Default)]
pub struct ManagedProfileScope {
    pub profile_dirs: HashSet<String>,
    pub instance_ids: HashSet<String>,
}

impl ManagedProfileScope {
    pub fn matches_instance_id(&self, id: &str) -> bool {
        if self.instance_ids.iter().any(|m| m.eq_ignore_ascii_case(id)) {
            return true;
        }
        let hash = sha256_hex(id);
        self.profile_dirs.iter().any(|d| d.eq_ignore_ascii_case(&hash))
    }

    pub fn is_empty(&self) -> bool {
        self.profile_dirs.is_empty() && self.instance_ids.is_empty()
    }
}

pub enum ActivityScope<'a> {
    AllAntigravity(&'a HashSet<String>),
    ManagedOnly(&'a ManagedProfileScope),
}

/// Read all activity signals in one SQLite snapshot. Unknown schema or malformed
/// Antigravity data must not be treated as proof that the account is idle.
pub fn antigravity_busy(db_path: &Path, profile_dirs: &HashSet<String>) -> Option<bool> {
    antigravity_busy_with_scope(db_path, &ActivityScope::AllAntigravity(profile_dirs))
}

pub fn antigravity_busy_with_scope(db_path: &Path, scope: &ActivityScope<'_>) -> Option<bool> {
    if let ActivityScope::ManagedOnly(managed) = scope {
        if managed.is_empty() {
            return Some(false);
        }
    }

    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let mut conn = Connection::open_with_flags(db_path, flags).ok()?;
    conn.busy_timeout(Duration::from_secs(2)).ok()?;
    let tx = conn.transaction().ok()?;

    let (cte_sql, instance_ids) = match scope {
        ActivityScope::AllAntigravity(profile_dirs) => {
            let mut ids = Vec::new();
            {
                let mut stmt = tx
                    .prepare(
                        "SELECT DISTINCT COALESCE(provider_instance_id, provider)
                     FROM orchestration_v2_projection_runs",
                    )
                    .ok()?;
                let rows = stmt.query_map([], |row| row.get::<_, String>(0)).ok()?;
                for row in rows {
                    let id = row.ok()?;
                    let profile_dir = sha256_hex(&id);
                    if profile_dirs
                        .iter()
                        .any(|d| d.eq_ignore_ascii_case(&profile_dir))
                    {
                        ids.push(id);
                    }
                }
            }
            (ALL_ANTIGRAVITY_CTE, ids)
        }
        ActivityScope::ManagedOnly(managed) => {
            let mut matched_set: HashSet<String> = managed.instance_ids.clone();
            {
                let mut stmt = tx
                    .prepare(
                        "SELECT DISTINCT id FROM (
                             SELECT provider_instance_id AS id FROM orchestration_v2_projection_runs
                                 WHERE provider_instance_id IS NOT NULL AND provider_instance_id <> ''
                             UNION
                             SELECT provider AS id FROM orchestration_v2_projection_runs
                                 WHERE provider IS NOT NULL AND provider <> ''
                             UNION
                             SELECT provider_instance_id AS id FROM orchestration_v2_projection_provider_threads
                                 WHERE provider_instance_id IS NOT NULL AND provider_instance_id <> ''
                             UNION
                             SELECT provider AS id FROM orchestration_v2_projection_provider_threads
                                 WHERE provider IS NOT NULL AND provider <> ''
                         )",
                    )
                    .ok()?;
                let rows = stmt.query_map([], |row| row.get::<_, String>(0)).ok()?;
                for row in rows {
                    let id = row.ok()?;
                    if managed.matches_instance_id(&id) {
                        matched_set.insert(id);
                    }
                }
            }
            (MANAGED_ANTIGRAVITY_CTE, matched_set.into_iter().collect())
        }
    };

    let sql = format!("{cte_sql}{ANTIGRAVITY_BUSY_SELECT_TAIL}");
    let ids_json = serde_json::to_string(&instance_ids).ok()?;
    tx.query_row(
        &sql,
        rusqlite::params_from_iter(
            std::iter::once(ids_json.as_str())
                .chain(TERMINAL_RUN_STATUSES)
                .chain(IDLE_PROVIDER_THREAD_STATUSES),
        ),
        |row| row.get(0),
    )
    .ok()
}

/// Query T3 `statev2.sqlite` strictly read-only for busy, recently completed, or pending threads.
///
/// Returns `None` on any read or SQLite error so callers fail safe and never terminate processes.
pub fn get_busy_thread_ids_with_scope(
    db_path: &Path,
    grace_seconds: u64,
    scope: Option<&ManagedProfileScope>,
) -> Option<HashSet<String>> {
    if let Some(s) = scope {
        if s.is_empty() {
            return Some(HashSet::new());
        }
    }

    if !db_path.is_file() {
        return None;
    }

    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db_path, flags).ok()?;
    let _ = conn.busy_timeout(Duration::from_secs(2));

    let instance_allowed = |inst: Option<&str>| -> bool {
        let Some(s) = scope else {
            return true;
        };
        match inst.filter(|v| !v.is_empty()) {
            Some(id) => s.matches_instance_id(id),
            None => true,
        }
    };

    let mut managed_threads = HashSet::new();
    let mut other_threads = HashSet::new();
    if scope.is_some() {
        let mut stmt = conn
            .prepare(
                "SELECT DISTINCT thread_id, provider_instance_id FROM orchestration_v2_projection_runs \
                 UNION \
                 SELECT DISTINCT thread_id, provider_instance_id FROM orchestration_v2_projection_provider_threads",
            )
            .ok()?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            })
            .ok()?;
        for item in rows {
            let (tid_opt, inst_opt) = item.ok()?;
            let Some(tid) = tid_opt.filter(|s| !s.is_empty()) else {
                continue;
            };
            if instance_allowed(inst_opt.as_deref()) {
                managed_threads.insert(tid);
            } else {
                other_threads.insert(tid);
            }
        }
    }

    let now = now_epoch_secs();
    let grace = grace_seconds as f64;
    let mut busy = HashSet::new();

    {
        let mut stmt = conn
            .prepare(
                "SELECT DISTINCT thread_id, provider_instance_id FROM orchestration_v2_projection_runs \
                 WHERE status NOT IN (?, ?, ?, ?, ?)",
            )
            .ok()?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(TERMINAL_RUN_STATUSES), |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            })
            .ok()?;
        for item in rows {
            let (tid_opt, inst_opt) = item.ok()?;
            if let Some(id) = tid_opt.filter(|s| !s.is_empty()) {
                if instance_allowed(inst_opt.as_deref()) {
                    busy.insert(id);
                }
            }
        }
    }

    {
        let mut stmt = conn
            .prepare(
                "SELECT thread_id, provider_instance_id, status, updated_at, payload_json \
                 FROM orchestration_v2_projection_provider_threads \
                 WHERE provider_instance_id = 'antigravity' OR driver = 'antigravity'",
            )
            .ok()?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            })
            .ok()?;

        for item in rows {
            let (tid_opt, inst_opt, status_opt, updated_opt, payload_opt) = item.ok()?;
            let Some(tid) = tid_opt.filter(|s| !s.is_empty()) else {
                continue;
            };
            if !instance_allowed(inst_opt.as_deref()) {
                continue;
            }

            let status = status_opt.unwrap_or_default().to_ascii_lowercase();
            if !IDLE_PROVIDER_THREAD_STATUSES.contains(&status.as_str()) {
                busy.insert(tid.clone());
            }

            if let Some(raw_payload) = payload_opt {
                if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw_payload) {
                    if let Some(Value::Array(tasks)) = map.get("pendingBackgroundTasks") {
                        if !tasks.is_empty() {
                            busy.insert(tid.clone());
                        }
                    }
                }
            }

            if grace_seconds > 0 {
                if let Some(updated_str) = updated_opt {
                    if let Some(ts) = parse_iso_timestamp(&updated_str) {
                        if (now - ts) < grace {
                            busy.insert(tid);
                        }
                    }
                }
            }
        }
    }

    {
        let mut stmt = conn
            .prepare(
                "SELECT DISTINCT thread_id FROM orchestration_v2_projection_runtime_requests \
                 WHERE resolved_at IS NULL OR status = 'pending'",
            )
            .ok()?;
        let rows = stmt
            .query_map([], |row| row.get::<_, Option<String>>(0))
            .ok()?;
        for item in rows {
            let tid = item.ok()?;
            if let Some(id) = tid.filter(|s| !s.is_empty()) {
                if scope.is_none() || managed_threads.contains(&id) || !other_threads.contains(&id) {
                    busy.insert(id);
                }
            }
        }
    }

    if grace_seconds > 0 {
        let mut stmt = conn
            .prepare(
                "SELECT thread_id, provider_instance_id, MAX(completed_at) \
                 FROM orchestration_v2_projection_runs \
                 WHERE completed_at IS NOT NULL GROUP BY thread_id, provider_instance_id",
            )
            .ok()?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .ok()?;
        for item in rows {
            let (tid_opt, inst_opt, completed_opt) = item.ok()?;
            let Some(tid) = tid_opt.filter(|s| !s.is_empty()) else {
                continue;
            };
            if !instance_allowed(inst_opt.as_deref()) {
                continue;
            }
            if let Some(completed_str) = completed_opt {
                if let Some(ts) = parse_iso_timestamp(&completed_str) {
                    if (now - ts) < grace {
                        busy.insert(tid);
                    }
                }
            }
        }
    }

    Some(busy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::SecondsFormat;

    #[test]
    fn busy_threads_detects_running_pending_and_grace_window() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("statev2.sqlite");

        // Missing DB returns None (fail safe)
        assert!(get_busy_thread_ids_with_scope(&db, 5, None).is_none());

        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE orchestration_v2_projection_runs (
                run_id TEXT, thread_id TEXT, provider_instance_id TEXT, status TEXT, completed_at TEXT
             );
             CREATE TABLE orchestration_v2_projection_provider_threads (
                thread_id TEXT, provider_instance_id TEXT, driver TEXT, status TEXT, updated_at TEXT, payload_json TEXT
             );
             CREATE TABLE orchestration_v2_projection_runtime_requests (
                runtime_request_id TEXT, thread_id TEXT, status TEXT, resolved_at TEXT
             );",
        )
        .unwrap();

        let old_ts = "2020-01-01T00:00:00Z";
        let recent_ts = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);

        // t-running: active run
        conn.execute(
            "INSERT INTO orchestration_v2_projection_runs VALUES ('r1', 't-running', 'antigravity', 'running', NULL)",
            [],
        )
        .unwrap();
        // t-bg: idle status but non-empty pendingBackgroundTasks
        conn.execute(
            "INSERT INTO orchestration_v2_projection_provider_threads VALUES ('t-bg', 'antigravity', 'antigravity', 'idle', ?, '{\"pendingBackgroundTasks\":[\"job1\"]}')",
            [old_ts],
        )
        .unwrap();
        // t-req: pending approval/question
        conn.execute(
            "INSERT INTO orchestration_v2_projection_runtime_requests VALUES ('req1', 't-req', 'pending', NULL)",
            [],
        )
        .unwrap();
        // t-grace: completed right now within grace window
        conn.execute(
            "INSERT INTO orchestration_v2_projection_runs VALUES ('r2', 't-grace', 'antigravity', 'completed', ?)",
            [&recent_ts],
        )
        .unwrap();
        // t-idle: completed long ago, idle, no pending tasks
        conn.execute(
            "INSERT INTO orchestration_v2_projection_runs VALUES ('r3', 't-idle', 'antigravity', 'completed', ?)",
            [old_ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_provider_threads VALUES ('t-idle', 'antigravity', 'antigravity', 'idle', ?, '{\"pendingBackgroundTasks\":[]}')",
            [old_ts],
        )
        .unwrap();

        let busy = get_busy_thread_ids_with_scope(&db, 10, None).unwrap();
        assert!(busy.contains("t-running"));
        assert!(busy.contains("t-bg"));
        assert!(busy.contains("t-req"));
        assert!(busy.contains("t-grace"));
        assert!(!busy.contains("t-idle"));
    }
}

#[cfg(test)]
mod rotation_tests {
    use super::*;

    #[test]
    fn antigravity_activity_scopes_runs_and_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("statev2.sqlite");
        assert_eq!(antigravity_busy(&db, &HashSet::new()), None);
        let conn = Connection::open(&db).unwrap();
        assert_eq!(antigravity_busy(&db, &HashSet::new()), None);
        conn.execute_batch(
            "CREATE TABLE orchestration_v2_projection_runs (
                thread_id TEXT, provider TEXT, provider_instance_id TEXT, status TEXT
             );
             CREATE TABLE orchestration_v2_projection_provider_threads (
                thread_id TEXT, provider TEXT, provider_instance_id TEXT, driver TEXT, status TEXT, payload_json TEXT
             );
             CREATE TABLE orchestration_v2_projection_runtime_requests (
                thread_id TEXT, status TEXT, resolved_at TEXT
             );
             INSERT INTO orchestration_v2_projection_runs VALUES ('other', 'codex', 'codex', 'running');
             INSERT INTO orchestration_v2_projection_provider_threads
                VALUES ('agy', 'personal-2', 'personal-2', 'antigravity', 'idle', '{}');"
        ).unwrap();
        assert_eq!(antigravity_busy(&db, &HashSet::new()), Some(false));
        conn.execute_batch("INSERT INTO orchestration_v2_projection_runs VALUES ('queued', 'custom', 'custom', 'queued');").unwrap();
        let profile_dirs = HashSet::from([sha256_hex("custom")]);
        assert_eq!(antigravity_busy(&db, &profile_dirs), Some(true));
        conn.execute_batch(
            "DELETE FROM orchestration_v2_projection_runs WHERE thread_id = 'queued';",
        )
        .unwrap();
        conn.execute_batch("INSERT INTO orchestration_v2_projection_runs VALUES ('agy', 'personal-2', 'personal-2', 'running');").unwrap();
        assert_eq!(antigravity_busy(&db, &HashSet::new()), Some(true));
        conn.execute_batch("UPDATE orchestration_v2_projection_runs SET status = 'completed' WHERE thread_id='agy';
                            INSERT INTO orchestration_v2_projection_runtime_requests VALUES ('agy', 'pending', NULL);").unwrap();
        assert_eq!(antigravity_busy(&db, &HashSet::new()), Some(true));
        conn.execute_batch("DELETE FROM orchestration_v2_projection_runtime_requests;
                            UPDATE orchestration_v2_projection_provider_threads SET payload_json='{\"pendingBackgroundTasks\":[1]}';").unwrap();
        assert_eq!(antigravity_busy(&db, &HashSet::new()), Some(true));
        conn.execute_batch(
            "UPDATE orchestration_v2_projection_provider_threads SET payload_json='invalid';",
        )
        .unwrap();
        assert_eq!(antigravity_busy(&db, &HashSet::new()), None);
    }

    #[test]
    fn managed_scope_ignores_excluded_profile_activity_and_protects_managed_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("statev2.sqlite");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE orchestration_v2_projection_runs (
                thread_id TEXT, provider TEXT, provider_instance_id TEXT, status TEXT, completed_at TEXT
             );
             CREATE TABLE orchestration_v2_projection_provider_threads (
                thread_id TEXT, provider TEXT, provider_instance_id TEXT, driver TEXT, status TEXT, updated_at TEXT, payload_json TEXT
             );
             CREATE TABLE orchestration_v2_projection_runtime_requests (
                thread_id TEXT, status TEXT, resolved_at TEXT
             );
             -- Excluded profile has running run, active thread, pending request, and invalid payload_json
             INSERT INTO orchestration_v2_projection_provider_threads
                VALUES ('t-excl', 'antigravity', 'antigravity_secondary', 'antigravity', 'running', '2020-01-01T00:00:00Z', 'invalid');
             INSERT INTO orchestration_v2_projection_runs
                VALUES ('t-excl', 'antigravity', 'antigravity_secondary', 'running', NULL);
             INSERT INTO orchestration_v2_projection_runtime_requests
                VALUES ('t-excl', 'pending', NULL);
             -- Managed primary profile is completely idle
             INSERT INTO orchestration_v2_projection_provider_threads
                VALUES ('t-main', 'antigravity', 'antigravity', 'antigravity', 'idle', '2020-01-01T00:00:00Z', '{\"pendingBackgroundTasks\":[]}');
             INSERT INTO orchestration_v2_projection_runs
                VALUES ('t-main', 'antigravity', 'antigravity', 'completed', '2020-01-01T00:00:00Z');",
        )
        .unwrap();

        let primary_scope = ManagedProfileScope {
            profile_dirs: HashSet::from([sha256_hex("antigravity")]),
            instance_ids: HashSet::from(["antigravity".to_string()]),
        };

        // Excluded profile activity must NOT block managed primary rotation or idle-restart
        assert_eq!(
            antigravity_busy_with_scope(&db, &ActivityScope::ManagedOnly(&primary_scope)),
            Some(false)
        );
        let busy_threads = get_busy_thread_ids_with_scope(&db, 10, Some(&primary_scope)).unwrap();
        assert!(busy_threads.is_empty());

        // Starting work on managed primary MUST block both rotation and idle-restart
        conn.execute(
            "INSERT INTO orchestration_v2_projection_runs VALUES ('t-main', 'antigravity', 'antigravity', 'running', NULL)",
            [],
        )
        .unwrap();
        assert_eq!(
            antigravity_busy_with_scope(&db, &ActivityScope::ManagedOnly(&primary_scope)),
            Some(true)
        );
        let busy_threads = get_busy_thread_ids_with_scope(&db, 10, Some(&primary_scope)).unwrap();
        assert!(busy_threads.contains("t-main"));
        assert!(!busy_threads.contains("t-excl"));

        // Conversely, scoping ONLY to secondary ignores default 'antigravity' activity
        conn.execute_batch(
            "UPDATE orchestration_v2_projection_provider_threads
                SET status='idle', payload_json='{}' WHERE thread_id='t-excl';
             UPDATE orchestration_v2_projection_runs
                SET status='completed' WHERE thread_id='t-excl';
             DELETE FROM orchestration_v2_projection_runtime_requests WHERE thread_id='t-excl';",
        )
        .unwrap();
        let secondary_scope = ManagedProfileScope {
            profile_dirs: HashSet::from([sha256_hex("antigravity_secondary")]),
            instance_ids: HashSet::from(["antigravity_secondary".to_string()]),
        };
        assert_eq!(
            antigravity_busy_with_scope(&db, &ActivityScope::ManagedOnly(&secondary_scope)),
            Some(false)
        );
    }
}
