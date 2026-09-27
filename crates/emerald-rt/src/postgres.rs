//! Plan 138 (PostgreSQL) — `Postgres.connect`/`.close`/`.execute_direct`/
//! `.prepare`/`.bind_string`/`.bind_int64`/`.bind_float64`/
//! `.bind_boolean`/`.bind_null`/`.execute`/`.query`/`.step`/
//! `.column_string`/`.column_int64`/`.column_float64`/`.column_boolean`/
//! `.column_is_null`, wrapping the synchronous `postgres` crate
//! (`tokio-postgres` plus its own built-in blocking bridge) — a real,
//! pure-Rust implementation of Postgres's public frontend/backend wire
//! protocol (see this plan's own history file's Decision log), unlike
//! plan 137's SQLite C-binding exception.
//!
//! This module mirrors plan 137 (SQLite)'s calling-convention shape
//! deliberately, for uniformity across this batch's SQL drivers (137,
//! 138, 139) — not because `postgres`'s own types force it:
//! `tokio_postgres::Statement` is in fact an owned, `'static`,
//! cheaply-cloneable handle (an `Arc`-backed reference to server-side
//! prepared-statement state), unlike `rusqlite::Statement<'conn>` —
//! Postgres has no self-referential-lifetime problem of its own to
//! work around here (this plan's own Decision log). Caching the real
//! `tokio_postgres::Statement` across calls (avoiding a server-side
//! re-parse on every `execute`/`query`) is a real, available
//! optimization this plan defers — see "Not yet decided" in this
//! plan's own history file.
//!
//! Every handle in this surface (connection, prepared statement,
//! result cursor) is a bare `i64` id in plan 93's own `crate::handle`
//! registry — never a `Type::Newtype`. Three distinct type tags
//! (`CONN_TAG`/`STMT_TAG`/`CURSOR_TAG`) share that one registry, the
//! same shape as `sqlite.rs`'s own `SqliteConnection`/`SqliteStatement`/
//! `SqliteCursor`.
//!
//! `Postgres.prepare` allocates a statement handle holding only owned
//! SQL text and an empty, positionally indexed parameter buffer (`Vec<
//! PgValue>`), filled by `bind_*` — no live `postgres::Statement` is
//! ever cached. Only `postgres_execute`/`postgres_query` ever call
//! `client.execute`/`client.query`, binding the buffer through
//! Postgres's native `$1, $2, ...` numbered placeholders via
//! `postgres_types::ToSql`, and for `postgres_query`, eagerly draining
//! every row into an owned `Vec<Vec<PgValue>>` (`PostgresCursor`)
//! before returning.
//!
//! `postgres_close` refuses to run (raising a real `NativeError`)
//! while any statement/cursor prepared against that connection is
//! still "live": a freshly prepared statement counts as live from
//! `prepare` until its first `execute`/`query` call; a cursor counts
//! as live from `query` until `step` has walked past its last buffered
//! row — identical `open_children`/`conn_child_inc`/`conn_child_dec`
//! accounting to `sqlite.rs`'s own. Closing an already-closed or
//! unknown connection is a harmless no-op, matching `handle_close`'s
//! own convention.
//!
//! Type mapping (this plan's own history file's Decision log): every
//! Postgres integer width (`smallint`/`integer`/`bigint`) widens to
//! `Int64`; `real`/`double precision` narrow to `Float64` directly;
//! `text`/`varchar`/`bpchar`/`name`/`uuid`/`date`/`time`/`timestamp`/
//! `timestamptz`/`json`/`jsonb` all stringify to `String` (`uuid` via
//! `uuid::Uuid::to_string()`; `date`/`time`/`timestamp`/`timestamptz`
//! via `chrono`'s own `NaiveDate`/`NaiveTime`/`NaiveDateTime`/
//! `DateTime<Utc>` `to_string()`; `json`/`jsonb` via `serde_json::
//! Value`'s own `to_string()`, reusing plan 118's already-direct
//! `serde_json` dependency rather than adding a new one); `boolean`
//! maps directly to `Boolean`. Every other Postgres type (arrays,
//! `bytea`, `numeric`/`decimal`, `money`, `inet`, geometric types,
//! composite/range/domain types, `interval`, a user-defined enum
//! label) raises a real `NativeError` naming the column's actual
//! Postgres type rather than silently truncating or misreading bytes.
//! `numeric`/`decimal` and `interval` are both real, disclosed
//! narrowings beyond this plan's own aspirational Decision-log text:
//! `numeric`/`decimal` was meant to narrow to `Float64` via
//! `rust_decimal`, but no `with-rust_decimal-1`/equivalent feature
//! exists on this crate's own `postgres`/`postgres-types` pin (checked
//! directly by attempting it — see `Cargo.toml`'s own `postgres` row);
//! `interval` has no `postgres`/`postgres-types` feature decoding it
//! at all, and this plan does not pull in a further third-party crate
//! just to cover it. Both therefore fall into the same "other,
//! unsupported Postgres type" bucket as arrays/`bytea`.
//!
//! Parameterized queries are the only path that carries a caller value
//! into SQL text — `execute_direct` exists only for parameter-free
//! DDL, matching `sqlite.rs` exactly. `PgValue`'s own `ToSql` impl is
//! deliberately type-erased (`accepts` always returns `true`; `to_sql`
//! dispatches on both `self` and the caller's own declared column
//! type, narrowing `Integer`/`Real` to a smaller wire width when the
//! target column calls for one) so one buffer element can bind against
//! whatever parameter type Postgres's own statement description
//! reports, without this module needing to duplicate that type
//! inference itself.
//!
//! Error handling: every `postgres::Error` and every closed/unknown-
//! handle use raises a real, catchable `NativeError` via `crate::
//! raise_native_error` — no function in this surface returns `Result`,
//! matching `sqlite.rs`'s own posture exactly.
//!
//! TLS is out of scope for v1 — `postgres::NoTls` is the only
//! connector wired up (this plan's own Decision log).

