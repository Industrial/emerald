//! Plan 139 (MySQL) — `Mysql.connect`/`.close`/`.execute_direct`/
//! `.prepare`/`.bind_string`/`.bind_int64`/`.bind_float64`/
//! `.bind_boolean`/`.bind_null`/`.execute`/`.query`/`.step`/
//! `.column_string`/`.column_int64`/`.column_float64`/`.column_boolean`/
//! `.column_is_null`, wrapping the `mysql` crate — a genuinely,
//! independently pure-Rust, natively synchronous implementation of the
//! MySQL wire protocol (see this plan's own history file's Decision
//! log): unlike plan 138's `postgres` (a thin blocking wrapper around
//! `tokio-postgres`'s async core), `mysql` never touches an async
//! runtime at all, so this module needs zero plan-94 async-to-sync
//! bridging machinery.
//!
//! This module mirrors `postgres.rs`'s calling-convention shape
//! deliberately, for uniformity across this batch's SQL drivers (137,
//! 138, 139). Every handle in this surface (connection, prepared
//! statement, result cursor) is a bare `i64` id in plan 93's own
//! `crate::handle` registry — never a `Type::Newtype`. Three distinct
//! type tags (`CONN_TAG`/`STMT_TAG`/`CURSOR_TAG`) share that one
//! registry, the same shape as `sqlite.rs`'s/`postgres.rs`'s own.
//!
//! `Mysql.prepare` allocates a statement handle holding only owned SQL
//! text and an empty, positionally indexed parameter buffer (`Vec<
//! MysqlValue>`), filled by `bind_*` — no live `mysql::Statement` is
//! ever cached. Only `mysql_execute`/`mysql_query` ever run the SQL
//! against the connection, binding the buffer through MySQL's native
//! `?` positional placeholders (distinct from Postgres's numbered
//! `$1`/`$2`) via `mysql::Params::Positional`, and for `mysql_query`,
//! eagerly draining every row into an owned `Vec<Vec<MysqlValue>>`
//! (`MysqlCursor`) before returning.
//!
//! `mysql_close` refuses to run (raising a real `NativeError`) while
//! any statement/cursor prepared against that connection is still
//! "live", identical `open_children`/`conn_child_inc`/`conn_child_dec`
//! accounting to `sqlite.rs`'s/`postgres.rs`'s own. Closing an
//! already-closed or unknown connection is a harmless no-op, matching
//! `handle_close`'s own convention.
//!
//! Type mapping (this plan's own history file's Decision log):
//! `TINYINT`/`SMALLINT`/`MEDIUMINT`/`INT`/`BIGINT` (signed and
//! `UNSIGNED`) widen to `Int64`, with a real `NativeError` (never
//! silent wraparound) when an `UNSIGNED BIGINT` value exceeds
//! `i64::MAX`; `TINYINT(1)` columns specifically map to `Boolean` —
//! detected via the real column metadata (`mysql`'s own `Column::
//! column_type`/`column_length`, checking for `MYSQL_TYPE_TINY` with a
//! display width of exactly `1`), any other `TINYINT` width stays
//! `Int64`; `FLOAT`/`DOUBLE`/`DECIMAL` narrow to `Float64` (`DECIMAL`
//! arrives over the wire as `Value::Bytes` — ASCII decimal text — and
//! is parsed as `Float64` on demand by the same generic `Text`-to-
//! `Float64` coercion `column_float64` already needs for every other
//! driver in this batch, so no separate decimal-specific code path
//! exists); `CHAR`/`VARCHAR`/`TEXT` family/`ENUM`/`SET`/`JSON`/date-
//! time types all stringify to `String` (`SET`'s multi-label value
//! returned exactly as MySQL's own comma-joined text form — `mysql`
//! itself already surfaces it that way over the wire, so no parsing
//! into a collection ever happens); `BLOB`/`BINARY`/`VARBINARY`
//! family raise a `NativeError` naming the type, matching plans 137/
//! 138 exactly. `BINARY`/`VARBINARY` share their wire type codes with
//! `CHAR`/`VARCHAR` (and `BLOB` with `TEXT`), so telling them apart
//! needs the column's real character set, not just its type code:
//! MySQL always reports charset id 63 ("binary") for the binary-family
//! columns and a real text charset (e.g. `utf8mb4`) for `CHAR`/
//! `VARCHAR`/`TEXT` — checked directly against `Column::
//! character_set()`.
//!
//! `DATE`/`DATETIME`/`TIMESTAMP`/`TIME` arrive over `mysql`'s own
//! binary protocol as structured `Value::Date`/`Value::Time` variants
//! (raw `(year, month, day, hour, minute, second, micros)`/`(is_neg,
//! days, hours, minutes, seconds, micros)` tuples, not text) —
//! formatted here into the equivalent `YYYY-MM-DD[ HH:MM:SS[.ffffff]]`/
//! `[-]HH:MM:SS[.ffffff]` text `sqlite.rs`'s/`postgres.rs`'s own
//! `chrono`-backed `to_string()` calls produce, so every SQL driver in
//! this batch presents a date/time column the same way.
//!
//! Parameterized queries are the only path that carries a caller value
//! into SQL text — `execute_direct` exists only for parameter-free DDL
//! (run via `Queryable::query_drop`), matching `sqlite.rs`/
//! `postgres.rs` exactly.
//!
//! Error handling: every `mysql::Error` and every closed/unknown-
//! handle use raises a real, catchable `NativeError` via `crate::
//! raise_native_error` — no function in this surface returns `Result`,
//! matching `sqlite.rs`'s/`postgres.rs`'s own posture exactly.
//!
//! TLS is out of scope for v1 (this plan's own Decision log,
//! identical to plan 138's) — `Mysql.connect` only reaches a server
//! accepting plaintext connections.

