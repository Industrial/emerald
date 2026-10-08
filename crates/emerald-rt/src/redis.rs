//! Plan 140 (Redis) — `Redis.connect`/`.close`/`.get`/`.set`/`.set_ex`/
//! `.expire`/`.del`/`.exists`/`.incr`/`.incr_by`/`.lpush`/`.rpush`/
//! `.lrange`/`.llen`/`.hset`/`.hget`/`.hgetall`/`.hdel`/`.sadd`/
//! `.smembers`/`.srem`/`.publish`/`.subscribe`/`.next_message`/
//! `.close_pubsub`, wrapping the `redis` crate (redis-rs).
//!
//! `redis-rs` implements RESP natively in Rust — no C dependency — and
//! ships both a synchronous `Connection` and an async `aio` pair. This
//! module uses the **synchronous** one exclusively, so it needs zero of
//! plan 94's async-to-sync bridging machinery: a third distinct posture
//! from this batch's other database plans (plan 137's SQLite is never
//! async to begin with; plan 138's Postgres driver bridges an async
//! core; plan 139's MySQL driver is natively synchronous like this one,
//! but because of `mysql`'s own from-scratch design rather than a choice
//! between two APIs on the same crate).
//!
//! Every handle here is a bare `i64` id in plan 93's own
//! `crate::handle` registry — never a `Type::Newtype` — matching
//! `sqlite.rs`/`postgres.rs`/`mysql.rs` exactly. Two distinct type tags
//! (`CONN_TAG`/`PUBSUB_TAG`) share that one registry.
//!
//! Return-type mapping needs no dynamic value type the way plan 118's
//! JSON does, and that is a property of Redis itself rather than a
//! simplification taken here: every reply a Redis command produces is
//! nil, an integer, one bulk string, or a *flat* array of those — no
//! built-in command returns an array-of-arrays — so each function below
//! commits to one concrete, statically-typed Emerald return type.
//!
//! - `.get`/`.hget` return `String?`, because a cache miss
//!   (`redis::Value::Nil`) is Redis's single most ordinary outcome, not
//!   an error. Returned here as a nullable `*const c_char`, from which
//!   `emerald-codegen`'s own call site builds a real `Option[String]` —
//!   the identical shape `Env.get` already establishes.
//! - `.lrange`/`.smembers` return `Hash[Int64, String]` keyed `0..n-1`,
//!   and `.hgetall` returns `Hash[String, String]`. `Array[T]` carries
//!   no runtime length metadata in this compiler (plan 45's own
//!   `build_array_lit` doc comment), so a variable-length reply cannot
//!   honestly become one; `Hash[K, V]` is already a genuinely
//!   runtime-sized container, so this reuses working machinery rather
//!   than adding any, and `Hash#count` (plan 70's enumerable surface)
//!   already answers "how many came back" without a companion scalar.
//! - Everything else is `Int64`, `Boolean`, or `Void`.
//!
//! Error handling: every `redis::RedisError` and every closed/unknown
//! handle raises a real, catchable `NativeError` via
//! `crate::raise_native_error` — no function in this surface returns
//! `Result`, matching every other driver in this batch.
//!
//! TLS is out of scope for v1 (this plan's own Decision log, identical
//! to plans 138/139) — `redis-rs`'s TLS support sits behind its own
//! optional `tls-native-tls`/`tls-rustls` Cargo features, neither
//! enabled here, so `Redis.connect` reaches a plaintext `redis://`
//! endpoint only, never `rediss://`.
//!
//! # Two real deviations from this plan's own leaf text, both found by
//! # reading `redis-rs` 1.7.1's actual source rather than its docs
//!
//! 1. **Pub/sub is driven through `Connection::send_packed_command` +
//!    `Connection::recv_response` directly, NOT through
//!    `Connection::as_pubsub()` as `leaf-pubsub` specifies.** The reason
//!    is `redis-rs`'s own `impl Drop for PubSub<'_>`
//!    (`src/connection.rs:2222`), which calls `exit_pubsub()` and so
//!    *clears every active subscription* when the `PubSub` guard goes
//!    out of scope. Because `PubSub<'a>` borrows the `Connection` it is
//!    built from, it cannot be stored in a registry entry alongside that
//!    connection without a self-referential struct — which would leave
//!    only two alternatives, both wrong: re-`subscribe` inside every
//!    `next_message` call (silently dropping every message published
//!    between calls, making the API useless for its actual purpose), or
//!    leak the `Connection` via `Box::leak` to manufacture a `'static`
//!    borrow (a real, unbounded resource leak per subscribe). Driving
//!    the protocol directly instead keeps the subscription owned by the
//!    `Connection`, which is exactly where `redis-rs` itself keeps it
//!    (`clear_active_subscriptions`), with no borrow to drop and nothing
//!    leaked. `Connection::send_packed_command` and
//!    `Connection::recv_response` are both genuinely public API
//!    (`src/connection.rs:1667`/`:1668`), as are `Msg::from_owned_value`
//!    and `Msg::get_payload` — this is not reaching into crate
//!    internals.
//! 2. **`Redis.next_message` moves its connection *out* of the handle
//!    registry for the duration of the blocking read, then puts it
//!    back.** `handle.rs`'s own doc comment requires every
//!    `handle_get_mut` closure to be quick, because it runs with the one
//!    process-wide registry `Mutex` held; blocking indefinitely inside
//!    one would freeze every other handle-based operation in the program
//!    — including the `Redis.publish` on another actor that is supposed
//!    to wake it. Taking the connection out, releasing the lock, reading,
//!    and reacquiring to return it keeps that constraint honest. A
//!    consequence worth naming: two concurrent `next_message` calls on
//!    the *same* pubsub handle are rejected with a real diagnostic
//!    rather than racing, since the second finds the slot empty.

