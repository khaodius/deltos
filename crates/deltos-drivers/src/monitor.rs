//! What the monitor panel asks a server: its sessions, the sessions waiting on a lock and
//! who holds it, and the statements running longer than a threshold, plus the statements
//! that stop one.
//!
//! Every view is one ordinary statement, run through [`deltos_data::Connection::execute`]
//! like any query, so a read-only connection and an SSH tunnel apply as they do
//! everywhere else. The first column of every view is the server's id of the session or
//! operation that [`stop_statement`] acts on: in the lock view that is the session
//! holding the lock, since stopping it is what frees the others. Each view returns at
//! most [`ROW_LIMIT`] rows.

use deltos_data::{DriverKind, Value};

/// The most rows a view returns.
pub const ROW_LIMIT: u32 = 500;

/// The comment the MongoDB views carry, so they can leave themselves out.
const MONGO_TAG: &str = "deltos-monitor";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum View {
    /// Every client session, the busy ones first.
    Sessions,
    /// Sessions waiting on a lock, with the session holding it.
    Locks,
    /// Statements running for at least the threshold, the longest first.
    Slow,
}

impl View {
    pub const ALL: [View; 3] = [View::Sessions, View::Locks, View::Slow];

    pub fn label(self) -> &'static str {
        match self {
            View::Sessions => "Sessions",
            View::Locks => "Lock waits",
            View::Slow => "Long running",
        }
    }
}

/// How much to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stop {
    /// The statement the session is running; the session stays connected.
    Statement,
    /// The whole session, closing its connection and rolling back its transaction.
    Session,
}

/// Whether the monitor works with `kind`.
pub fn supports(kind: DriverKind) -> bool {
    matches!(
        kind,
        DriverKind::Postgres | DriverKind::Mysql | DriverKind::Mongodb
    )
}

/// Whether `kind` can stop `stop`. MongoDB stops operations, not sessions.
pub fn can_stop(kind: DriverKind, stop: Stop) -> bool {
    match kind {
        DriverKind::Postgres | DriverKind::Mysql => true,
        DriverKind::Mongodb => stop == Stop::Statement,
        _ => false,
    }
}