use crate::handle::{handle_alloc, handle_close, handle_get_mut};
use mysql::consts::ColumnType;
use mysql::prelude::Queryable;
use std::os::raw::c_char;

const CONN_TAG: &str = "MysqlConnection";
const STMT_TAG: &str = "MysqlStatement";
const CURSOR_TAG: &str = "MysqlCursor";

// MySQL's own wire-protocol charset id for "binary" — every
// `BINARY`/`VARBINARY`/`BLOB` column (as opposed to `CHAR`/`VARCHAR`/
// `TEXT`, which share the same underlying `ColumnType` codes) reports
// this exact charset id, per this module's own doc comment.
const MYSQL_BINARY_CHARSET_ID: u16 = 63;

/// One value of one bound parameter, or one column of one buffered
/// result row — an owned, `'static` enum, the same plain owned-data
/// shape `postgres.rs`'s own `PgValue` uses (identical variant set:
/// this plan's own API surface binds/reads exactly the same four
/// scalar kinds Postgres's does).
#[derive(Debug, Clone)]
enum MysqlValue {
  Null,
  Integer(i64),
  Real(f64),
  Text(String),
  Boolean(bool),
}

fn mysql_value_type_name(v: &MysqlValue) -> &'static str {
  match v {
    MysqlValue::Null => "NULL",
    MysqlValue::Integer(_) => "INTEGER",
    MysqlValue::Real(_) => "REAL",
    MysqlValue::Text(_) => "TEXT",
    MysqlValue::Boolean(_) => "BOOLEAN",
  }
}

// Converts one owned, bound `MysqlValue` into the real `mysql::Value`
// `Params::Positional` expects on the wire.
fn mysql_wire_value(v: &MysqlValue) -> mysql::Value {
  match v {
    MysqlValue::Null => mysql::Value::NULL,
    MysqlValue::Integer(i) => mysql::Value::Int(*i),
    MysqlValue::Real(f) => mysql::Value::Double(*f),
    MysqlValue::Text(s) => mysql::Value::Bytes(s.clone().into_bytes()),
    MysqlValue::Boolean(b) => mysql::Value::Int(i64::from(*b)),
  }
}

// `TINYINT(1)` is MySQL's own long-standing `Boolean` convention — the
// type itself is a numeric `TINYINT`, so telling a real boolean column
// apart from an ordinary one-byte integer column needs the column's
// own display-width metadata, not just its type code. See this
// module's own doc comment.
fn is_tinyint1(column: &mysql::Column) -> bool {
  column.column_type() == ColumnType::MYSQL_TYPE_TINY && column.column_length() == 1
}

fn format_mysql_date(
  year: u16,
  month: u8,
  day: u8,
  hour: u8,
  minute: u8,
  second: u8,
  micro: u32,
) -> String {
  if hour == 0 && minute == 0 && second == 0 && micro == 0 {
    format!("{year:04}-{month:02}-{day:02}")
  } else if micro == 0 {
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
  } else {
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{micro:06}")
  }
}