use crate::handle::{handle_alloc, handle_close, handle_get_mut};
use redis::Commands;
use std::os::raw::{c_char, c_void};

const CONN_TAG: &str = "RedisConnection";
const PUBSUB_TAG: &str = "RedisPubSub";

/// One ordinary command connection. The `url` is retained because
/// `redis_subscribe` opens a *second* connection to the same server
/// (see below) and this registry entry is the only place that address is
/// still known by the time a caller subscribes.
struct RedisConn {
  conn: redis::Connection,
  url: String,
}

/// One subscribe-mode connection. `conn` is an `Option` purely so
/// `redis_next_message` can move it out while it blocks — see this
/// module's own doc comment, deviation 2.
struct RedisPubSub {
  conn: Option<redis::Connection>,
  channel: String,
}

/// Decodes `s` lossily — see `unicode.rs`'s own module doc for why
/// `from_utf8_lossy`, not `to_str().unwrap()`, is this crate's policy.
///
/// # Safety
/// `s`, if non-null, must point to a valid, NUL-terminated C string.
unsafe fn decode(s: *const c_char) -> String {
  if s.is_null() {
    return String::new();
  }
  String::from_utf8_lossy(std::ffi::CStr::from_ptr(s).to_bytes()).into_owned()
}

/// Allocates a real `Hash[String, String]` in this compiler's own
/// `[pair-count: i64][(key_slot, value_slot), ...]` layout — `jwt.rs`'s
/// own `alloc_string_hash` and `emerald-codegen`'s own `build_hash_lit`,
/// reused in shape, not code. Insertion order is preserved, since the
/// runtime layout is a flat array rather than a real hash table.
unsafe fn alloc_string_hash(pairs: &[(String, String)]) -> *mut c_void {
  let ptr = crate::emerald_alloc(8 + 16 * pairs.len() as i64) as *mut i64;
  *ptr = pairs.len() as i64;
  let slots = ptr.add(1) as *mut *mut c_void;
  for (i, (k, v)) in pairs.iter().enumerate() {
    *slots.add(i * 2) = crate::alloc_and_copy_str(k) as *mut c_void;
    *slots.add(i * 2 + 1) = crate::alloc_and_copy_str(v) as *mut c_void;
  }
  ptr as *mut c_void
}

/// `alloc_string_hash`'s `Hash[Int64, String]` sibling, keyed `0..n-1`.
/// Identical layout and identical slot stride — an `Int64` key is stored
/// as the raw `i64` *in* its 8-byte slot where a `String` key stores a
/// pointer, exactly as `build_hash_lit` emits for a key expression of
/// each type.
unsafe fn alloc_indexed_hash(values: &[String]) -> *mut c_void {
  let ptr = crate::emerald_alloc(8 + 16 * values.len() as i64) as *mut i64;
  *ptr = values.len() as i64;
  let slots = ptr.add(1);
  for (i, v) in values.iter().enumerate() {
    *slots.add(i * 2) = i as i64;
    *slots.add(i * 2 + 1) = crate::alloc_and_copy_str(v) as i64;
  }
  ptr as *mut c_void
}

/// Runs `f` against a live command connection, raising a real
/// `NativeError` on either a stale/unknown handle or a
/// `redis::RedisError` — the single error funnel every ordinary command
/// below goes through, matching `mysql.rs`'s own posture.
///
/// # Safety
/// Diverges (never returns) on either failure mode.
unsafe fn with_conn<R>(
  conn: i64,
  f: impl FnOnce(&mut redis::Connection) -> redis::RedisResult<R>,
) -> R {
  match handle_get_mut(conn, CONN_TAG, |c: &mut RedisConn| f(&mut c.conn)) {
    Ok(Ok(v)) => v,
    Ok(Err(e)) => crate::raise_native_error(&format!("Redis command failed: {e}")),
    Err(e) => crate::raise_native_error(&e),
  }
}