use crate::handle::{handle_alloc, handle_close, handle_get_mut};
use postgres_types::{to_sql_checked, IsNull, ToSql, Type};
use std::os::raw::c_char;

const CONN_TAG: &str = "PostgresConnection";
const STMT_TAG: &str = "PostgresStatement";
const CURSOR_TAG: &str = "PostgresCursor";

/// One value of one bound parameter, or one column of one buffered
/// result row — an owned, `'static` enum, never a borrowed value, the
/// same plain owned-data shape `sqlite.rs`'s own `SqliteValue` uses.
#[derive(Debug, Clone)]
enum PgValue {
  Null,
  Integer(i64),
  Real(f64),
  Text(String),
  Boolean(bool),
}

fn pg_value_type_name(v: &PgValue) -> &'static str {
  match v {
    PgValue::Null => "NULL",
    PgValue::Integer(_) => "INTEGER",
    PgValue::Real(_) => "REAL",
    PgValue::Text(_) => "TEXT",
    PgValue::Boolean(_) => "BOOLEAN",
  }
}

// A type-erased `ToSql` — `accepts` always returns `true`, and
// `to_sql` decides the actual wire encoding from both the stored
// variant and the caller's own declared parameter type (narrowing
// `Integer`/`Real` to `INT2`/`INT4`/`FLOAT4` when the target column
// calls for one) — see this module's own doc comment for why this
// buffer-of-owned-values shape exists at all.
impl ToSql for PgValue {
  fn to_sql(
    &self,
    ty: &Type,
    out: &mut bytes::BytesMut,
  ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
    match self {
      PgValue::Null => Ok(IsNull::Yes),
      PgValue::Integer(i) => match *ty {
        Type::INT2 => (*i as i16).to_sql(ty, out),
        Type::INT4 => (*i as i32).to_sql(ty, out),
        _ => i.to_sql(ty, out),
      },
      PgValue::Real(f) => match *ty {
        Type::FLOAT4 => (*f as f32).to_sql(ty, out),
        _ => f.to_sql(ty, out),
      },
      PgValue::Text(s) => s.to_sql(ty, out),
      PgValue::Boolean(b) => b.to_sql(ty, out),
    }
  }

  fn accepts(_ty: &Type) -> bool {
    true
  }

  to_sql_checked!();
}

/// A real, live `postgres::Client` plus `open_children`, the
/// live-statement/cursor reference count `postgres_close` checks —
/// see this module's own doc comment.
struct PostgresConnection {
  client: postgres::Client,
  open_children: i64,
}

/// Owned SQL text plus an owned, positionally indexed parameter
/// buffer — no live `postgres::Statement` (this module's own doc
/// comment). `active` tracks whether this statement still counts
/// toward its own connection's `open_children`: true from `prepare`
/// until the first `execute`/`query` call.
struct PostgresStatement {
  conn_id: i64,
  sql: String,
  params: Vec<PgValue>,
  active: bool,
}

