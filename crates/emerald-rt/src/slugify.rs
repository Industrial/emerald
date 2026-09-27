//! Plan 157 (Slugify & Text Sanitization) — `String.slugify(self):
//! String`, wrapping the `slug` crate's single public function,
//! `slugify(s)`. Output is always plain ASCII (`[a-z0-9-]` only), so
//! unlike `unicode.rs`'s functions there is no lossy-decode contract
//! to disclose on the return value — only the input needs the usual
//! `from_utf8_lossy` policy (see `unicode.rs`'s own module doc for why
//! that policy exists at all).

use std::os::raw::c_char;

/// `String.slugify(self): String`.
///
/// # Safety
/// `s`, if non-null, must point to a valid, NUL-terminated C string.
pub unsafe fn string_slugify(s: *const c_char) -> *const c_char {
  let decoded = if s.is_null() {
    String::new()
  } else {
    String::from_utf8_lossy(std::ffi::CStr::from_ptr(s).to_bytes()).into_owned()
  };
  crate::alloc_and_copy_str(&slug::slugify(decoded))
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
  fn collapses_punctuation_and_whitespace_runs() {
    unsafe {
      assert_eq!(
        cstr(string_slugify(c("Hello World!").as_ptr())),
        "hello-world"
      );
    }
  }

  #[test]
  fn trims_leading_and_trailing_separators() {
    unsafe {
      assert_eq!(
        cstr(string_slugify(c("  Rust & Emerald  ").as_ptr())),
        "rust-emerald"
      );
    }
  }

  #[test]
  fn transliterates_accented_latin_characters_to_ascii() {
    unsafe {
      assert_eq!(
        cstr(string_slugify(c("Café Münchën").as_ptr())),
        "cafe-munchen"
      );
    }
  }
}