/// `Redis.connect(url: String): Int64`.
///
/// # Safety
/// `url`, if non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn redis_connect(url: *const c_char) -> i64 {
  let url = decode(url);
  let client = match redis::Client::open(url.as_str()) {
    Ok(c) => c,
    Err(e) => crate::raise_native_error(&format!("Redis.connect: invalid url `{url}`: {e}")),
  };
  let conn = match client.get_connection() {
    Ok(c) => c,
    Err(e) => crate::raise_native_error(&format!("Redis.connect(`{url}`): {e}")),
  };
  handle_alloc(Box::new(RedisConn { conn, url }), CONN_TAG)
}

/// `Redis.close(conn: Int64): Void` — dropping the registry entry drops
/// the real connection. Closing an already-closed or unknown handle is a
/// harmless no-op, matching `handle_close`'s own convention; only a
/// subsequent *use* raises.
pub fn redis_close(conn: i64) {
  handle_close(conn);
}

/// `Redis.get(conn: Int64, key: String): String?` — a real cache miss
/// comes back as a null pointer, which `emerald-codegen`'s own call site
/// turns into `Option[String]`'s `None`. Never an error.
///
/// # Safety
/// `key`, if non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn redis_get(conn: i64, key: *const c_char) -> *const c_char {
  let key = decode(key);
  let value: Option<String> = with_conn(conn, |c| c.get(&key));
  match value {
    Some(v) => crate::alloc_and_copy_str(&v),
    None => std::ptr::null(),
  }
}

/// `Redis.set(conn: Int64, key: String, value: String): Void`.
///
/// # Safety
/// `key`/`value`, if non-null, must point to valid, NUL-terminated C
/// strings.
pub unsafe fn redis_set(conn: i64, key: *const c_char, value: *const c_char) {
  let (key, value) = (decode(key), decode(value));
  with_conn(conn, |c| c.set::<_, _, ()>(&key, &value))
}

/// `Redis.set_ex(conn: Int64, key: String, value: String, seconds:
/// Int64): Void` — `SETEX`, one atomic set-with-expiry rather than a
/// `SET` followed by an `EXPIRE`. A non-positive expiry raises rather
/// than being coerced: Redis itself rejects it, and surfacing that as a
/// named diagnostic is more useful than relaying `ERR invalid expire
/// time`.
///
/// # Safety
/// `key`/`value`, if non-null, must point to valid, NUL-terminated C
/// strings.
pub unsafe fn redis_set_ex(conn: i64, key: *const c_char, value: *const c_char, seconds: i64) {
  let (key, value) = (decode(key), decode(value));
  if seconds <= 0 {
    crate::raise_native_error(&format!(
      "Redis.set_ex: expiry must be a positive number of seconds, got {seconds}"
    ));
  }
  with_conn(conn, |c| c.set_ex::<_, _, ()>(&key, &value, seconds as u64))
}

/// `Redis.expire(conn: Int64, key: String, seconds: Int64): Boolean` —
/// crosses the FFI boundary as a plain `i64` (0/1), narrowed to a real
/// `i1` by `emerald-codegen`'s own call site, matching
/// `Mysql.column_is_null`'s own convention exactly. `false` means the
/// key did not exist.
///
/// # Safety
/// `key`, if non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn redis_expire(conn: i64, key: *const c_char, seconds: i64) -> i64 {
  let key = decode(key);
  let applied: bool = with_conn(conn, |c| c.expire(&key, seconds));
  i64::from(applied)
}

/// `Redis.del(conn: Int64, key: String): Int64` — the number of keys
/// actually removed (0 or 1 for this single-key surface).
///
/// # Safety
/// `key`, if non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn redis_del(conn: i64, key: *const c_char) -> i64 {
  let key = decode(key);
  with_conn(conn, |c| c.del(&key))
}

/// `Redis.exists(conn: Int64, key: String): Boolean` — plain `i64` 0/1
/// across the boundary, per `redis_expire` above.
///
/// # Safety
/// `key`, if non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn redis_exists(conn: i64, key: *const c_char) -> i64 {
  let key = decode(key);
  let present: bool = with_conn(conn, |c| c.exists(&key));
  i64::from(present)
}

/// `Redis.incr(conn: Int64, key: String): Int64` — `INCR`, which treats
/// a missing key as `0` and so always yields the post-increment value.
///
/// # Safety
/// `key`, if non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn redis_incr(conn: i64, key: *const c_char) -> i64 {
  let key = decode(key);
  with_conn(conn, |c| c.incr(&key, 1i64))
}

/// `Redis.incr_by(conn: Int64, key: String, delta: Int64): Int64`.
///
/// # Safety
/// `key`, if non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn redis_incr_by(conn: i64, key: *const c_char, delta: i64) -> i64 {
  let key = decode(key);
  with_conn(conn, |c| c.incr(&key, delta))
}