/// The statement for `view` on a server of `kind`. `version` is the server version the
/// connection reports, which tells MariaDB from MySQL. `slow_after` is the threshold of
/// [`View::Slow`], in seconds.
pub fn statement(kind: DriverKind, version: &str, view: View, slow_after: u32) -> Option<String> {
    let limit = ROW_LIMIT;
    Some(match (kind, view) {
        (DriverKind::Postgres, View::Sessions) => format!(
            "SELECT pid, usename AS \"user\", datname AS \"database\", \
             application_name AS application, client_addr::text AS client, state, \
             CASE WHEN wait_event IS NULL THEN NULL \
             ELSE wait_event_type || ': ' || wait_event END AS waiting, \
             round(extract(epoch FROM now() - coalesce(state_change, backend_start))::numeric, 1) \
             AS seconds, left(query, 500) AS query \
             FROM pg_stat_activity \
             WHERE pid <> pg_backend_pid() AND backend_type = 'client backend' \
             ORDER BY (state = 'active') IS TRUE DESC, state_change NULLS LAST \
             LIMIT {limit}"
        ),
        (DriverKind::Postgres, View::Locks) => format!(
            "SELECT DISTINCT b.pid AS blocking_pid, w.pid AS waiting_pid, \
             w.usename AS \"user\", \
             w.datname AS \"database\", \
             round(extract(epoch FROM now() - w.query_start)::numeric, 1) AS waiting_s, \
             left(w.query, 300) AS query, left(b.query, 300) AS blocking_query \
             FROM pg_stat_activity w \
             CROSS JOIN LATERAL unnest(pg_blocking_pids(w.pid)) AS blocker(pid) \
             JOIN pg_stat_activity b ON b.pid = blocker.pid \
             WHERE w.wait_event_type = 'Lock' \
             ORDER BY waiting_s DESC NULLS LAST \
             LIMIT {limit}"
        ),
        (DriverKind::Postgres, View::Slow) => format!(
            "SELECT pid, usename AS \"user\", datname AS \"database\", \
             round(extract(epoch FROM now() - query_start)::numeric, 1) AS seconds, \
             CASE WHEN wait_event IS NULL THEN NULL \
             ELSE wait_event_type || ': ' || wait_event END AS waiting, \
             left(query, 500) AS query \
             FROM pg_stat_activity \
             WHERE state = 'active' AND pid <> pg_backend_pid() \
             AND backend_type = 'client backend' \
             AND query_start <= now() - make_interval(secs => {slow_after}) \
             ORDER BY query_start \
             LIMIT {limit}"
        ),
        (DriverKind::Mysql, View::Sessions) => format!(
            "SELECT ID AS id, USER AS user, HOST AS client, DB AS `database`, \
             COMMAND AS command, TIME AS seconds, STATE AS state, LEFT(INFO, 500) AS query \
             FROM information_schema.PROCESSLIST \
             WHERE ID <> CONNECTION_ID() AND COMMAND <> 'Daemon' \
             AND USER NOT IN ('system user', 'event_scheduler') \
             AND COMMAND NOT LIKE 'Binlog Dump%' \
             ORDER BY COMMAND = 'Sleep', TIME DESC \
             LIMIT {limit}"
        ),
        (DriverKind::Mysql, View::Locks) => {
            // MariaDB keeps the old InnoDB lock tables; MySQL 8 moved them to the
            // performance schema.
            let waits = if is_mariadb(version) {
                "information_schema.INNODB_LOCK_WAITS w \
                 JOIN information_schema.INNODB_TRX r ON r.trx_id = w.requesting_trx_id \
                 JOIN information_schema.INNODB_TRX b ON b.trx_id = w.blocking_trx_id"
            } else {
                "performance_schema.data_lock_waits w \
                 JOIN information_schema.INNODB_TRX r \
                 ON r.trx_id = w.REQUESTING_ENGINE_TRANSACTION_ID \
                 JOIN information_schema.INNODB_TRX b \
                 ON b.trx_id = w.BLOCKING_ENGINE_TRANSACTION_ID"
            };
            format!(
                "SELECT b.trx_mysql_thread_id AS blocking_id, \
                 r.trx_mysql_thread_id AS waiting_id, \
                 TIMESTAMPDIFF(SECOND, r.trx_wait_started, NOW()) AS waiting_s, \
                 LEFT(r.trx_query, 300) AS query, LEFT(b.trx_query, 300) AS blocking_query \
                 FROM {waits} \
                 ORDER BY waiting_s DESC \
                 LIMIT {limit}"
            )
        }
        (DriverKind::Mysql, View::Slow) => format!(
            "SELECT ID AS id, USER AS user, DB AS `database`, TIME AS seconds, \
             STATE AS state, LEFT(INFO, 500) AS query \
             FROM information_schema.PROCESSLIST \
             WHERE ID <> CONNECTION_ID() \
             AND COMMAND NOT IN ('Sleep', 'Daemon', 'Binlog Dump', 'Binlog Dump GTID') \
             AND USER NOT IN ('system user', 'event_scheduler') \
             AND TIME >= {slow_after} \
             ORDER BY TIME DESC \
             LIMIT {limit}"
        ),
        (DriverKind::Mongodb, view) => {
            let only = match view {
                View::Sessions => String::new(),
                View::Locks => "{$match: {waitingForLock: true}}, ".to_owned(),
                View::Slow => format!(
                    "{{$match: {{active: true, secs_running: {{$gte: {slow_after}}}}}}}, \
                     {{$sort: {{secs_running: -1}}}}, "
                ),
            };
            // `truncateOps` keeps each command small; the new root puts the operation id
            // first, as every view's first column is the id a stop acts on.
            format!(
                "db.adminCommand({{aggregate: 1, pipeline: [\
                 {{$currentOp: {{allUsers: true, idleConnections: false, truncateOps: true}}}}, \
                 {{$match: {{'command.comment': {{$ne: '{MONGO_TAG}'}}, \
                 type: {{$ne: 'idleSession'}}}}}}, \
                 {only}\
                 {{$replaceRoot: {{newRoot: {{opid: '$opid', secs_running: '$secs_running', \
                 op: '$op', ns: '$ns', client: '$client', appName: '$appName', \
                 active: '$active', waitingForLock: '$waitingForLock', desc: '$desc', \
                 command: '$command'}}}}}}, \
                 {{$limit: {limit}}}], \
                 cursor: {{}}, comment: '{MONGO_TAG}'}})"
            )
        }
        _ => return None,
    })
}

/// The statement that stops `stop` for the session or operation `id` (the first column
/// of a view's row), or `None` when `id` is not one, so nothing from a row is ever
/// pasted into a statement unchecked.
pub fn stop_statement(kind: DriverKind, id: &Value, stop: Stop) -> Option<String> {
    if !can_stop(kind, stop) {
        return None;
    }
    match kind {
        DriverKind::Postgres => {
            let pid = whole_number(id)?;
            Some(match stop {
                Stop::Statement => format!("SELECT pg_cancel_backend({pid})"),
                Stop::Session => format!("SELECT pg_terminate_backend({pid})"),
            })
        }
        DriverKind::Mysql => {
            let id = whole_number(id)?;
            Some(match stop {
                Stop::Statement => format!("KILL QUERY {id}"),
                Stop::Session => format!("KILL CONNECTION {id}"),
            })
        }
        DriverKind::Mongodb => {
            // A mongos names operations "shard:number".
            let op = match id {
                Value::Int(n) => n.to_string(),
                Value::Float(f) if f.fract() == 0.0 && f.abs() < 9.0e15 => format!("{f:.0}"),
                Value::Text(t) if is_shard_op(t) => format!("'{t}'"),
                _ => return None,
            };
            Some(format!("db.adminCommand({{killOp: 1, op: {op}}})"))
        }
        _ => None,
    }
}

