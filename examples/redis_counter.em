# Plan 140 (Redis): `Redis.connect`/`.set`/`.incr`/`.get`/`.rpush`/
# `.lrange`/`.llen`/`.close`, wrapping the synchronous side of the
# `redis` crate (redis-rs) — this plan's own history file's Concrete
# Proof. Like `postgres_users.em`/`mysql_users.em` and unlike
# `sqlite_todo.em`'s in-memory `Sqlite`, this example requires a
# reachable Redis server; see `crates/emerald-cli/tests/examples.rs`
# for how the test suite provides one via a real testcontainer mapped
# to the literal `127.0.0.1:6379` address used below.
#
# Two real, disclosed corrections against this plan's own literal
# Concrete Proof text, both the same corrections `environment_variables_
# proof.em` and `charset_encoding_proof.em` already record for their own
# plans: the `String?` nullable annotation and the `||=` operator were
# both removed outright by plan 73, so `Redis.get`'s return type is
# written `Option[String]`, and the default is applied with `??`
# (`Expr::Coalesce`) at the `puts` site rather than through a separate
# reassignment statement.
#
# `colors` is a `Hash[Int64, String]` keyed `0..n-1`, not an
# `Array[String]` — `Array[T]` carries no runtime length metadata in
# this compiler (plan 45), so a variable-length `LRANGE` reply cannot
# honestly become one. See plan 140's own Decision log.
#
# Third real, disclosed correction: the loop counter is `var i`, not
# `i` — plan 72 made every binding immutable unless declared `var`,
# which this plan's own Concrete Proof (authored before that landed)
# does not account for.

conn: Int64 = Redis.connect("redis://127.0.0.1:6379")

Redis.set(conn, "visits", "0")
Redis.incr(conn, "visits")
Redis.incr(conn, "visits")
count: Option[String] = Redis.get(conn, "visits")
puts count ?? "0"

Redis.rpush(conn, "colors", "red")
Redis.rpush(conn, "colors", "green")
Redis.rpush(conn, "colors", "blue")
colors: Hash[Int64, String] = Redis.lrange(conn, "colors", 0, -1)
var i: Int64 = 0
n: Int64 = Redis.llen(conn, "colors")
while i < n do
  puts colors[i]
  i += 1
end

Redis.close(conn)