/// `Redis.lpush(conn: Int64, key: String, value: String): Int64` — the
/// list's new length.
///
/// # Safety
/// `key`/`value`, if non-null, must point to valid, NUL-terminated C
/// strings.
pub unsafe fn redis_lpush(conn: i64, key: *const c_char, value: *const c_char) -> i64 {
  let (key, value) = (decode(key), decode(value));
  with_conn(conn, |c| c.lpush(&key, &value))
}

/// `Redis.rpush(conn: Int64, key: String, value: String): Int64` — the
/// list's new length.
///
/// # Safety
/// `key`/`value`, if non-null, must point to valid, NUL-terminated C
/// strings.
pub unsafe fn redis_rpush(conn: i64, key: *const c_char, value: *const c_char) -> i64 {
  let (key, value) = (decode(key), decode(value));
  with_conn(conn, |c| c.rpush(&key, &value))
}

/// `Redis.lrange(conn: Int64, key: String, start: Int64, stop: Int64):
/// Hash[Int64, String]` — keyed `0..n-1` over the *returned slice*, not
/// over the list's own absolute indices, so a caller iterating
/// `0..Redis.llen` after a whole-list `lrange(key, 0, -1)` lines up
/// exactly (this plan's own Concrete Proof shape). Negative `start`/
/// `stop` are Redis's own from-the-end indices, passed through
/// unchanged.
///
/// # Safety
/// `key`, if non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn redis_lrange(conn: i64, key: *const c_char, start: i64, stop: i64) -> *const c_void {
  let key = decode(key);
  let values: Vec<String> = with_conn(conn, |c| c.lrange(&key, start as isize, stop as isize));
  alloc_indexed_hash(&values)
}

/// `Redis.llen(conn: Int64, key: String): Int64` — `0` for a missing
/// key, which is Redis's own answer, not a substituted default.
///
/// # Safety
/// `key`, if non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn redis_llen(conn: i64, key: *const c_char) -> i64 {
  let key = decode(key);
  with_conn(conn, |c| c.llen(&key))
}

/// `Redis.hset(conn: Int64, key: String, field: String, value: String):
/// Void`.
///
/// # Safety
/// `key`/`field`/`value`, if non-null, must point to valid,
/// NUL-terminated C strings.
pub unsafe fn redis_hset(
  conn: i64,
  key: *const c_char,
  field: *const c_char,
  value: *const c_char,
) {
  let (key, field, value) = (decode(key), decode(field), decode(value));
  with_conn(conn, |c| c.hset::<_, _, _, ()>(&key, &field, &value))
}

/// `Redis.hget(conn: Int64, key: String, field: String): String?` — a
/// missing key and a missing field are both an ordinary `None`, per
/// `redis_get` above.
///
/// # Safety
/// `key`/`field`, if non-null, must point to valid, NUL-terminated C
/// strings.
pub unsafe fn redis_hget(conn: i64, key: *const c_char, field: *const c_char) -> *const c_char {
  let (key, field) = (decode(key), decode(field));
  let value: Option<String> = with_conn(conn, |c| c.hget(&key, &field));
  match value {
    Some(v) => crate::alloc_and_copy_str(&v),
    None => std::ptr::null(),
  }
}

/// `Redis.hgetall(conn: Int64, key: String): Hash[String, String]` — an
/// empty hash for a missing key, which is again Redis's own answer.
/// Requested as a `Vec<(String, String)>` rather than a `HashMap` so the
/// reply's own wire order survives into the emitted `Hash` (`redis-rs`
/// chunks a flat `HGETALL` array into pairs for exactly this type —
/// `from_redis_value_for_tuple`, `src/types.rs:2148`). Redis itself
/// defines no field order, so that order is reproducible-per-reply, not
/// semantically meaningful.
///
/// # Safety
/// `key`, if non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn redis_hgetall(conn: i64, key: *const c_char) -> *const c_void {
  let key = decode(key);
  let pairs: Vec<(String, String)> = with_conn(conn, |c| c.hgetall(&key));
  alloc_string_hash(&pairs)
}

/// `Redis.hdel(conn: Int64, key: String, field: String): Int64` — the
/// number of fields actually removed.
///
/// # Safety
/// `key`/`field`, if non-null, must point to valid, NUL-terminated C
/// strings.
pub unsafe fn redis_hdel(conn: i64, key: *const c_char, field: *const c_char) -> i64 {
  let (key, field) = (decode(key), decode(field));
  with_conn(conn, |c| c.hdel(&key, &field))
}

