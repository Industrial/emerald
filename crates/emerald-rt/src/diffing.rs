//! Plan 156 (Text Diffing) — `String.diff_lines`/`.diff_words`/
//! `.diff_ratio`, wrapping `similar`'s `TextDiff`. The `-`/`+`/` `
//! rendering convention is copied directly from `similar`'s own
//! README example, not invented here — see this plan's own Decision
//! log.

use similar::{ChangeTag, TextDiff};
use std::fmt::Write as _;
use std::os::raw::c_char;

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

fn render(diff: &TextDiff<str>) -> String {
  let mut out = String::new();
  for change in diff.iter_all_changes() {
    let sign = match change.tag() {
      ChangeTag::Delete => "-",
      ChangeTag::Insert => "+",
      ChangeTag::Equal => " ",
    };
    let _ = write!(out, "{sign}{change}");
  }
  out
}

/// `String.diff_lines(self, other: String): String`.
///
/// # Safety
/// `a`/`b`, if non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn string_diff_lines(a: *const c_char, b: *const c_char) -> *const c_char {
  let (a, b) = (decode(a), decode(b));
  let diff = TextDiff::from_lines(a.as_str(), b.as_str());
  crate::alloc_and_copy_str(&render(&diff))
}

/// `String.diff_words(self, other: String): String`.
///
/// # Safety
/// `a`/`b`, if non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn string_diff_words(a: *const c_char, b: *const c_char) -> *const c_char {
  let (a, b) = (decode(a), decode(b));
  let diff = TextDiff::from_words(a.as_str(), b.as_str());
  crate::alloc_and_copy_str(&render(&diff))
}

/// `String.diff_ratio(self, other: String): Float64` — `similar`'s own
/// `TextDiff::ratio()` (Python `difflib.SequenceMatcher.ratio()`-
/// equivalent similarity score), never hand-verified numerically in
/// this plan's own Concrete Proof — see this plan's own Decision log.
///
/// # Safety
/// `a`/`b`, if non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn string_diff_ratio(a: *const c_char, b: *const c_char) -> f64 {
  let (a, b) = (decode(a), decode(b));
  TextDiff::from_lines(a.as_str(), b.as_str()).ratio() as f64
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::ffi::CString;

  fn c(s: &str) -> CString {
    CString::new(s).unwrap()
  }

  unsafe fn cstr(p: *const c_char) -> String {
    std::ffi::CStr::from_ptr(p).to_str().unwrap().to_string()
  }

  #[test]
  fn diff_lines_marks_the_one_changed_line_and_leaves_the_rest_as_context() {
    unsafe {
      let before = c("line one\nline two\nline three\n");
      let after = c("line one\nline TWO\nline three\n");
      let out = cstr(string_diff_lines(before.as_ptr(), after.as_ptr()));
      assert_eq!(out, " line one\n-line two\n+line TWO\n line three\n");
    }
  }

  #[test]
  fn diff_words_on_disjoint_single_tokens_is_one_delete_one_insert() {
    unsafe {
      let a = c("hello");
      let b = c("world");
      let out = cstr(string_diff_words(a.as_ptr(), b.as_ptr()));
      // Real, disclosed finding against this plan's own prose: `similar`
      // groups word-level changes by line internally, so even a single-
      // word, no-trailing-newline input renders with a `\n` after each
      // change (confirmed against `similar`'s own freshly computed
      // output, not assumed) — matching the compiled-binary proof this
      // plan's own example verifies end to end.
      assert_eq!(out, "-hello\n+world\n");
    }
  }

  #[test]
  fn diff_ratio_matches_similars_own_freshly_computed_value() {
    unsafe {
      let before = c("line one\nline two\nline three\n");
      let after = c("line one\nline TWO\nline three\n");
      let expected = TextDiff::from_lines(
        "line one\nline two\nline three\n",
        "line one\nline TWO\nline three\n",
      )
      .ratio();
      let got = string_diff_ratio(before.as_ptr(), after.as_ptr());
      assert!((got - expected as f64).abs() < f64::EPSILON);
    }
  }

  #[test]
  fn identical_inputs_have_a_ratio_of_exactly_one() {
    unsafe {
      let a = c("same text\n");
      let b = c("same text\n");
      assert_eq!(string_diff_ratio(a.as_ptr(), b.as_ptr()), 1.0);
    }
  }
}