fn format_mysql_time(
  is_negative: bool,
  days: u32,
  hours: u8,
  minutes: u8,
  seconds: u8,
  micro: u32,
) -> String {
  let sign = if is_negative { "-" } else { "" };
  let total_hours = u64::from(days) * 24 + u64::from(hours);
  if micro == 0 {
    format!("{sign}{total_hours:02}:{minutes:02}:{seconds:02}")
  } else {
    format!("{sign}{total_hours:02}:{minutes:02}:{seconds:02}.{micro:06}")
  }
}

// Decodes one already-fetched `mysql::Value` into an owned
// `MysqlValue`, dispatching on both the raw wire value and (where the
// value's own shape is ambiguous — an integer that might be a
// `Boolean`, `Bytes` that might be a text or a binary column) the
// column's own real metadata. See this module's own doc comment for
// the full type-mapping table.
fn mysql_value_from_wire(
  raw: &mysql::Value,
  column: &mysql::Column,
  idx: usize,
) -> Result<MysqlValue, String> {
  match raw {
    mysql::Value::NULL => Ok(MysqlValue::Null),
    mysql::Value::Int(i) => {
      if is_tinyint1(column) {
        Ok(MysqlValue::Boolean(*i != 0))
      } else {
        Ok(MysqlValue::Integer(*i))
      }
    }
    mysql::Value::UInt(u) => {
      if is_tinyint1(column) {
        Ok(MysqlValue::Boolean(*u != 0))
      } else if *u > i64::MAX as u64 {
        Err(format!(
          "Mysql: column {idx} holds an unsigned BIGINT value ({u}) that overflows Int64::MAX ({}) — see mysql.rs's own module doc",
          i64::MAX
        ))
      } else {
        Ok(MysqlValue::Integer(*u as i64))
      }
    }
    mysql::Value::Float(f) => Ok(MysqlValue::Real(f64::from(*f))),
    mysql::Value::Double(f) => Ok(MysqlValue::Real(*f)),
    mysql::Value::Bytes(bytes) => {
      let ty = column.column_type();
      if matches!(
        ty,
        ColumnType::MYSQL_TYPE_GEOMETRY
          | ColumnType::MYSQL_TYPE_BIT
          | ColumnType::MYSQL_TYPE_VECTOR
      ) {
        return Err(format!(
          "Mysql: column {idx} has unsupported type `{ty:?}` (see mysql.rs's own module doc)"
        ));
      }
      let is_binary_family = matches!(
        ty,
        ColumnType::MYSQL_TYPE_STRING
          | ColumnType::MYSQL_TYPE_VAR_STRING
          | ColumnType::MYSQL_TYPE_VARCHAR
          | ColumnType::MYSQL_TYPE_BLOB
          | ColumnType::MYSQL_TYPE_TINY_BLOB
          | ColumnType::MYSQL_TYPE_MEDIUM_BLOB
          | ColumnType::MYSQL_TYPE_LONG_BLOB
      ) && column.character_set() == MYSQL_BINARY_CHARSET_ID;
      if is_binary_family {
        Err(format!(
          "Mysql: column {idx} has unsupported binary type `{ty:?}` (BLOB/BINARY/VARBINARY are not supported — no Bytes/Blob column type exists, see mysql.rs's own module doc)"
        ))
      } else {
        Ok(MysqlValue::Text(
          String::from_utf8_lossy(bytes).into_owned(),
        ))
      }
    }
    mysql::Value::Date(year, month, day, hour, minute, second, micro) => Ok(MysqlValue::Text(
      format_mysql_date(*year, *month, *day, *hour, *minute, *second, *micro),
    )),
    mysql::Value::Time(is_negative, days, hours, minutes, seconds, micro) => Ok(MysqlValue::Text(
      format_mysql_time(*is_negative, *days, *hours, *minutes, *seconds, *micro),
    )),
  }
}

/// A real, live `mysql::Conn` plus `open_children`, the live-
/// statement/cursor reference count `mysql_close` checks — see this
/// module's own doc comment.
struct MysqlConnection {
  conn: mysql::Conn,
  open_children: i64,
}

/// Owned SQL text plus an owned, positionally indexed parameter
/// buffer — no live `mysql::Statement` (this module's own doc
/// comment). `active` tracks whether this statement still counts
/// toward its own connection's `open_children`: true from `prepare`
/// until the first `execute`/`query` call.
struct MysqlStatement {
  conn_id: i64,
  sql: String,
  params: Vec<MysqlValue>,
  active: bool,
}