/// `Redis.sadd(conn: Int64, key: String, member: String): Int64` — `1`
/// if the member was newly added, `0` if it was already present.
///
/// # Safety
/// `key`/`member`, if non-null, must point to valid, NUL-terminated C
/// strings.
pub unsafe fn redis_sadd(conn: i64, key: *const c_char, member: *const c_char) -> i64 {
  let (key, member) = (decode(key), decode(member));
  with_conn(conn, |c| c.sadd(&key, &member))
}

/// `Redis.smembers(conn: Int64, key: String): Hash[Int64, String]` —
/// keyed `0..n-1`. A Redis set has no order of its own, so the key
/// numbering here is positional in the reply, never semantic; it exists
/// to make the reply indexable at all, per this plan's own Decision log.
/// `Hash#count` gives the cardinality, so no `SCARD` wrapper is added.
///
/// # Safety
/// `key`, if non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn redis_smembers(conn: i64, key: *const c_char) -> *const c_void {
  let key = decode(key);
  let values: Vec<String> = with_conn(conn, |c| c.smembers(&key));
  alloc_indexed_hash(&values)
}

/// `Redis.srem(conn: Int64, key: String, member: String): Int64` — the
/// number of members actually removed.
///
/// # Safety
/// `key`/`member`, if non-null, must point to valid, NUL-terminated C
/// strings.
pub unsafe fn redis_srem(conn: i64, key: *const c_char, member: *const c_char) -> i64 {
  let (key, member) = (decode(key), decode(member));
  with_conn(conn, |c| c.srem(&key, &member))
}

/// `Redis.publish(conn: Int64, channel: String, message: String): Int64`
/// — the number of subscribers that received it. Runs on an ordinary
/// command connection, never on a subscribe-mode one.
///
/// # Safety
/// `channel`/`message`, if non-null, must point to valid,
/// NUL-terminated C strings.
pub unsafe fn redis_publish(conn: i64, channel: *const c_char, message: *const c_char) -> i64 {
  let (channel, message) = (decode(channel), decode(message));
  with_conn(conn, |c| c.publish(&channel, &message))
}

/// `Redis.subscribe(conn: Int64, channel: String): Int64` — opens a
/// *second*, dedicated connection to the same server as `conn`, sends it
/// a real `SUBSCRIBE`, and returns a handle in the separate pubsub
/// registry. The caller's own `conn` is untouched and stays a fully
/// usable command connection, which is the whole point of the two-
/// registry split (this plan's own Decision log).
///
/// Driven through `send_packed_command`/`recv_response` rather than
/// `Connection::as_pubsub` — see this module's own doc comment,
/// deviation 1, for the real `Drop`-clears-subscriptions reason.
///
/// # Safety
/// `channel`, if non-null, must point to a valid, NUL-terminated C
/// string.
pub unsafe fn redis_subscribe(conn: i64, channel: *const c_char) -> i64 {
  let channel = decode(channel);
  let url = match handle_get_mut(conn, CONN_TAG, |c: &mut RedisConn| c.url.clone()) {
    Ok(u) => u,
    Err(e) => crate::raise_native_error(&e),
  };
  let client = match redis::Client::open(url.as_str()) {
    Ok(c) => c,
    Err(e) => crate::raise_native_error(&format!("Redis.subscribe: invalid url `{url}`: {e}")),
  };
  let mut conn = match client.get_connection() {
    Ok(c) => c,
    Err(e) => crate::raise_native_error(&format!("Redis.subscribe(`{channel}`): {e}")),
  };
  let packed = redis::cmd("SUBSCRIBE").arg(&channel).get_packed_command();
  if let Err(e) = conn.send_packed_command(&packed) {
    crate::raise_native_error(&format!("Redis.subscribe(`{channel}`): {e}"));
  }
  // Consume RESP2's own subscribe confirmation so the first
  // `next_message` sees a real published message, not the handshake.
  if let Err(e) = conn.recv_response() {
    crate::raise_native_error(&format!(
      "Redis.subscribe(`{channel}`): no subscribe confirmation: {e}"
    ));
  }
  handle_alloc(
    Box::new(RedisPubSub {
      conn: Some(conn),
      channel,
    }),
    PUBSUB_TAG,
  )
}