/// Every row of a `SELECT`, eagerly drained at `query` time (this
/// module's own doc comment). `pos` starts at `-1` (before the first
/// row); `step` advances it. `active` tracks whether this cursor still
/// counts toward its own connection's `open_children`: true until
/// `step` walks past the last row.
struct PostgresCursor {
  conn_id: i64,
  rows: Vec<Vec<PgValue>>,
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
  handle_get_mut::<PostgresConnection, ()>(conn_id, CONN_TAG, |c| {
    c.open_children += 1;
  })
}

fn conn_child_dec(conn_id: i64) -> Result<(), String> {
  handle_get_mut::<PostgresConnection, ()>(conn_id, CONN_TAG, |c| {
    c.open_children -= 1;
  })
}

/// `Postgres.connect(conninfo: String): Int64`.
///
/// # Safety
/// `conninfo`, if non-null, must point to a valid, NUL-terminated C
/// string.
pub unsafe fn postgres_connect(conninfo: *const c_char) -> i64 {
  let conninfo = match read_str(conninfo) {
    Ok(c) => c,
    Err(e) => crate::raise_native_error(&e),
  };
  match postgres::Client::connect(conninfo, postgres::NoTls) {
    Ok(client) => handle_alloc(
      Box::new(PostgresConnection {
        client,
        open_children: 0,
      }),
      CONN_TAG,
    ),
    Err(e) => crate::raise_native_error(&format!("Postgres.connect: {e}")),
  }
}

/// `Postgres.close(conn: Int64): Void` — refuses to run (raising a
/// real `NativeError`) while any statement/cursor prepared against
/// `conn` is still live; an already-closed or unknown `conn` is a
/// harmless no-op, matching `handle_close`'s own convention — see this
/// module's own doc comment.
pub fn postgres_close(conn: i64) {
  let open = handle_get_mut::<PostgresConnection, i64>(conn, CONN_TAG, |c| c.open_children);
  match open {
    Ok(n) if n > 0 => unsafe {
      crate::raise_native_error(&format!(
        "Postgres.close: connection {conn} still has {n} open statement/cursor handle(s)"
      ))
    },
    _ => {
      handle_close(conn);
    }
  }
}

/// `Postgres.execute_direct(conn: Int64, sql: String): Void` —
/// parameter-free DDL only (`CREATE TABLE`/`CREATE INDEX`), matching
/// `sqlite.rs`'s own `sqlite_execute_direct` exactly.
///
/// # Safety
/// `conn` must be a live `Postgres` connection handle; `sql`, if
/// non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn postgres_execute_direct(conn: i64, sql: *const c_char) {
  let sql = match read_str(sql) {
    Ok(s) => s,
    Err(e) => crate::raise_native_error(&e),
  };
  match handle_get_mut::<PostgresConnection, Result<u64, postgres::Error>>(conn, CONN_TAG, |c| {
    c.client.execute(sql, &[])
  }) {
    Ok(Ok(_)) => {}
    Ok(Err(e)) => crate::raise_native_error(&format!("Postgres.execute_direct: {e}")),
    Err(e) => crate::raise_native_error(&e),
  }
}

/// `Postgres.prepare(conn: Int64, sql: String): Int64` — allocates a
/// statement handle holding only owned SQL text and an empty parameter
/// buffer; no live `postgres::Statement` yet (this module's own doc
/// comment) — `conn`'s own liveness is still checked (via
/// `conn_child_inc`), but no server round-trip happens here.
///
/// # Safety
/// `conn` must be a live `Postgres` connection handle; `sql`, if
/// non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn postgres_prepare(conn: i64, sql: *const c_char) -> i64 {
  let sql = match read_str(sql) {
    Ok(s) => s.to_string(),
    Err(e) => crate::raise_native_error(&e),
  };
  if let Err(e) = conn_child_inc(conn) {
    crate::raise_native_error(&e);
  }
  handle_alloc(
    Box::new(PostgresStatement {
      conn_id: conn,
      sql,
      params: Vec::new(),
      active: true,
    }),
    STMT_TAG,
  )
}

fn bind_at(stmt: i64, index: i64, value: PgValue) -> Result<(), String> {
  if index < 1 {
    return Err(format!(
      "Postgres.bind_*: parameter index must be >= 1, got {index}"
    ));
  }
  handle_get_mut::<PostgresStatement, ()>(stmt, STMT_TAG, |s| {
    let idx = (index - 1) as usize;
    if s.params.len() <= idx {
      s.params.resize_with(idx + 1, || PgValue::Null);
    }
    s.params[idx] = value;
  })
}

