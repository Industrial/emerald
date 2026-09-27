# Plan 138 (PostgreSQL): `Postgres.connect`/`.execute_direct`/
# `.prepare`/`.bind_string`/`.bind_int64`/`.execute`/`.query`/`.step`/
# `.column_string`/`.column_int64`/`.close`, wrapping the synchronous
# `postgres` crate (`tokio-postgres` plus its own built-in blocking
# bridge) — this plan's own history file's Concrete Proof, verbatim.
# Unlike `sqlite_todo.em`'s in-memory `Sqlite`, this example requires a
# reachable Postgres server (see `crates/emerald-cli/tests/examples.rs`
# for how the test suite provides one via a real testcontainer, mapped
# to the literal `localhost`/`postgres` connection info used below).

conn: Int64 = Postgres.connect("host=localhost user=postgres dbname=emerald_demo")
Postgres.execute_direct(conn, "CREATE TABLE IF NOT EXISTS users (id SERIAL PRIMARY KEY, name TEXT NOT NULL, age INTEGER NOT NULL)")

insert: Int64 = Postgres.prepare(conn, "INSERT INTO users (name, age) VALUES ($1, $2)")
Postgres.bind_string(insert, 1, "Ada")
Postgres.bind_int64(insert, 2, 30)
Postgres.execute(insert)

select: Int64 = Postgres.prepare(conn, "SELECT name, age FROM users WHERE age > $1")
Postgres.bind_int64(select, 1, 18)
cursor: Int64 = Postgres.query(select)
while Postgres.step(cursor) do
  name: String = Postgres.column_string(cursor, 0)
  age: Int64 = Postgres.column_int64(cursor, 1)
  puts name
  puts age
end
Postgres.close(conn)
