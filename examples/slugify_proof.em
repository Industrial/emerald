# Plan 157 (Slugify & Text Sanitization) — `String.slugify(self):
# String`, wrapping the `slug` crate (0.1.6). Lowercase, hyphen-
# separated, URL-/filename-safe output only — `slug`'s entire public
# API is the one `slugify(s)` function, so this plan's own FFI shape
# is correspondingly small (see this plan's own Decision log).
#
# One real, disclosed grammar finding from this plan's own execution,
# not assumed from the plan's own prose: `puts <expr>.method` does not
# parse when `<expr>` is a bare string literal directly (a parenless
# `puts` command-call argument doesn't admit postfix method-chaining
# onto a literal) — every other example in this codebase already works
# around this by naming the receiver first (`examples/unicode_
# normalization_segmentation_proof.em`'s own `decomposed.nfc`, never a
# literal chain), so this example does the same. Output is unchanged
# from the plan's own Concrete Proof.

a: String = "Hello World!"
b: String = "  Rust & Emerald  "
c: String = "Café Münchën"
puts a.slugify
puts b.slugify
puts c.slugify