/// Every row of a `SELECT`, eagerly drained at `query` time (this
/// module's own doc comment). `pos` starts at `-1` (before the first
/// row); `step` advances it. `active` tracks whether this cursor still
/// counts toward its own connection's `open_children`: true until
/// `step` walks past the last row.
struct MysqlCursor {
  conn_id: i64,
  rows: Vec<Vec<MysqlValue>>,
  pos: i64,
  active: bool,
}

unsafe fn read_str<'a>(s: *const c_char) -> Result<&'a str, String> {
  if s.is_null() {
    return Err("null string pointer".to_string());
  }
  std::ffi::CStr::from_ptr(s)
    .to_str()
    .map_err(|_| "input is not valid UTF-8".to_string())
}

fn conn_child_inc(conn_id: i64) -> Result<(), String> {
  handle_get_mut::<MysqlConnection, ()>(conn_id, CONN_TAG, |c| {
    c.open_children += 1;
  })
}

fn conn_child_dec(conn_id: i64) -> Result<(), String> {
  handle_get_mut::<MysqlConnection, ()>(conn_id, CONN_TAG, |c| {
    c.open_children -= 1;
  })
}

/// `Mysql.connect(url: String): Int64` — `url` is a
/// `mysql://user:pass@host:port/db`-shaped connection string, parsed
/// by `mysql`'s own `Opts`.
///
/// # Safety
/// `url`, if non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn mysql_connect(url: *const c_char) -> i64 {
  let url = match read_str(url) {
    Ok(u) => u,
    Err(e) => crate::raise_native_error(&e),
  };
  match mysql::Conn::new(url) {
    Ok(conn) => handle_alloc(
      Box::new(MysqlConnection {
        conn,
        open_children: 0,
      }),
      CONN_TAG,
    ),
    Err(e) => crate::raise_native_error(&format!("Mysql.connect: {e}")),
  }
}

/// `Mysql.close(conn: Int64): Void` — refuses to run (raising a real
/// `NativeError`) while any statement/cursor prepared against `conn`
/// is still live; an already-closed or unknown `conn` is a harmless
/// no-op, matching `handle_close`'s own convention — see this
/// module's own doc comment.
pub fn mysql_close(conn: i64) {
  let open = handle_get_mut::<MysqlConnection, i64>(conn, CONN_TAG, |c| c.open_children);
  match open {
    Ok(n) if n > 0 => unsafe {
      crate::raise_native_error(&format!(
        "Mysql.close: connection {conn} still has {n} open statement/cursor handle(s)"
      ))
    },
    _ => {
      handle_close(conn);
    }
  }
}

/// `Mysql.execute_direct(conn: Int64, sql: String): Void` —
/// parameter-free DDL only (`CREATE TABLE`/`CREATE INDEX`), matching
/// `sqlite.rs`'s/`postgres.rs`'s own `execute_direct` exactly, run via
/// `Queryable::query_drop` (MySQL's own text protocol).
///
/// # Safety
/// `conn` must be a live `Mysql` connection handle; `sql`, if
/// non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn mysql_execute_direct(conn: i64, sql: *const c_char) {
  let sql = match read_str(sql) {
    Ok(s) => s,
    Err(e) => crate::raise_native_error(&e),
  };
  match handle_get_mut::<MysqlConnection, mysql::Result<()>>(conn, CONN_TAG, |c| {
    c.conn.query_drop(sql)
  }) {
    Ok(Ok(())) => {}
    Ok(Err(e)) => crate::raise_native_error(&format!("Mysql.execute_direct: {e}")),
    Err(e) => crate::raise_native_error(&e),
  }
}

/// `Mysql.prepare(conn: Int64, sql: String): Int64` — allocates a
/// statement handle holding only owned SQL text and an empty parameter
/// buffer; no live `mysql::Statement` yet (this module's own doc
/// comment) — `conn`'s own liveness is still checked (via
/// `conn_child_inc`), but no server round-trip happens here.
///
/// # Safety
/// `conn` must be a live `Mysql` connection handle; `sql`, if
/// non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn mysql_prepare(conn: i64, sql: *const c_char) -> i64 {
  let sql = match read_str(sql) {
    Ok(s) => s.to_string(),
    Err(e) => crate::raise_native_error(&e),
  };
  if let Err(e) = conn_child_inc(conn) {
    crate::raise_native_error(&e);
  }
  handle_alloc(
    Box::new(MysqlStatement {
      conn_id: conn,
      sql,
      params: Vec::new(),
      active: true,
    }),
    STMT_TAG,
  )
}