/// `Redis.next_message(pubsub: Int64): String?` — **blocks** the calling
/// thread until a message arrives on the subscribed channel, then
/// returns its payload. A blocking poll, not a callback: this plan's
/// whole surface is synchronous and pub/sub gets no exception (its own
/// Decision log). `None` is returned only when a message arrives whose
/// payload is not decodable as text.
///
/// The connection is moved out of the handle registry for the duration
/// of the read so the process-wide registry lock is never held while
/// blocked — see this module's own doc comment, deviation 2.
pub unsafe fn redis_next_message(pubsub: i64) -> *const c_char {
  let taken = handle_get_mut(pubsub, PUBSUB_TAG, |p: &mut RedisPubSub| {
    (p.conn.take(), p.channel.clone())
  });
  let (mut conn, channel) = match taken {
    Ok((Some(c), channel)) => (c, channel),
    Ok((None, channel)) => crate::raise_native_error(&format!(
      "Redis.next_message: pubsub handle {pubsub} (channel `{channel}`) is already being read by \
       another in-flight call"
    )),
    Err(e) => crate::raise_native_error(&e),
  };

  // Registry lock is released here; the blocking read below is free to
  // take as long as it needs.
  let outcome = loop {
    match conn.recv_response() {
      Ok(value) => match redis::Msg::from_owned_value(value) {
        // A non-message reply (a late subscribe/unsubscribe
        // confirmation) is skipped rather than surfaced.
        None => continue,
        Some(msg) => break Ok(msg.get_payload::<String>().ok()),
      },
      Err(e) => break Err(e),
    }
  };

  // Put the connection back before raising, so a failed read does not
  // also strand the handle.
  let _ = handle_get_mut(pubsub, PUBSUB_TAG, |p: &mut RedisPubSub| {
    p.conn = Some(conn);
  });

  match outcome {
    Ok(Some(s)) => crate::alloc_and_copy_str(&s),
    Ok(None) => std::ptr::null(),
    Err(e) => crate::raise_native_error(&format!("Redis.next_message(`{channel}`): {e}")),
  }
}

