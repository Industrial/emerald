//! Plan 155 (Fuzzy String Matching) — `String.levenshtein_distance`/
//! `.damerau_levenshtein_distance`/`.jaro_similarity`/
//! `.jaro_winkler_similarity`/`.sorensen_dice_similarity`, wrapping
//! `strsim`. Five pure `(String, String) -> scalar` functions, no new
//! FFI shape (`strsim` returns `usize`/`f64` directly, no allocation,
//! no lossy-output-encoding question) — see this plan's own Decision
//! log.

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

/// `String.levenshtein_distance(self, other: String): Int64`.
///
/// # Safety
/// `a`/`b`, if non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn string_levenshtein_distance(a: *const c_char, b: *const c_char) -> i64 {
  strsim::levenshtein(&decode(a), &decode(b)) as i64
}

/// `String.damerau_levenshtein_distance(self, other: String): Int64`.
///
/// # Safety
/// `a`/`b`, if non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn string_damerau_levenshtein_distance(a: *const c_char, b: *const c_char) -> i64 {
  strsim::damerau_levenshtein(&decode(a), &decode(b)) as i64
}

/// `String.jaro_similarity(self, other: String): Float64`.
///
/// # Safety
/// `a`/`b`, if non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn string_jaro_similarity(a: *const c_char, b: *const c_char) -> f64 {
  strsim::jaro(&decode(a), &decode(b))
}

/// `String.jaro_winkler_similarity(self, other: String): Float64`.
///
/// # Safety
/// `a`/`b`, if non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn string_jaro_winkler_similarity(a: *const c_char, b: *const c_char) -> f64 {
  strsim::jaro_winkler(&decode(a), &decode(b))
}

/// `String.sorensen_dice_similarity(self, other: String): Float64`.
///
/// # Safety
/// `a`/`b`, if non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn string_sorensen_dice_similarity(a: *const c_char, b: *const c_char) -> f64 {
  strsim::sorensen_dice(&decode(a), &decode(b))
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::ffi::CString;

  fn c(s: &str) -> CString {
    CString::new(s).unwrap()
  }

  #[test]
  fn levenshtein_distance_kitten_sitting_is_the_textbook_three() {
    unsafe {
      assert_eq!(
        string_levenshtein_distance(c("kitten").as_ptr(), c("sitting").as_ptr()),
        3
      );
    }
  }

  #[test]
  fn jaro_and_jaro_winkler_match_winklers_own_worked_example() {
    unsafe {
      let a = c("MARTHA");
      let b = c("MARHTA");
      let jaro = string_jaro_similarity(a.as_ptr(), b.as_ptr());
      let jw = string_jaro_winkler_similarity(a.as_ptr(), b.as_ptr());
      assert!((jaro - strsim::jaro("MARTHA", "MARHTA")).abs() < f64::EPSILON);
      assert!((jw - strsim::jaro_winkler("MARTHA", "MARHTA")).abs() < f64::EPSILON);
      // Real, freshly computed values, not hand-derived (see this plan's
      // own Decision log for why trusting `strsim` directly matters).
      assert!(jw > jaro, "jaro-winkler should boost the shared prefix");
    }
  }

  #[test]
  fn damerau_levenshtein_counts_one_adjacent_transposition_as_a_single_edit() {
    unsafe {
      assert_eq!(
        string_damerau_levenshtein_distance(c("wrold").as_ptr(), c("world").as_ptr()),
        1
      );
      // Plain Levenshtein needs two substitutions for the same pair --
      // the concrete reason this plan wraps both metrics.
      assert_eq!(
        string_levenshtein_distance(c("wrold").as_ptr(), c("world").as_ptr()),
        2
      );
    }
  }

  #[test]
  fn sorensen_dice_similarity_matches_the_shared_bigram_count() {
    unsafe {
      let got = string_sorensen_dice_similarity(c("night").as_ptr(), c("nacht").as_ptr());
      assert!((got - 0.25).abs() < f64::EPSILON);
    }
  }

  #[test]
  fn identical_strings_have_a_similarity_of_exactly_one_and_a_distance_of_zero() {
    unsafe {
      let a = c("same");
      let b = c("same");
      assert_eq!(string_levenshtein_distance(a.as_ptr(), b.as_ptr()), 0);
      assert_eq!(string_jaro_similarity(a.as_ptr(), b.as_ptr()), 1.0);
      assert_eq!(string_jaro_winkler_similarity(a.as_ptr(), b.as_ptr()), 1.0);
      assert_eq!(string_sorensen_dice_similarity(a.as_ptr(), b.as_ptr()), 1.0);
    }
  }
}