fn bind_at(stmt: i64, index: i64, value: MysqlValue) -> Result<(), String> {
  if index < 1 {
    return Err(format!(
      "Mysql.bind_*: parameter index must be >= 1, got {index}"
    ));
  }
  handle_get_mut::<MysqlStatement, ()>(stmt, STMT_TAG, |s| {
    let idx = (index - 1) as usize;
    if s.params.len() <= idx {
      s.params.resize_with(idx + 1, || MysqlValue::Null);
    }
    s.params[idx] = value;
  })
}

/// `Mysql.bind_string(stmt: Int64, index: Int64, value: String): Void`.
///
/// # Safety
/// `stmt` must be a live `Mysql` statement handle; `value`, if
/// non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn mysql_bind_string(stmt: i64, index: i64, value: *const c_char) {
  let value = match read_str(value) {
    Ok(v) => v.to_string(),
    Err(e) => crate::raise_native_error(&e),
  };
  if let Err(e) = bind_at(stmt, index, MysqlValue::Text(value)) {
    crate::raise_native_error(&e);
  }
}

/// `Mysql.bind_int64(stmt: Int64, index: Int64, value: Int64): Void`.
pub fn mysql_bind_int64(stmt: i64, index: i64, value: i64) {
  if let Err(e) = bind_at(stmt, index, MysqlValue::Integer(value)) {
    unsafe { crate::raise_native_error(&e) };
  }
}

/// `Mysql.bind_float64(stmt: Int64, index: Int64, value: Float64): Void`.
pub fn mysql_bind_float64(stmt: i64, index: i64, value: f64) {
  if let Err(e) = bind_at(stmt, index, MysqlValue::Real(value)) {
    unsafe { crate::raise_native_error(&e) };
  }
}

/// `Mysql.bind_boolean(stmt: Int64, index: Int64, value: Boolean): Void` —
/// `value` crosses the FFI boundary as a plain `i64` (0/1), widened
/// from a real `i1` by `emerald-codegen`'s own call site, matching
/// `Postgres.bind_boolean`'s own convention exactly.
pub fn mysql_bind_boolean(stmt: i64, index: i64, value: i64) {
  if let Err(e) = bind_at(stmt, index, MysqlValue::Boolean(value != 0)) {
    unsafe { crate::raise_native_error(&e) };
  }
}

/// `Mysql.bind_null(stmt: Int64, index: Int64): Void`.
pub fn mysql_bind_null(stmt: i64, index: i64) {
  if let Err(e) = bind_at(stmt, index, MysqlValue::Null) {
    unsafe { crate::raise_native_error(&e) };
  }
}

// Reads (conn_id, sql, params) out of a statement handle and, if this
// is the statement's first execute/query, marks it inactive and
// decrements its connection's open_children — shared by
// mysql_execute/mysql_query, both of which run a real `mysql::Conn`
// call immediately after calling this. Matches `sqlite.rs`'s/
// `postgres.rs`'s own `take_statement_for_run` exactly.
fn take_statement_for_run(stmt: i64) -> Result<(i64, String, Vec<MysqlValue>), String> {
  let (conn_id, sql, params, was_active) =
    handle_get_mut::<MysqlStatement, (i64, String, Vec<MysqlValue>, bool)>(stmt, STMT_TAG, |s| {
      let was_active = s.active;
      s.active = false;
      (s.conn_id, s.sql.clone(), s.params.clone(), was_active)
    })?;
  if was_active {
    conn_child_dec(conn_id)?;
  }
  Ok((conn_id, sql, params))
}

/// `Mysql.execute(stmt: Int64): Int64` — INSERT/UPDATE/DELETE,
/// returns the real affected-row count (`Conn::affected_rows`).
pub fn mysql_execute(stmt: i64) -> i64 {
  let (conn_id, sql, params) = match take_statement_for_run(stmt) {
    Ok(v) => v,
    Err(e) => unsafe { crate::raise_native_error(&e) },
  };
  let values: Vec<mysql::Value> = params.iter().map(mysql_wire_value).collect();
  let result = handle_get_mut::<MysqlConnection, mysql::Result<u64>>(conn_id, CONN_TAG, |c| {
    c.conn
      .exec_drop(sql.as_str(), mysql::Params::Positional(values))?;
    Ok(c.conn.affected_rows())
  });
  match result {
    Ok(Ok(n)) => n as i64,
    Ok(Err(e)) => unsafe { crate::raise_native_error(&format!("Mysql.execute: {e}")) },
    Err(e) => unsafe { crate::raise_native_error(&e) },
  }
}