/// `Redis.close_pubsub(pubsub: Int64): Void` — the pubsub registry's own
/// closer. Kept separate from `Redis.close` so plan 93's handle-closing
/// discipline stays independently checkable for each of the two
/// registries, which is what `leaf-pubsub` asks for; the leaf names the
/// split registry but not the closer it implies, so this function is a
/// disclosed completion of that leaf rather than an addition to it.
pub fn redis_close_pubsub(pubsub: i64) {
  handle_close(pubsub);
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
  // `postgres.rs`'s/`mysql.rs`'s own `#[cfg(test)]` modules exactly.
  use testcontainers_modules::redis::Redis as RedisImage;
  use testcontainers_modules::testcontainers::runners::SyncRunner;

  // NOTE on what is deliberately NOT tested here: every error path in
  // this module ends in `crate::raise_native_error`, which calls
  // `emerald_raise` — and this crate's own `#[cfg(test)]`
  // `emerald_raise` stub *aborts the process* on purpose (see
  // `lib.rs`'s own `test_stubs` module doc for why a Rust-side stub
  // cannot do anything else). Asserting on a raise is therefore
  // impossible from a Rust unit test in this crate by construction, and
  // is covered by a real `.em` run through the real CLI instead.
  fn c(s: &str) -> CString {
    CString::new(s).unwrap()
  }

  // Redis, like plans 138/139's Postgres and MySQL, has no embedded/
  // in-memory mode to fall back to — this spins up a real, disposable
  // Redis via Docker for the duration of the test.
  fn start_test_server() -> (
    testcontainers_modules::testcontainers::Container<RedisImage>,
    String,
  ) {
    let container = RedisImage::default()
      .start()
      .expect("failed to start testcontainers Redis — is Docker running?");
    let port = container
      .get_host_port_ipv4(6379)
      .expect("failed to get mapped Redis port");
    let url = format!("redis://127.0.0.1:{port}");
    (container, url)
  }

  unsafe fn read(p: *const c_char) -> Option<String> {
    if p.is_null() {
      None
    } else {
      Some(std::ffi::CStr::from_ptr(p).to_str().unwrap().to_string())
    }
  }

  // Reads back a `Hash[Int64, String]` this module allocated, so the
  // assertions below check the real emitted layout rather than the
  // `Vec<String>` that went into it.
  unsafe fn read_indexed_hash(p: *const c_void) -> Vec<String> {
    let base = p as *const i64;
    let count = *base;
    let slots = base.add(1);
    (0..count)
      .map(|i| {
        assert_eq!(
          *slots.add((i * 2) as usize),
          i,
          "key slot must be the index"
        );
        let v = *slots.add((i * 2 + 1) as usize) as *const c_char;
        read(v).expect("value slot must be a real string pointer")
      })
      .collect()
  }

  unsafe fn read_string_hash(p: *const c_void) -> Vec<(String, String)> {
    let base = p as *const i64;
    let count = *base;
    let slots = base.add(1) as *const *const c_char;
    (0..count)
      .map(|i| {
        let k = read(*slots.add((i * 2) as usize)).expect("key slot");
        let v = read(*slots.add((i * 2 + 1) as usize)).expect("value slot");
        (k, v)
      })
      .collect()
  }

  #[test]
  fn set_incr_and_get_round_trip_the_concrete_proof_shape() {
    let (_container, url) = start_test_server();
    unsafe {
      let conn = redis_connect(c(&url).as_ptr());
      redis_set(conn, c("visits").as_ptr(), c("0").as_ptr());
      assert_eq!(redis_incr(conn, c("visits").as_ptr()), 1);
      assert_eq!(redis_incr(conn, c("visits").as_ptr()), 2);
      assert_eq!(
        read(redis_get(conn, c("visits").as_ptr())),
        Some("2".to_string())
      );
      assert_eq!(redis_incr_by(conn, c("visits").as_ptr(), 10), 12);
      redis_close(conn);
    }
  }

  #[test]
  fn a_missing_key_is_an_ordinary_nil_never_an_error() {
    let (_container, url) = start_test_server();
    unsafe {
      let conn = redis_connect(c(&url).as_ptr());
      assert_eq!(read(redis_get(conn, c("never-set").as_ptr())), None);
      assert_eq!(redis_exists(conn, c("never-set").as_ptr()), 0);
      assert_eq!(redis_del(conn, c("never-set").as_ptr()), 0);
      assert_eq!(redis_llen(conn, c("never-set").as_ptr()), 0);
      assert_eq!(
        read(redis_hget(conn, c("never-set").as_ptr(), c("f").as_ptr())),
        None
      );
      // A missing key's `HGETALL`/`SMEMBERS` are empty, not an error.
      assert!(read_string_hash(redis_hgetall(conn, c("never-set").as_ptr())).is_empty());
      assert!(read_indexed_hash(redis_smembers(conn, c("never-set").as_ptr())).is_empty());
      redis_close(conn);
    }
  }

  #[test]
  fn expiry_applies_to_an_existing_key_and_not_to_a_missing_one() {
    let (_container, url) = start_test_server();
    unsafe {
      let conn = redis_connect(c(&url).as_ptr());
      redis_set(conn, c("session").as_ptr(), c("abc").as_ptr());
      assert_eq!(redis_expire(conn, c("session").as_ptr(), 60), 1);
      assert_eq!(redis_expire(conn, c("no-such-key").as_ptr(), 60), 0);
      redis_set_ex(conn, c("short").as_ptr(), c("v").as_ptr(), 60);
      assert_eq!(redis_exists(conn, c("short").as_ptr()), 1);
      assert_eq!(
        read(redis_get(conn, c("short").as_ptr())),
        Some("v".to_string())
      );
      redis_close(conn);
    }
  }

  #[test]
  fn list_commands_round_trip_through_an_index_keyed_hash() {
    let (_container, url) = start_test_server();
    unsafe {
      let conn = redis_connect(c(&url).as_ptr());
      assert_eq!(
        redis_rpush(conn, c("colors").as_ptr(), c("red").as_ptr()),
        1
      );
      assert_eq!(
        redis_rpush(conn, c("colors").as_ptr(), c("green").as_ptr()),
        2
      );
      assert_eq!(
        redis_rpush(conn, c("colors").as_ptr(), c("blue").as_ptr()),
        3
      );
      // `LPUSH` prepends, so this lands at index 0 ahead of "red".
      assert_eq!(
        redis_lpush(conn, c("colors").as_ptr(), c("black").as_ptr()),
        4
      );
      assert_eq!(redis_llen(conn, c("colors").as_ptr()), 4);
      let all = read_indexed_hash(redis_lrange(conn, c("colors").as_ptr(), 0, -1));
      assert_eq!(all, vec!["black", "red", "green", "blue"]);
      // A sub-range is keyed from 0 over the *returned slice*, not over
      // the list's absolute indices — this module's own doc comment.
      let middle = read_indexed_hash(redis_lrange(conn, c("colors").as_ptr(), 1, 2));
      assert_eq!(middle, vec!["red", "green"]);
      redis_close(conn);
    }
  }

  #[test]
  fn hash_commands_round_trip_through_a_string_keyed_hash() {
    let (_container, url) = start_test_server();
    unsafe {
      let conn = redis_connect(c(&url).as_ptr());
      redis_hset(
        conn,
        c("user:1").as_ptr(),
        c("name").as_ptr(),
        c("Ada").as_ptr(),
      );
      redis_hset(
        conn,
        c("user:1").as_ptr(),
        c("city").as_ptr(),
        c("London").as_ptr(),
      );
      assert_eq!(
        read(redis_hget(conn, c("user:1").as_ptr(), c("name").as_ptr())),
        Some("Ada".to_string())
      );
      let mut all = read_string_hash(redis_hgetall(conn, c("user:1").as_ptr()));
      // `HGETALL` defines no field order, so this sorts before asserting
      // rather than pinning an order Redis never promised.
      all.sort();
      assert_eq!(
        all,
        vec![
          ("city".to_string(), "London".to_string()),
          ("name".to_string(), "Ada".to_string()),
        ]
      );
      assert_eq!(
        redis_hdel(conn, c("user:1").as_ptr(), c("city").as_ptr()),
        1
      );
      assert_eq!(
        redis_hdel(conn, c("user:1").as_ptr(), c("city").as_ptr()),
        0
      );
      redis_close(conn);
    }
  }

  #[test]
  fn set_commands_deduplicate_and_report_real_membership_counts() {
    let (_container, url) = start_test_server();
    unsafe {
      let conn = redis_connect(c(&url).as_ptr());
      assert_eq!(redis_sadd(conn, c("tags").as_ptr(), c("rust").as_ptr()), 1);
      assert_eq!(redis_sadd(conn, c("tags").as_ptr(), c("rust").as_ptr()), 0);
      assert_eq!(
        redis_sadd(conn, c("tags").as_ptr(), c("emerald").as_ptr()),
        1
      );
      let mut members = read_indexed_hash(redis_smembers(conn, c("tags").as_ptr()));
      // A Redis set has no order of its own — sorted before asserting,
      // per `redis_smembers`'s own doc comment.
      members.sort();
      assert_eq!(members, vec!["emerald", "rust"]);
      assert_eq!(redis_srem(conn, c("tags").as_ptr(), c("rust").as_ptr()), 1);
      assert_eq!(redis_srem(conn, c("tags").as_ptr(), c("rust").as_ptr()), 0);
      let left = read_indexed_hash(redis_smembers(conn, c("tags").as_ptr()));
      assert_eq!(left, vec!["emerald"]);
      redis_close(conn);
    }
  }

  #[test]
  fn publish_and_subscribe_deliver_a_real_message_across_two_connections() {
    let (_container, url) = start_test_server();
    unsafe {
      let conn = redis_connect(c(&url).as_ptr());
      let sub = redis_subscribe(conn, c("alerts").as_ptr());
      // `redis_subscribe` opened its own second connection, so the
      // original handle is still a usable command connection — the whole
      // point of the two-registry split.
      assert_eq!(redis_exists(conn, c("anything").as_ptr()), 0);

      // `PUBLISH` only reaches subscribers attached at the moment it
      // runs, and `next_message` blocks, so the publish happens on a
      // second thread while the main thread is already blocked reading.
      // The retry loop uses `PUBLISH`'s own receiver count as a real
      // readiness signal rather than sleeping a guessed interval.
      let publish_url = url.clone();
      let publisher = std::thread::spawn(move || {
        let client = redis::Client::open(publish_url.as_str()).unwrap();
        let mut c2 = client.get_connection().unwrap();
        for _ in 0..400 {
          let delivered: i64 = redis::cmd("PUBLISH")
            .arg("alerts")
            .arg("disk-full")
            .query(&mut c2)
            .unwrap();
          if delivered > 0 {
            return;
          }
          std::thread::sleep(std::time::Duration::from_millis(25));
        }
        panic!("no subscriber ever attached to `alerts`");
      });

      assert_eq!(read(redis_next_message(sub)), Some("disk-full".to_string()));
      publisher.join().unwrap();

      redis_close_pubsub(sub);
      redis_close(conn);
    }
  }

  #[test]
  fn a_second_message_arrives_on_the_same_still_subscribed_handle() {
    let (_container, url) = start_test_server();
    unsafe {
      let conn = redis_connect(c(&url).as_ptr());
      let sub = redis_subscribe(conn, c("ticks").as_ptr());

      // The real regression this guards: `redis-rs`'s `PubSub` guard
      // clears subscriptions on drop, so a borrow-per-call design would
      // receive the first message and then silently never receive
      // another. Two messages in a row prove the subscription persists.
      let publish_url = url.clone();
      let publisher = std::thread::spawn(move || {
        let client = redis::Client::open(publish_url.as_str()).unwrap();
        let mut c2 = client.get_connection().unwrap();
        for payload in ["one", "two"] {
          for _ in 0..400 {
            let delivered: i64 = redis::cmd("PUBLISH")
              .arg("ticks")
              .arg(payload)
              .query(&mut c2)
              .unwrap();
            if delivered > 0 {
              break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
          }
        }
      });

      assert_eq!(read(redis_next_message(sub)), Some("one".to_string()));
      assert_eq!(read(redis_next_message(sub)), Some("two".to_string()));
      publisher.join().unwrap();

      redis_close_pubsub(sub);
      redis_close(conn);
    }
  }

  #[test]
  fn closing_is_idempotent_across_both_registries() {
    let (_container, url) = start_test_server();
    unsafe {
      let conn = redis_connect(c(&url).as_ptr());
      let sub = redis_subscribe(conn, c("noop").as_ptr());
      redis_close_pubsub(sub);
      // Double-close is a harmless no-op, per `handle_close`'s own
      // convention; only a subsequent *use* raises, and that path is
      // covered by a real `.em` run (see this module's own test-module
      // note) rather than here.
      redis_close_pubsub(sub);
      redis_close(conn);
      redis_close(conn);
    }
  }
}
