# Plan 139 (MySQL): `Mysql.connect`/`.execute_direct`/`.prepare`/
# `.bind_string`/`.bind_boolean`/`.execute`/`.query`/`.step`/
# `.column_string`/`.column_boolean`/`.close`, wrapping the
# natively-synchronous `mysql` crate — this plan's own history file's
# Concrete Proof, verbatim. Unlike `sqlite_todo.em`'s in-memory
# `Sqlite`, this example requires a reachable MySQL server (see
# `crates/emerald-cli/tests/examples.rs` for how the test suite
# provides one via a real testcontainer, mapped to the literal
# `localhost`/`root`/`emerald_demo` connection info used below).
# `active TINYINT(1)` is MySQL's own boolean convention (this plan's
# own Decision log) — bound and read back through `.bind_boolean`/
# `.column_boolean`, not a plain `Int64`. Real, disclosed deviation
# from this plan's own literal Concrete Proof text: `puts` does not
# support a bare `Boolean` argument (verified directly by trying it) —
# printed via `"#{active}"` string interpolation instead, the same
# established idiom every other example in this directory already
# uses for printing a `Boolean` (e.g. `dns_resolution.em`,
# `brotli_roundtrip.em`).

conn: Int64 = Mysql.connect("mysql://root@localhost:3306/emerald_demo")
Mysql.execute_direct(conn, "CREATE TABLE IF NOT EXISTS users (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(255) NOT NULL, active TINYINT(1) NOT NULL)")

insert: Int64 = Mysql.prepare(conn, "INSERT INTO users (name, active) VALUES (?, ?)")
Mysql.bind_string(insert, 1, "Grace")
Mysql.bind_boolean(insert, 2, true)
Mysql.execute(insert)

select: Int64 = Mysql.prepare(conn, "SELECT name, active FROM users WHERE active = ?")
Mysql.bind_boolean(select, 1, true)
cursor: Int64 = Mysql.query(select)
while Mysql.step(cursor) do
  name: String = Mysql.column_string(cursor, 0)
  active: Boolean = Mysql.column_boolean(cursor, 1)
  puts name
  puts "#{active}"
end
Mysql.close(conn)