/// `Mysql.query(stmt: Int64): Int64` — SELECT, returns a new
/// result-cursor handle with every row already eagerly buffered (this
/// module's own doc comment).
pub fn mysql_query(stmt: i64) -> i64 {
  let (conn_id, sql, params) = match take_statement_for_run(stmt) {
    Ok(v) => v,
    Err(e) => unsafe { crate::raise_native_error(&e) },
  };
  let values: Vec<mysql::Value> = params.iter().map(mysql_wire_value).collect();
  let result = handle_get_mut::<MysqlConnection, Result<Vec<Vec<MysqlValue>>, String>>(
    conn_id,
    CONN_TAG,
    |c| {
      let rows: Vec<mysql::Row> = c
        .conn
        .exec(sql.as_str(), mysql::Params::Positional(values))
        .map_err(|e| format!("Mysql.query: {e}"))?;
      let mut rows_out = Vec::with_capacity(rows.len());
      for row in &rows {
        let columns = row.columns();
        let mut cols = Vec::with_capacity(row.len());
        for i in 0..row.len() {
          let raw = row.as_ref(i).cloned().unwrap_or(mysql::Value::NULL);
          cols.push(mysql_value_from_wire(&raw, &columns[i], i)?);
        }
        rows_out.push(cols);
      }
      Ok(rows_out)
    },
  );
  let rows = match result {
    Ok(Ok(rows)) => rows,
    Ok(Err(e)) => unsafe { crate::raise_native_error(&e) },
    Err(e) => unsafe { crate::raise_native_error(&e) },
  };
  if let Err(e) = conn_child_inc(conn_id) {
    unsafe { crate::raise_native_error(&e) };
  }
  handle_alloc(
    Box::new(MysqlCursor {
      conn_id,
      rows,
      pos: -1,
      active: true,
    }),
    CURSOR_TAG,
  )
}

/// `Mysql.step(cursor: Int64): Boolean` — advances to the next
/// buffered row, returning whether one exists; crosses the FFI
/// boundary as a plain `i64` (0/1), narrowed to a real `i1` by
/// `emerald-codegen`'s own call site, matching `Sqlite.step`'s/
/// `Postgres.step`'s own convention exactly.
pub fn mysql_step(cursor: i64) -> i64 {
  let result = handle_get_mut::<MysqlCursor, (bool, i64, bool)>(cursor, CURSOR_TAG, |c| {
    c.pos += 1;
    let has_row = (c.pos as usize) < c.rows.len();
    let just_exhausted = !has_row && c.active;
    if just_exhausted {
      c.active = false;
    }
    (has_row, c.conn_id, just_exhausted)
  });
  let (has_row, conn_id, just_exhausted) = match result {
    Ok(v) => v,
    Err(e) => unsafe { crate::raise_native_error(&e) },
  };
  if just_exhausted {
    if let Err(e) = conn_child_dec(conn_id) {
      unsafe { crate::raise_native_error(&e) };
    }
  }
  if has_row {
    1
  } else {
    0
  }
}

fn column_at(cursor: i64, col: i64) -> Result<MysqlValue, String> {
  handle_get_mut::<MysqlCursor, Result<MysqlValue, String>>(cursor, CURSOR_TAG, |c| {
    if c.pos < 0 || (c.pos as usize) >= c.rows.len() {
      return Err(format!(
        "Mysql: cursor {cursor} has no current row (call .step first)"
      ));
    }
    let row = &c.rows[c.pos as usize];
    let idx = col as usize;
    row.get(idx).cloned().ok_or_else(|| {
      format!(
        "Mysql: column index {col} out of range ({} columns)",
        row.len()
      )
    })
  })?
}

/// `Mysql.column_string(cursor: Int64, col: Int64): String`.
///
/// # Safety
/// `cursor` must be a live `Mysql` cursor handle, currently positioned
/// on a real row (a prior `.step` returned `true`).
pub unsafe fn mysql_column_string(cursor: i64, col: i64) -> *const c_char {
  let value = match column_at(cursor, col) {
    Ok(v) => v,
    Err(e) => crate::raise_native_error(&e),
  };
  let s = match value {
    MysqlValue::Text(s) => s,
    MysqlValue::Integer(i) => i.to_string(),
    MysqlValue::Real(f) => f.to_string(),
    MysqlValue::Boolean(b) => b.to_string(),
    MysqlValue::Null => {
      crate::raise_native_error(&format!("Mysql.column_string: column {col} is NULL"))
    }
  };
  crate::alloc_and_copy_str(&s)
}