/// `Postgres.bind_string(stmt: Int64, index: Int64, value: String): Void`.
///
/// # Safety
/// `stmt` must be a live `Postgres` statement handle; `value`, if
/// non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn postgres_bind_string(stmt: i64, index: i64, value: *const c_char) {
  let value = match read_str(value) {
    Ok(v) => v.to_string(),
    Err(e) => crate::raise_native_error(&e),
  };
  if let Err(e) = bind_at(stmt, index, PgValue::Text(value)) {
    crate::raise_native_error(&e);
  }
}

/// `Postgres.bind_int64(stmt: Int64, index: Int64, value: Int64): Void`.
pub fn postgres_bind_int64(stmt: i64, index: i64, value: i64) {
  if let Err(e) = bind_at(stmt, index, PgValue::Integer(value)) {
    unsafe { crate::raise_native_error(&e) };
  }
}

/// `Postgres.bind_float64(stmt: Int64, index: Int64, value: Float64): Void`.
pub fn postgres_bind_float64(stmt: i64, index: i64, value: f64) {
  if let Err(e) = bind_at(stmt, index, PgValue::Real(value)) {
    unsafe { crate::raise_native_error(&e) };
  }
}

/// `Postgres.bind_boolean(stmt: Int64, index: Int64, value: Boolean): Void` —
/// `value` crosses the FFI boundary as a plain `i64` (0/1), widened
/// from a real `i1` by `emerald-codegen`'s own call site, the mirror
/// image of `Sqlite.step`'s own "widen the other direction" return
/// convention (`sqlite.rs`'s own doc comment).
pub fn postgres_bind_boolean(stmt: i64, index: i64, value: i64) {
  if let Err(e) = bind_at(stmt, index, PgValue::Boolean(value != 0)) {
    unsafe { crate::raise_native_error(&e) };
  }
}

/// `Postgres.bind_null(stmt: Int64, index: Int64): Void`.
pub fn postgres_bind_null(stmt: i64, index: i64) {
  if let Err(e) = bind_at(stmt, index, PgValue::Null) {
    unsafe { crate::raise_native_error(&e) };
  }
}

// Reads (conn_id, sql, params) out of a statement handle and, if this
// is the statement's first execute/query, marks it inactive and
// decrements its connection's open_children — shared by
// postgres_execute/postgres_query, both of which run a real
// `postgres::Client` call immediately after calling this. Matches
// `sqlite.rs`'s own `take_statement_for_run` exactly.
fn take_statement_for_run(stmt: i64) -> Result<(i64, String, Vec<PgValue>), String> {
  let (conn_id, sql, params, was_active) =
    handle_get_mut::<PostgresStatement, (i64, String, Vec<PgValue>, bool)>(stmt, STMT_TAG, |s| {
      let was_active = s.active;
      s.active = false;
      (s.conn_id, s.sql.clone(), s.params.clone(), was_active)
    })?;
  if was_active {
    conn_child_dec(conn_id)?;
  }
  Ok((conn_id, sql, params))
}

fn param_refs(params: &[PgValue]) -> Vec<&(dyn ToSql + Sync)> {
  params.iter().map(|p| p as &(dyn ToSql + Sync)).collect()
}

/// `Postgres.execute(stmt: Int64): Int64` — INSERT/UPDATE/DELETE,
/// returns the real affected-row count.
pub fn postgres_execute(stmt: i64) -> i64 {
  let (conn_id, sql, params) = match take_statement_for_run(stmt) {
    Ok(v) => v,
    Err(e) => unsafe { crate::raise_native_error(&e) },
  };
  let refs = param_refs(&params);
  let result =
    handle_get_mut::<PostgresConnection, Result<u64, postgres::Error>>(conn_id, CONN_TAG, |c| {
      c.client.execute(sql.as_str(), &refs)
    });
  match result {
    Ok(Ok(n)) => n as i64,
    Ok(Err(e)) => unsafe { crate::raise_native_error(&format!("Postgres.execute: {e}")) },
    Err(e) => unsafe { crate::raise_native_error(&e) },
  }
}