/// The value of a whole, non-negative number column.
fn whole_number(v: &Value) -> Option<u64> {
    match v {
        Value::Int(n) => u64::try_from(*n).ok(),
        Value::Text(t) => t.trim().parse().ok(),
        _ => None,
    }
}

/// `shard-name:1234`, with nothing in it that could end a string.
fn is_shard_op(t: &str) -> bool {
    let Some((shard, number)) = t.rsplit_once(':') else {
        return false;
    };
    shard.chars().any(|c| c.is_ascii_alphabetic())
        && shard
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !number.is_empty()
        && number.chars().all(|c| c.is_ascii_digit())
}

fn is_mariadb(version: &str) -> bool {
    version.to_ascii_lowercase().contains("mariadb")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_supported_kind_has_every_view() {
        for kind in DriverKind::ALL {
            for view in View::ALL {
                assert_eq!(
                    statement(kind, "", view, 5).is_some(),
                    supports(kind),
                    "{kind:?} {view:?}"
                );
            }
        }
    }

    #[test]
    fn mariadb_reads_the_old_lock_tables() {
        let maria = statement(DriverKind::Mysql, "MariaDB 11.4.2", View::Locks, 5).unwrap();
        assert!(maria.contains("INNODB_LOCK_WAITS"));
        let mysql = statement(DriverKind::Mysql, "MySQL 8.4.0", View::Locks, 5).unwrap();
        assert!(mysql.contains("data_lock_waits"));
    }

    #[test]
    fn the_threshold_goes_in_the_slow_view() {
        for kind in [DriverKind::Postgres, DriverKind::Mysql, DriverKind::Mongodb] {
            let s = statement(kind, "", View::Slow, 37).unwrap();
            assert!(s.contains("37"), "{s}");
        }
    }

    #[test]
    fn the_mongodb_views_put_the_operation_id_first_and_truncate() {
        for view in View::ALL {
            let s = statement(DriverKind::Mongodb, "", view, 5).unwrap();
            assert!(s.contains("truncateOps: true"));
            assert!(s.contains("newRoot: {opid: '$opid'"), "{s}");
        }
    }

    #[cfg(feature = "mongodb")]
    #[test]
    fn the_mongodb_views_parse() {
        for view in View::ALL {
            let s = statement(DriverKind::Mongodb, "", view, 5).unwrap();
            crate::mongodb::shell::parse(&s).unwrap_or_else(|e| panic!("{view:?}: {e:?}"));
        }
        let kill = stop_statement(DriverKind::Mongodb, &Value::Int(42), Stop::Statement).unwrap();
        crate::mongodb::shell::parse(&kill).unwrap();
        let shard = Value::text("shard-a:42");
        let kill = stop_statement(DriverKind::Mongodb, &shard, Stop::Statement).unwrap();
        assert_eq!(kill, "db.adminCommand({killOp: 1, op: 'shard-a:42'})");
        crate::mongodb::shell::parse(&kill).unwrap();
    }

    #[test]
    fn stop_statements_take_only_ids() {
        let stop = |kind, id: Value, how| stop_statement(kind, &id, how);
        assert_eq!(
            stop(DriverKind::Postgres, Value::Int(812), Stop::Statement).as_deref(),
            Some("SELECT pg_cancel_backend(812)")
        );
        assert_eq!(
            stop(DriverKind::Postgres, Value::Int(812), Stop::Session).as_deref(),
            Some("SELECT pg_terminate_backend(812)")
        );
        assert_eq!(
            stop(DriverKind::Mysql, Value::text("77"), Stop::Statement).as_deref(),
            Some("KILL QUERY 77")
        );
        assert_eq!(
            stop(DriverKind::Mysql, Value::Int(77), Stop::Session).as_deref(),
            Some("KILL CONNECTION 77")
        );
        // Anything that is not an id is refused.
        assert_eq!(
            stop(DriverKind::Postgres, Value::Int(-1), Stop::Session),
            None
        );
        assert_eq!(
            stop(
                DriverKind::Mysql,
                Value::text("1; DROP TABLE t"),
                Stop::Session
            ),
            None
        );
        assert_eq!(
            stop(DriverKind::Mongodb, Value::text("a:1'})"), Stop::Statement),
            None
        );
        assert_eq!(
            stop(DriverKind::Mongodb, Value::Null, Stop::Statement),
            None
        );
        // A client address is not an operation.
        assert_eq!(
            stop(
                DriverKind::Mongodb,
                Value::text("127.0.0.1:53422"),
                Stop::Statement
            ),
            None
        );
        // MongoDB stops operations only, and SQLite has no sessions.
        assert_eq!(
            stop(DriverKind::Mongodb, Value::Int(1), Stop::Session),
            None
        );
        assert_eq!(
            stop(DriverKind::Sqlite, Value::Int(1), Stop::Statement),
            None
        );
    }
}
