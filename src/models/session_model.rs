use chrono::{DateTime, Local, NaiveDate};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tracing::info;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PrintStatsSummary {
    pub total_prints_all: u32,
    pub total_prints_today: u32,
}

pub const DEFAULT_DB_PATH: &str = "booth_sessions.db";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PhotoSession {
    pub id: String,
    pub created_at: String,
    pub template_id: String,
    pub composite_path: String,
    pub share_url: String,
    pub upload_status: String, // "PENDING", "UPLOADED", "FAILED"
    pub printed_copies: u32,
    #[serde(default)]
    pub event_id: String,
    #[serde(default)]
    pub customer_name: String,
    #[serde(default)]
    pub customer_phone: String,
    #[serde(default)]
    pub template_name: String,
    #[serde(default)]
    pub template_paper: String,
}

const SESSION_SELECT_COLS: &str =
    "id, created_at, template_id, composite_path, share_url, upload_status, printed_copies, event_id, customer_name, customer_phone, template_name, template_paper";

fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<PhotoSession> {
    Ok(PhotoSession {
        id: row.get(0)?,
        created_at: row.get(1)?,
        template_id: row.get(2)?,
        composite_path: row.get(3)?,
        share_url: row.get(4)?,
        upload_status: row.get(5)?,
        printed_copies: row.get(6)?,
        event_id: row.get(7).unwrap_or_default(),
        customer_name: row.get(8).unwrap_or_default(),
        customer_phone: row.get(9).unwrap_or_default(),
        template_name: row.get(10).unwrap_or_default(),
        template_paper: row.get(11).unwrap_or_default(),
    })
}

pub struct SessionModel {
    conn: Arc<Mutex<Connection>>,
}

impl SessionModel {
    pub fn open<P: AsRef<Path>>(path: P) -> anyhow::Result<Self> {
        let conn = Connection::open(path)?;
        let model = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        model.init_db()?;
        Ok(model)
    }