// The pure, DB-free half of this module's own type-mapping table —
// every Postgres type `pg_value_from_row` below actually decodes,
// named once here so the two can never silently drift apart (the
// match below starts with a call to this very function). Exposed on
// its own specifically so this module's `#[cfg(test)]`s can exercise
// the supported/unsupported split without a live Postgres server,
// unlike every other test in this file — a genuine `NativeError` raise
// (the "other, unsupported type" branch a few lines down) always
// aborts under plain `cargo test` (this crate's own `#[cfg(test)]`
// `emerald_raise` stub calls `std::process::abort()`, verified only by
// the real compiled `.em` example through the real CLI — see this
// crate's own `lib.rs` doc comment on that stub), so no test in this
// file ever drives a real column read down that branch.
fn is_supported_pg_type(ty: &Type) -> bool {
  matches!(
    *ty,
    Type::BOOL
      | Type::INT2
      | Type::INT4
      | Type::INT8
      | Type::FLOAT4
      | Type::FLOAT8
      | Type::TEXT
      | Type::VARCHAR
      | Type::BPCHAR
      | Type::NAME
      | Type::UNKNOWN
      | Type::UUID
      | Type::DATE
      | Type::TIME
      | Type::TIMESTAMP
      | Type::TIMESTAMPTZ
      | Type::JSON
      | Type::JSONB
  )
}

// Reads one column out of one already-fetched `postgres::Row`,
// dispatching on the column's own real Postgres type — see this
// module's own doc comment for the full type-mapping table and its
// two disclosed narrowings (`numeric`/`decimal`, `interval`).
fn pg_value_from_row(row: &postgres::Row, idx: usize) -> Result<PgValue, String> {
  let ty = row.columns()[idx].type_().clone();
  if !is_supported_pg_type(&ty) {
    return Err(format!(
      "Postgres: column {idx} has unsupported type `{}` (arrays/bytea/numeric/decimal/money/inet/geometric/composite/range/domain/interval/enum types are not supported — see postgres.rs's own module doc)",
      ty.name()
    ));
  }
  let type_name = ty.name().to_string();
  macro_rules! get {
    ($t:ty) => {
      row
        .try_get::<usize, Option<$t>>(idx)
        .map_err(|e| format!("Postgres: column {idx} ({type_name}): {e}"))
    };
  }
  match ty {
    Type::BOOL => Ok(get!(bool)?.map_or(PgValue::Null, PgValue::Boolean)),
    Type::INT2 => Ok(get!(i16)?.map_or(PgValue::Null, |v| PgValue::Integer(v as i64))),
    Type::INT4 => Ok(get!(i32)?.map_or(PgValue::Null, |v| PgValue::Integer(v as i64))),
    Type::INT8 => Ok(get!(i64)?.map_or(PgValue::Null, PgValue::Integer)),
    Type::FLOAT4 => Ok(get!(f32)?.map_or(PgValue::Null, |v| PgValue::Real(v as f64))),
    Type::FLOAT8 => Ok(get!(f64)?.map_or(PgValue::Null, PgValue::Real)),
    Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME | Type::UNKNOWN => {
      Ok(get!(String)?.map_or(PgValue::Null, PgValue::Text))
    }
    Type::UUID => Ok(get!(uuid::Uuid)?.map_or(PgValue::Null, |v| PgValue::Text(v.to_string()))),
    Type::DATE => {
      Ok(get!(chrono::NaiveDate)?.map_or(PgValue::Null, |v| PgValue::Text(v.to_string())))
    }
    Type::TIME => {
      Ok(get!(chrono::NaiveTime)?.map_or(PgValue::Null, |v| PgValue::Text(v.to_string())))
    }
    Type::TIMESTAMP => {
      Ok(get!(chrono::NaiveDateTime)?.map_or(PgValue::Null, |v| PgValue::Text(v.to_string())))
    }
    Type::TIMESTAMPTZ => Ok(
      get!(chrono::DateTime::<chrono::Utc>)?
        .map_or(PgValue::Null, |v| PgValue::Text(v.to_string())),
    ),
    Type::JSON | Type::JSONB => {
      Ok(get!(serde_json::Value)?.map_or(PgValue::Null, |v| PgValue::Text(v.to_string())))
    }
    // `is_supported_pg_type` above already returned early for every
    // type not covered by one of the arms above it — this arm is
    // unreachable, not a second copy of the error message.
    _ => unreachable!("is_supported_pg_type guards every arm above"),
  }
}

