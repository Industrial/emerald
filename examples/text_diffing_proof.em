# Plan 156 (Text Diffing) — `String.diff_lines`/`.diff_words`,
# wrapping `similar`'s `TextDiff`. The `-`/`+`/` ` rendering convention
# is copied directly from `similar`'s own README example (see this
# plan's own Decision log). `.diff_ratio` also ships but has no
# asserted numeric value here — its exact value is pinned down by this
# plan's own Rust-side tests against `similar`'s freshly computed
# value directly, not hand-verified in this example.

before: String = "line one\nline two\nline three\n"
after: String = "line one\nline TWO\nline three\n"
puts before.diff_lines(after)

a: String = "hello"
b: String = "world"
puts a.diff_words(b)