    pub fn init_db(&self) -> anyhow::Result<()> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| anyhow::anyhow!("Mutex poison error: {}", e))?;
        conn.execute(
            "CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                created_at TEXT NOT NULL,
                template_id TEXT NOT NULL,
                composite_path TEXT NOT NULL,
                share_url TEXT NOT NULL,
                upload_status TEXT NOT NULL,
                printed_copies INTEGER NOT NULL DEFAULT 0,
                event_id TEXT NOT NULL DEFAULT '',
                customer_name TEXT NOT NULL DEFAULT '',
                customer_phone TEXT NOT NULL DEFAULT '',
                template_name TEXT NOT NULL DEFAULT '',
                template_paper TEXT NOT NULL DEFAULT ''
            )",
            [],
        )?;
        // Safe additive migrations for older databases
        for alter in [
            "ALTER TABLE sessions ADD COLUMN event_id TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE sessions ADD COLUMN customer_name TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE sessions ADD COLUMN customer_phone TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE sessions ADD COLUMN template_name TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE sessions ADD COLUMN template_paper TEXT NOT NULL DEFAULT ''",
        ] {
            let _ = conn.execute(alter, []);
        }
        info!("SQLite database initialized successfully.");
        Ok(())
    }

    pub fn create_session(&self, session: &PhotoSession) -> anyhow::Result<()> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| anyhow::anyhow!("Mutex poison error: {}", e))?;
        conn.execute(
            "INSERT INTO sessions (id, created_at, template_id, composite_path, share_url, upload_status, printed_copies, event_id, customer_name, customer_phone, template_name, template_paper)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                session.id,
                session.created_at,
                session.template_id,
                session.composite_path,
                session.share_url,
                session.upload_status,
                session.printed_copies,
                session.event_id,
                session.customer_name,
                session.customer_phone,
                session.template_name,
                session.template_paper
            ],
        )?;
        info!("Session created in DB: {}", session.id);
        Ok(())
    }

    pub fn add_printed_copies(&self, id: &str, copies: u32) -> anyhow::Result<()> {
        let amount = copies.max(1);
        let conn = self
            .conn
            .lock()
            .map_err(|e| anyhow::anyhow!("Mutex poison error: {}", e))?;
        conn.execute(
            "UPDATE sessions SET printed_copies = printed_copies + ?1 WHERE id = ?2",
            params![amount, id],
        )?;
        info!("Added {} printed copy(s) for session: {}", amount, id);
        Ok(())
    }

    #[allow(dead_code)]
    pub fn increment_printed_copies(&self, id: &str) -> anyhow::Result<()> {
        self.add_printed_copies(id, 1)
    }

    pub fn add_printed_copies_by_composite(&self, composite_path: &str, copies: u32) -> anyhow::Result<()> {
        let amount = copies.max(1);
        let conn = self
            .conn
            .lock()
            .map_err(|e| anyhow::anyhow!("Mutex poison error: {}", e))?;
        conn.execute(
            "UPDATE sessions SET printed_copies = printed_copies + ?1 WHERE composite_path = ?2",
            params![amount, composite_path],
        )?;
        info!("Added {} printed copy(s) for composite: {}", amount, composite_path);
        Ok(())
    }

    #[allow(dead_code)]
    pub fn increment_printed_copies_by_composite(&self, composite_path: &str) -> anyhow::Result<()> {
        self.add_printed_copies_by_composite(composite_path, 1)
    }

    #[allow(dead_code)]
    pub fn update_upload_status(&self, id: &str, status: &str) -> anyhow::Result<()> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| anyhow::anyhow!("Mutex poison error: {}", e))?;
        conn.execute(
            "UPDATE sessions SET upload_status = ?1 WHERE id = ?2",
            params![status, id],
        )?;
        info!("Updated upload status for session {}: {}", id, status);
        Ok(())
    }

    #[allow(dead_code)]
    pub fn get_session(&self, id: &str) -> anyhow::Result<Option<PhotoSession>> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| anyhow::anyhow!("Mutex poison error: {}", e))?;
        let sql = format!("SELECT {} FROM sessions WHERE id = ?1", SESSION_SELECT_COLS);
        let mut stmt = conn.prepare(&sql)?;

        let mut rows = stmt.query(params![id])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row_to_session(row)?))
        } else {
            Ok(None)
        }
    }

    /// Returns `(session_count, print_count)` for an event in a single SQLite pass.
    pub fn count_event_stats(&self, event_id: &str) -> (u32, u32) {
        let Ok(conn) = self.conn.lock() else {
            return (0, 0);
        };
        conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(printed_copies), 0) FROM sessions WHERE event_id = ?1",
            params![event_id],
            |row| Ok((row.get::<_, u32>(0)?, row.get::<_, u32>(1)?)),
        )
        .unwrap_or((0, 0))
    }

    /// Deletes all session records belonging to a specific event.
    pub fn delete_by_event(&self, event_id: &str) -> anyhow::Result<usize> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| anyhow::anyhow!("Mutex poison error: {}", e))?;
        let deleted = conn.execute("DELETE FROM sessions WHERE event_id = ?1", params![event_id])?;
        Ok(deleted)
    }

    /// Returns global print sheet totals (`all-time` and `today_local` in local time).
    #[allow(dead_code)]
    pub fn global_print_stats_for_date(&self, today_local: NaiveDate) -> PrintStatsSummary {
        let Ok(conn) = self.conn.lock() else {
            return PrintStatsSummary::default();
        };
        let Ok(mut stmt) =
            conn.prepare("SELECT created_at, printed_copies FROM sessions WHERE printed_copies > 0")
        else {
            return PrintStatsSummary::default();
        };
        let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?))
        }) else {
            return PrintStatsSummary::default();
        };

        let mut summary = PrintStatsSummary::default();
        for row in rows.flatten() {
            let (created_at, copies) = row;
            summary.total_prints_all = summary.total_prints_all.saturating_add(copies);
            if let Ok(dt) = DateTime::parse_from_rfc3339(&created_at) {
                if dt.with_timezone(&Local).date_naive() == today_local {
                    summary.total_prints_today = summary.total_prints_today.saturating_add(copies);
                }
            }
        }
        summary
    }

    /// Returns global print sheet totals strictly for sessions belonging to `event_ids`.
    /// Orphaned sessions from deleted events are excluded.
    pub fn global_print_stats_for_events_on_date(
        &self,
        event_ids: &[String],
        today_local: NaiveDate,
    ) -> PrintStatsSummary {
        if event_ids.is_empty() {
            return PrintStatsSummary::default();
        }
        let allowed: std::collections::HashSet<&str> =
            event_ids.iter().map(|s| s.as_str()).collect();
        let Ok(conn) = self.conn.lock() else {
            return PrintStatsSummary::default();
        };
        let Ok(mut stmt) = conn.prepare(
            "SELECT event_id, created_at, printed_copies FROM sessions WHERE printed_copies > 0",
        ) else {
            return PrintStatsSummary::default();
        };
        let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, u32>(2)?,
            ))
        }) else {
            return PrintStatsSummary::default();
        };

        let mut summary = PrintStatsSummary::default();
        for row in rows.flatten() {
            let (ev_id, created_at, copies) = row;
            if !allowed.contains(ev_id.as_str()) {
                continue;
            }
            summary.total_prints_all = summary.total_prints_all.saturating_add(copies);
            if let Ok(dt) = DateTime::parse_from_rfc3339(&created_at) {
                if dt.with_timezone(&Local).date_naive() == today_local {
                    summary.total_prints_today = summary.total_prints_today.saturating_add(copies);
                }
            }
        }
        summary
    }

    pub fn global_print_stats_for_events(&self, event_ids: &[String]) -> PrintStatsSummary {
        self.global_print_stats_for_events_on_date(event_ids, Local::now().date_naive())
    }

    #[allow(dead_code)]
    pub fn global_print_stats(&self) -> PrintStatsSummary {
        self.global_print_stats_for_date(Local::now().date_naive())
    }

    pub fn list_by_event(&self, event_id: &str) -> anyhow::Result<Vec<PhotoSession>> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| anyhow::anyhow!("Mutex poison error: {}", e))?;
        let sql = format!(
            "SELECT {} FROM sessions WHERE event_id = ?1 ORDER BY created_at DESC",
            SESSION_SELECT_COLS
        );
        let mut stmt = conn.prepare(&sql)?;

        let iter = stmt.query_map(params![event_id], row_to_session)?;

        let mut results = Vec::new();
        for s in iter {
            results.push(s?);
        }
        Ok(results)
    }

    #[allow(dead_code)]
    pub fn list_pending_uploads(&self) -> anyhow::Result<Vec<PhotoSession>> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| anyhow::anyhow!("Mutex poison error: {}", e))?;
        let sql = format!(
            "SELECT {} FROM sessions WHERE upload_status = 'PENDING'",
            SESSION_SELECT_COLS
        );
        let mut stmt = conn.prepare(&sql)?;

        let session_iter = stmt.query_map([], row_to_session)?;

        let mut results = Vec::new();
        for s in session_iter {
            results.push(s?);
        }
        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn make_session(id: &str, created_at: &str, event_id: &str, printed_copies: u32) -> PhotoSession {
        PhotoSession {
            id: id.to_string(),
            created_at: created_at.to_string(),
            template_id: "tmpl-1".to_string(),
            composite_path: format!("output/{}.jpg", id),
            share_url: format!("http://localhost/{}", id),
            upload_status: "PENDING".to_string(),
            printed_copies,
            event_id: event_id.to_string(),
            customer_name: "Amirul".to_string(),
            customer_phone: "0123456789".to_string(),
            template_name: "Wedding Frame".to_string(),
            template_paper: "2R".to_string(),
        }
    }

    #[test]
    fn test_session_customer_and_template_snapshot_roundtrip() {
        let conn = Connection::open_in_memory().unwrap();
        // Simulate legacy table before additive columns
        conn.execute(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                created_at TEXT NOT NULL,
                template_id TEXT NOT NULL,
                composite_path TEXT NOT NULL,
                share_url TEXT NOT NULL,
                upload_status TEXT NOT NULL,
                printed_copies INTEGER NOT NULL DEFAULT 0,
                event_id TEXT NOT NULL DEFAULT ''
            )",
            [],
        )
        .unwrap();
        let model = SessionModel {
            conn: Arc::new(Mutex::new(conn)),
        };
        model.init_db().unwrap();

        let s = make_session("cust-1", "2026-12-06T12:00:00Z", "ev-1", 2);
        model.create_session(&s).unwrap();
        let fetched = model.get_session("cust-1").unwrap().unwrap();
        assert_eq!(fetched.customer_name, "Amirul");
        assert_eq!(fetched.customer_phone, "0123456789");
        assert_eq!(fetched.template_name, "Wedding Frame");
        assert_eq!(fetched.template_paper, "2R");
    }

    #[test]
    fn test_count_event_stats_and_global_print_stats() {
        let conn = Connection::open_in_memory().unwrap();
        let model = SessionModel {
            conn: Arc::new(Mutex::new(conn)),
        };
        model.init_db().unwrap();

        let today_local = Local.with_ymd_and_hms(2026, 12, 6, 14, 30, 0).unwrap();
        let yesterday_local = Local.with_ymd_and_hms(2026, 12, 5, 22, 0, 0).unwrap();

        model
            .create_session(&make_session("s1", &today_local.to_rfc3339(), "ev-a", 2))
            .unwrap();
        model
            .create_session(&make_session("s2", &today_local.to_rfc3339(), "ev-a", 0))
            .unwrap();
        model
            .create_session(&make_session("s3", &yesterday_local.to_rfc3339(), "ev-a", 3))
            .unwrap();
        model
            .create_session(&make_session("s4", &today_local.to_rfc3339(), "ev-b", 1))
            .unwrap();

        assert_eq!(model.count_event_stats("ev-a"), (3, 5));
        assert_eq!(model.count_event_stats("ev-b"), (1, 1));
        assert_eq!(model.count_event_stats("missing"), (0, 0));

        let stats = model.global_print_stats_for_date(today_local.date_naive());
        assert_eq!(
            stats,
            PrintStatsSummary {
                total_prints_all: 6,
                total_prints_today: 3,
            }
        );

        model.add_printed_copies("s2", 4).unwrap();
        model.add_printed_copies_by_composite("output/s4.jpg", 3).unwrap();
        assert_eq!(model.count_event_stats("ev-a"), (3, 9));
        assert_eq!(model.count_event_stats("ev-b"), (1, 4));
    }

    #[test]
    fn test_delete_by_event_and_global_stats_ignore_orphaned_events() {
        let conn = Connection::open_in_memory().unwrap();
        let model = SessionModel {
            conn: Arc::new(Mutex::new(conn)),
        };
        model.init_db().unwrap();

        let today_local = Local.with_ymd_and_hms(2026, 12, 13, 18, 0, 0).unwrap();
        let yesterday_local = Local.with_ymd_and_hms(2026, 12, 12, 18, 0, 0).unwrap();

        model
            .create_session(&make_session("s1", &today_local.to_rfc3339(), "ev-live", 1))
            .unwrap();
        model
            .create_session(&make_session("s2", &today_local.to_rfc3339(), "ev-orphan", 3))
            .unwrap();
        model
            .create_session(&make_session(
                "s3",
                &yesterday_local.to_rfc3339(),
                "ev-orphan",
                24,
            ))
            .unwrap();

        // Only count sessions belonging to currently existing events
        let live_ids = vec!["ev-live".to_string()];
        let filtered = model.global_print_stats_for_events_on_date(&live_ids, today_local.date_naive());
        assert_eq!(
            filtered,
            PrintStatsSummary {
                total_prints_all: 1,
                total_prints_today: 1,
            }
        );

        // Empty live event list yields zeroes
        assert_eq!(
            model.global_print_stats_for_events_on_date(&[], today_local.date_naive()),
            PrintStatsSummary::default()
        );

        // Deleting an event removes all its session rows immediately
        let deleted = model.delete_by_event("ev-orphan").unwrap();
        assert_eq!(deleted, 2);
        assert_eq!(model.count_event_stats("ev-orphan"), (0, 0));
        assert_eq!(model.count_event_stats("ev-live"), (1, 1));
    }
}