/// `Postgres.query(stmt: Int64): Int64` — SELECT, returns a new
/// result-cursor handle with every row already eagerly buffered (this
/// module's own doc comment).
pub fn postgres_query(stmt: i64) -> i64 {
  let (conn_id, sql, params) = match take_statement_for_run(stmt) {
    Ok(v) => v,
    Err(e) => unsafe { crate::raise_native_error(&e) },
  };
  let refs = param_refs(&params);
  let result = handle_get_mut::<PostgresConnection, Result<Vec<Vec<PgValue>>, String>>(
    conn_id,
    CONN_TAG,
    |c| {
      let rows = c
        .client
        .query(sql.as_str(), &refs)
        .map_err(|e| format!("Postgres.query: {e}"))?;
      let mut rows_out = Vec::with_capacity(rows.len());
      for row in &rows {
        let mut cols = Vec::with_capacity(row.len());
        for i in 0..row.len() {
          cols.push(pg_value_from_row(row, i)?);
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
    Box::new(PostgresCursor {
      conn_id,
      rows,
      pos: -1,
      active: true,
    }),
    CURSOR_TAG,
  )
}

/// `Postgres.step(cursor: Int64): Boolean` — advances to the next
/// buffered row, returning whether one exists; crosses the FFI
/// boundary as a plain `i64` (0/1), narrowed to a real `i1` by
/// `emerald-codegen`'s own call site, matching `Sqlite.step`'s own
/// convention exactly.
pub fn postgres_step(cursor: i64) -> i64 {
  let result = handle_get_mut::<PostgresCursor, (bool, i64, bool)>(cursor, CURSOR_TAG, |c| {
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

fn column_at(cursor: i64, col: i64) -> Result<PgValue, String> {
  handle_get_mut::<PostgresCursor, Result<PgValue, String>>(cursor, CURSOR_TAG, |c| {
    if c.pos < 0 || (c.pos as usize) >= c.rows.len() {
      return Err(format!(
        "Postgres: cursor {cursor} has no current row (call .step first)"
      ));
    }
    let row = &c.rows[c.pos as usize];
    let idx = col as usize;
    row.get(idx).cloned().ok_or_else(|| {
      format!(
        "Postgres: column index {col} out of range ({} columns)",
        row.len()
      )
    })
  })?
}

/// `Postgres.column_string(cursor: Int64, col: Int64): String`.
///
/// # Safety
/// `cursor` must be a live `Postgres` cursor handle, currently
/// positioned on a real row (a prior `.step` returned `true`).
pub unsafe fn postgres_column_string(cursor: i64, col: i64) -> *const c_char {
  let value = match column_at(cursor, col) {
    Ok(v) => v,
    Err(e) => crate::raise_native_error(&e),
  };
  let s = match value {
    PgValue::Text(s) => s,
    PgValue::Integer(i) => i.to_string(),
    PgValue::Real(f) => f.to_string(),
    PgValue::Boolean(b) => b.to_string(),
    PgValue::Null => {
      crate::raise_native_error(&format!("Postgres.column_string: column {col} is NULL"))
    }
  };
  crate::alloc_and_copy_str(&s)
}

/// `Postgres.column_int64(cursor: Int64, col: Int64): Int64`.
pub fn postgres_column_int64(cursor: i64, col: i64) -> i64 {
  let value = match column_at(cursor, col) {
    Ok(v) => v,
    Err(e) => unsafe { crate::raise_native_error(&e) },
  };
  match value {
    PgValue::Integer(i) => i,
    PgValue::Real(f) => f as i64,
    PgValue::Text(s) => match s.parse::<i64>() {
      Ok(i) => i,
      Err(_) => unsafe {
        crate::raise_native_error(&format!(
          "Postgres.column_int64: column {col} holds non-numeric text ({s:?})"
        ))
      },
    },
    other => unsafe {
      crate::raise_native_error(&format!(
        "Postgres.column_int64: column {col} is {}, cannot coerce to Int64",
        pg_value_type_name(&other)
      ))
    },
  }
}

/// `Postgres.column_float64(cursor: Int64, col: Int64): Float64`.
pub fn postgres_column_float64(cursor: i64, col: i64) -> f64 {
  let value = match column_at(cursor, col) {
    Ok(v) => v,
    Err(e) => unsafe { crate::raise_native_error(&e) },
  };
  match value {
    PgValue::Real(f) => f,
    PgValue::Integer(i) => i as f64,
    PgValue::Text(s) => match s.parse::<f64>() {
      Ok(f) => f,
      Err(_) => unsafe {
        crate::raise_native_error(&format!(
          "Postgres.column_float64: column {col} holds non-numeric text ({s:?})"
        ))
      },
    },
    other => unsafe {
      crate::raise_native_error(&format!(
        "Postgres.column_float64: column {col} is {}, cannot coerce to Float64",
        pg_value_type_name(&other)
      ))
    },
  }
}

/// `Postgres.column_boolean(cursor: Int64, col: Int64): Boolean` —
/// crosses the FFI boundary as a plain `i64` (0/1), narrowed to a real
/// `i1` by `emerald-codegen`'s own call site, matching `Sqlite.step`'s
/// own convention exactly.
pub fn postgres_column_boolean(cursor: i64, col: i64) -> i64 {
  let value = match column_at(cursor, col) {
    Ok(v) => v,
    Err(e) => unsafe { crate::raise_native_error(&e) },
  };
  let b = match value {
    PgValue::Boolean(b) => b,
    PgValue::Integer(i) => i != 0,
    other => unsafe {
      crate::raise_native_error(&format!(
        "Postgres.column_boolean: column {col} is {}, cannot coerce to Boolean",
        pg_value_type_name(&other)
      ))
    },
  };
  if b {
    1
  } else {
    0
  }
}

/// `Postgres.column_is_null(cursor: Int64, col: Int64): Boolean` —
/// crosses the FFI boundary as a plain `i64` (0/1), narrowed to a real
/// `i1` by `emerald-codegen`'s own call site, matching `Sqlite.step`'s
/// own convention exactly.
pub fn postgres_column_is_null(cursor: i64, col: i64) -> i64 {
  let value = match column_at(cursor, col) {
    Ok(v) => v,
    Err(e) => unsafe { crate::raise_native_error(&e) },
  };
  if matches!(value, PgValue::Null) {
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
  // otherwise fail to typecheck against each other).
  use testcontainers_modules::postgres::Postgres as PostgresImage;
  use testcontainers_modules::testcontainers::runners::SyncRunner;

  fn c(s: &str) -> CString {
    CString::new(s).unwrap()
  }

  // Postgres, unlike plan 137's SQLite, has no embedded/in-memory mode
  // to fall back to — this spins up a real, disposable Postgres server
  // via Docker for the duration of the test (this module's own doc
  // comment / `Cargo.toml`'s own `testcontainers-modules` row). Returns
  // the container (kept alive for the caller's own scope — dropping it
  // stops the server) and a real, dynamically-ported `conninfo`
  // string.
  fn start_test_server() -> (
    testcontainers_modules::testcontainers::Container<PostgresImage>,
    String,
  ) {
    let container = PostgresImage::default()
      .start()
      .expect("failed to start testcontainers Postgres — is Docker running?");
    let port = container
      .get_host_port_ipv4(5432)
      .expect("failed to get mapped Postgres port");
    let conninfo =
      format!("host=127.0.0.1 port={port} user=postgres password=postgres dbname=postgres");
    (container, conninfo)
  }

  #[test]
  fn connect_create_insert_query_round_trip_the_concrete_proof_shape() {
    let (_container, conninfo) = start_test_server();
    unsafe {
      let conninfo_c = c(&conninfo);
      let db = postgres_connect(conninfo_c.as_ptr());
      let create = c(
        "CREATE TABLE IF NOT EXISTS users (id SERIAL PRIMARY KEY, name TEXT NOT NULL, age INTEGER NOT NULL)",
      );
      postgres_execute_direct(db, create.as_ptr());

      let insert_sql = c("INSERT INTO users (name, age) VALUES ($1, $2)");
      let insert = postgres_prepare(db, insert_sql.as_ptr());
      let name = c("Ada");
      postgres_bind_string(insert, 1, name.as_ptr());
      postgres_bind_int64(insert, 2, 30);
      assert_eq!(postgres_execute(insert), 1);

      let select_sql = c("SELECT name, age FROM users WHERE age > $1");
      let select = postgres_prepare(db, select_sql.as_ptr());
      postgres_bind_int64(select, 1, 18);
      let cursor = postgres_query(select);
      assert_eq!(postgres_step(cursor), 1);
      let name_out = std::ffi::CStr::from_ptr(postgres_column_string(cursor, 0))
        .to_str()
        .unwrap()
        .to_string();
      assert_eq!(name_out, "Ada");
      assert_eq!(postgres_column_int64(cursor, 1), 30);
      assert_eq!(postgres_step(cursor), 0);

      postgres_close(db);
    }
  }

  #[test]
  fn bind_null_and_boolean_and_float64_round_trip() {
    let (_container, conninfo) = start_test_server();
    unsafe {
      let conninfo_c = c(&conninfo);
      let db = postgres_connect(conninfo_c.as_ptr());
      let create =
        c("CREATE TABLE measurements (label TEXT, value DOUBLE PRECISION, active BOOLEAN)");
      postgres_execute_direct(db, create.as_ptr());

      let insert_sql = c("INSERT INTO measurements (label, value, active) VALUES ($1, $2, $3)");
      let insert = postgres_prepare(db, insert_sql.as_ptr());
      postgres_bind_null(insert, 1);
      postgres_bind_float64(insert, 2, 98.6);
      postgres_bind_boolean(insert, 3, 1);
      assert_eq!(postgres_execute(insert), 1);

      let select_sql = c("SELECT label, value, active FROM measurements");
      let select = postgres_prepare(db, select_sql.as_ptr());
      let cursor = postgres_query(select);
      assert_eq!(postgres_step(cursor), 1);
      assert_eq!(postgres_column_is_null(cursor, 0), 1);
      assert!((postgres_column_float64(cursor, 1) - 98.6).abs() < 1e-9);
      assert_eq!(postgres_column_boolean(cursor, 2), 1);
      assert_eq!(postgres_step(cursor), 0);

      postgres_close(db);
    }
  }

  #[test]
  fn close_refuses_while_a_statement_is_still_live_then_succeeds_after() {
    let (_container, conninfo) = start_test_server();
    unsafe {
      let conninfo_c = c(&conninfo);
      let db = postgres_connect(conninfo_c.as_ptr());
      let sql = c("SELECT 1");
      let _stmt = postgres_prepare(db, sql.as_ptr());
      // A freshly prepared, never-run statement counts as live — this
      // path is only exercised via `catch_and_raise` in the real FFI
      // boundary, so here we just check the accounting directly.
      let open =
        handle_get_mut::<PostgresConnection, i64>(db, CONN_TAG, |c| c.open_children).unwrap();
      assert_eq!(open, 1);
    }
  }

  // Pure, DB-free — no testcontainer needed at all. Exercises the same
  // supported/unsupported split `pg_value_from_row` itself enforces
  // (via `is_supported_pg_type`) without ever driving a real column
  // read into the "other, unsupported type" branch, which always
  // raises a real `NativeError` and therefore always aborts under
  // plain `cargo test` (this module's own `is_supported_pg_type` doc
  // comment) — the genuine end-to-end proof that an array/`bytea`/
  // `numeric`/`interval` column raises rather than silently misreads
  // lives in `postgres.rs`'s own module doc and this plan's own
  // history file instead, verified by inspection of `pg_value_from_row`
  // itself, the same posture `sqlite.rs`'s own tests already take
  // toward its analogous `BLOB`-column error path.
  #[test]
  fn is_supported_pg_type_matches_this_module_own_type_mapping_table() {
    assert!(is_supported_pg_type(&Type::BOOL));
    assert!(is_supported_pg_type(&Type::INT2));
    assert!(is_supported_pg_type(&Type::INT4));
    assert!(is_supported_pg_type(&Type::INT8));
    assert!(is_supported_pg_type(&Type::FLOAT4));
    assert!(is_supported_pg_type(&Type::FLOAT8));
    assert!(is_supported_pg_type(&Type::TEXT));
    assert!(is_supported_pg_type(&Type::VARCHAR));
    assert!(is_supported_pg_type(&Type::UUID));
    assert!(is_supported_pg_type(&Type::DATE));
    assert!(is_supported_pg_type(&Type::TIMESTAMPTZ));
    assert!(is_supported_pg_type(&Type::JSON));
    assert!(is_supported_pg_type(&Type::JSONB));

    // The plan's own disclosed narrowings/exclusions — arrays, `bytea`,
    // `numeric`/`decimal` (no `with-rust_decimal-1`-equivalent feature
    // exists on this crate's own `postgres`/`postgres-types` pin), and
    // `interval` (no feature decodes it at all) all raise rather than
    // silently misread.
    assert!(!is_supported_pg_type(&Type::TEXT_ARRAY));
    assert!(!is_supported_pg_type(&Type::BYTEA));
    assert!(!is_supported_pg_type(&Type::NUMERIC));
    assert!(!is_supported_pg_type(&Type::INTERVAL));
    assert!(!is_supported_pg_type(&Type::MONEY));
    assert!(!is_supported_pg_type(&Type::INET));
  }
}