/// `Mysql.column_int64(cursor: Int64, col: Int64): Int64`.
pub fn mysql_column_int64(cursor: i64, col: i64) -> i64 {
  let value = match column_at(cursor, col) {
    Ok(v) => v,
    Err(e) => unsafe { crate::raise_native_error(&e) },
  };
  match value {
    MysqlValue::Integer(i) => i,
    MysqlValue::Real(f) => f as i64,
    MysqlValue::Boolean(b) => i64::from(b),
    MysqlValue::Text(s) => match s.parse::<i64>() {
      Ok(i) => i,
      Err(_) => unsafe {
        crate::raise_native_error(&format!(
          "Mysql.column_int64: column {col} holds non-numeric text ({s:?})"
        ))
      },
    },
    other => unsafe {
      crate::raise_native_error(&format!(
        "Mysql.column_int64: column {col} is {}, cannot coerce to Int64",
        mysql_value_type_name(&other)
      ))
    },
  }
}

/// `Mysql.column_float64(cursor: Int64, col: Int64): Float64`.
pub fn mysql_column_float64(cursor: i64, col: i64) -> f64 {
  let value = match column_at(cursor, col) {
    Ok(v) => v,
    Err(e) => unsafe { crate::raise_native_error(&e) },
  };
  match value {
    MysqlValue::Real(f) => f,
    MysqlValue::Integer(i) => i as f64,
    MysqlValue::Text(s) => match s.parse::<f64>() {
      Ok(f) => f,
      Err(_) => unsafe {
        crate::raise_native_error(&format!(
          "Mysql.column_float64: column {col} holds non-numeric text ({s:?})"
        ))
      },
    },
    other => unsafe {
      crate::raise_native_error(&format!(
        "Mysql.column_float64: column {col} is {}, cannot coerce to Float64",
        mysql_value_type_name(&other)
      ))
    },
  }
}

/// `Mysql.column_boolean(cursor: Int64, col: Int64): Boolean` —
/// crosses the FFI boundary as a plain `i64` (0/1), narrowed to a real
/// `i1` by `emerald-codegen`'s own call site, matching
/// `Postgres.column_boolean`'s own convention exactly.
pub fn mysql_column_boolean(cursor: i64, col: i64) -> i64 {
  let value = match column_at(cursor, col) {
    Ok(v) => v,
    Err(e) => unsafe { crate::raise_native_error(&e) },
  };
  let b = match value {
    MysqlValue::Boolean(b) => b,
    MysqlValue::Integer(i) => i != 0,
    other => unsafe {
      crate::raise_native_error(&format!(
        "Mysql.column_boolean: column {col} is {}, cannot coerce to Boolean",
        mysql_value_type_name(&other)
      ))
    },
  };
  if b {
    1
  } else {
    0
  }
}

/// `Mysql.column_is_null(cursor: Int64, col: Int64): Boolean` —
/// crosses the FFI boundary as a plain `i64` (0/1), narrowed to a real
/// `i1` by `emerald-codegen`'s own call site, matching
/// `Postgres.column_is_null`'s own convention exactly.
pub fn mysql_column_is_null(cursor: i64, col: i64) -> i64 {
  let value = match column_at(cursor, col) {
    Ok(v) => v,
    Err(e) => unsafe { crate::raise_native_error(&e) },
  };
  if matches!(value, MysqlValue::Null) {
    1
  } else {
    0
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::ffi::CString;
  // Reached through `testcontainers_modules::testcontainers::*`, not a
  // separate direct `testcontainers` dependency — see this crate's own
  // `Cargo.toml` `testcontainers-modules` row for why (two different
  // major-version copies of `testcontainers` in the dependency graph
  // otherwise fail to typecheck against each other), matching
  // `postgres.rs`'s own `#[cfg(test)]` module exactly.
  use testcontainers_modules::mysql::Mysql as MysqlImage;
  use testcontainers_modules::testcontainers::runners::SyncRunner;

  fn c(s: &str) -> CString {
    CString::new(s).unwrap()
  }

  // MySQL, like plan 138's Postgres, has no embedded/in-memory mode to
  // fall back to — this spins up a real, disposable MySQL server via
  // Docker for the duration of the test (this module's own doc
  // comment / `Cargo.toml`'s own `testcontainers-modules` row). Returns
  // the container (kept alive for the caller's own scope — dropping it
  // stops the server) and a real, dynamically-ported connection URL,
  // reaching the image's own default `root` user with no password.
  fn start_test_server() -> (
    testcontainers_modules::testcontainers::Container<MysqlImage>,
    String,
  ) {
    let container = MysqlImage::default()
      .start()
      .expect("failed to start testcontainers MySQL — is Docker running?");
    let port = container
      .get_host_port_ipv4(3306)
      .expect("failed to get mapped MySQL port");
    let url = format!("mysql://root@127.0.0.1:{port}/mysql");
    (container, url)
  }

  #[test]
  fn connect_create_insert_query_round_trip_the_concrete_proof_shape() {
    let (_container, url) = start_test_server();
    unsafe {
      let url_c = c(&url);
      let db = mysql_connect(url_c.as_ptr());
      let create = c(
        "CREATE TABLE IF NOT EXISTS users (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(255) NOT NULL, active TINYINT(1) NOT NULL)",
      );
      mysql_execute_direct(db, create.as_ptr());

      let insert_sql = c("INSERT INTO users (name, active) VALUES (?, ?)");
      let insert = mysql_prepare(db, insert_sql.as_ptr());
      let name = c("Grace");
      mysql_bind_string(insert, 1, name.as_ptr());
      mysql_bind_boolean(insert, 2, 1);
      assert_eq!(mysql_execute(insert), 1);

      let select_sql = c("SELECT name, active FROM users WHERE active = ?");
      let select = mysql_prepare(db, select_sql.as_ptr());
      mysql_bind_boolean(select, 1, 1);
      let cursor = mysql_query(select);
      assert_eq!(mysql_step(cursor), 1);
      let name_out = std::ffi::CStr::from_ptr(mysql_column_string(cursor, 0))
        .to_str()
        .unwrap()
        .to_string();
      assert_eq!(name_out, "Grace");
      assert_eq!(mysql_column_boolean(cursor, 1), 1);
      assert_eq!(mysql_step(cursor), 0);

      mysql_close(db);
    }
  }

  #[test]
  fn bind_null_and_int64_and_multiple_rows_round_trip() {
    let (_container, url) = start_test_server();
    unsafe {
      let url_c = c(&url);
      let db = mysql_connect(url_c.as_ptr());
      let create = c("CREATE TABLE measurements (label VARCHAR(64), reading BIGINT)");
      mysql_execute_direct(db, create.as_ptr());

      let insert_sql = c("INSERT INTO measurements (label, reading) VALUES (?, ?)");
      let insert = mysql_prepare(db, insert_sql.as_ptr());
      let label = c("count");
      mysql_bind_string(insert, 1, label.as_ptr());
      mysql_bind_int64(insert, 2, 42);
      assert_eq!(mysql_execute(insert), 1);

      let insert2 = mysql_prepare(db, insert_sql.as_ptr());
      let label2 = c("unknown");
      mysql_bind_string(insert2, 1, label2.as_ptr());
      mysql_bind_null(insert2, 2);
      assert_eq!(mysql_execute(insert2), 1);

      let select_sql = c("SELECT label, reading FROM measurements ORDER BY label");
      let select = mysql_prepare(db, select_sql.as_ptr());
      let cursor = mysql_query(select);

      assert_eq!(mysql_step(cursor), 1);
      let l0 = std::ffi::CStr::from_ptr(mysql_column_string(cursor, 0))
        .to_str()
        .unwrap()
        .to_string();
      assert_eq!(l0, "count");
      assert_eq!(mysql_column_int64(cursor, 1), 42);

      assert_eq!(mysql_step(cursor), 1);
      let l1 = std::ffi::CStr::from_ptr(mysql_column_string(cursor, 0))
        .to_str()
        .unwrap()
        .to_string();
      assert_eq!(l1, "unknown");
      assert_eq!(mysql_column_is_null(cursor, 1), 1);

      assert_eq!(mysql_step(cursor), 0);
      mysql_close(db);
    }
  }

  #[test]
  fn execute_returns_the_real_affected_row_count() {
    let (_container, url) = start_test_server();
    unsafe {
      let url_c = c(&url);
      let db = mysql_connect(url_c.as_ptr());
      let create = c("CREATE TABLE t (n INT)");
      mysql_execute_direct(db, create.as_ptr());
      let insert_sql = c("INSERT INTO t (n) VALUES (1), (2), (3)");
      mysql_execute_direct(db, insert_sql.as_ptr());

      let update_sql = c("UPDATE t SET n = n + 1 WHERE n >= ?");
      let update = mysql_prepare(db, update_sql.as_ptr());
      mysql_bind_int64(update, 1, 2);
      assert_eq!(mysql_execute(update), 2);

      mysql_close(db);
    }
  }
}
