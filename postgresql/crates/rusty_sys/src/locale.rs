//! Locale handling: categories, locale objects, collation and formatting data.
//!
//! The C locale functions split into two groups. [`setlocale`] and
//! [`localeconv`] operate on process-global state and are not thread-safe;
//! [`Locale`] handles are passed explicitly to the `_l` functions, and
//! [`Locale::set_thread_locale`] installs one for the calling thread only.
//!
//! All strings crossing the boundary are copied into owned Rust values, and
//! every input is checked for interior NUL bytes.

use std::cmp::Ordering;
use std::ffi::{CStr, CString};
use std::io;
use std::marker::PhantomData;
use std::ptr::{NonNull, null, null_mut};

use crate::{CInt, CSize, CVoid};

/// `LC_CTYPE`
const LC_CTYPE: CInt = 0;
/// `LC_NUMERIC`
const LC_NUMERIC: CInt = 1;
/// `LC_TIME`
const LC_TIME: CInt = 2;
/// `LC_COLLATE`
const LC_COLLATE: CInt = 3;
/// `LC_MONETARY`
const LC_MONETARY: CInt = 4;
/// `LC_MESSAGES`
const LC_MESSAGES: CInt = 5;
/// `LC_ALL`
const LC_ALL: CInt = 6;

/// `CODESET`
const CODESET: CInt = 14;
/// `D_T_FMT`
const D_T_FMT: CInt = 131_112;
/// `RADIXCHAR`
const RADIXCHAR: CInt = 65_536;
/// `THOUSEP`
const THOUSEP: CInt = 65_537;
/// `CRNCYSTR`
const CRNCYSTR: CInt = 262_159;

/// `CHAR_MAX`, the value the C locale uses for unset `lconv` fields.
const CHAR_MAX: i8 = i8::MAX;

/// A locale category.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocaleCategory {
    /// Every category (`LC_ALL`).
    All,
    /// String collation (`LC_COLLATE`).
    Collate,
    /// Character classification and encoding (`LC_CTYPE`).
    Ctype,
    /// User-visible messages (`LC_MESSAGES`).
    Messages,
    /// Monetary formatting (`LC_MONETARY`).
    Monetary,
    /// Number formatting (`LC_NUMERIC`).
    Numeric,
    /// Date and time formatting (`LC_TIME`).
    Time,
}

impl LocaleCategory {
    fn as_int(self) -> CInt {
        match self {
            Self::All => LC_ALL,
            Self::Collate => LC_COLLATE,
            Self::Ctype => LC_CTYPE,
            Self::Messages => LC_MESSAGES,
            Self::Monetary => LC_MONETARY,
            Self::Numeric => LC_NUMERIC,
            Self::Time => LC_TIME,
        }
    }

    fn as_mask(self) -> CInt {
        match self {
            Self::All => {
                (1 << LC_CTYPE)
                    | (1 << LC_NUMERIC)
                    | (1 << LC_TIME)
                    | (1 << LC_COLLATE)
                    | (1 << LC_MONETARY)
                    | (1 << LC_MESSAGES)
            }
            other => 1 << other.as_int(),
        }
    }
}

/// A `nl_langinfo` item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LangInfo {
    /// Character encoding name (`CODESET`).
    Codeset,
    /// Preferred date and time format (`D_T_FMT`).
    DateTimeFormat,
    /// Decimal point character (`RADIXCHAR`).
    RadixChar,
    /// Thousands separator (`THOUSEP`).
    ThousandsSep,
    /// Currency symbol (`CRNCYSTR`).
    CurrencySymbol,
}

impl LangInfo {
    fn as_int(self) -> CInt {
        match self {
            Self::Codeset => CODESET,
            Self::DateTimeFormat => D_T_FMT,
            Self::RadixChar => RADIXCHAR,
            Self::ThousandsSep => THOUSEP,
            Self::CurrencySymbol => CRNCYSTR,
        }
    }
}

/// Numeric and monetary formatting data copied out of `struct lconv`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocaleConv {
    /// Decimal point for non-monetary values.
    pub decimal_point: String,
    /// Thousands separator for non-monetary values.
    pub thousands_sep: String,
    /// Grouping of digits for non-monetary values, as raw bytes.
    pub grouping: Vec<u8>,
    /// International currency symbol.
    pub int_curr_symbol: String,
    /// Local currency symbol.
    pub currency_symbol: String,
    /// Decimal point for monetary values.
    pub mon_decimal_point: String,
    /// Thousands separator for monetary values.
    pub mon_thousands_sep: String,
    /// Grouping of digits for monetary values, as raw bytes.
    pub mon_grouping: Vec<u8>,
    /// Sign before a positive monetary value.
    pub positive_sign: String,
    /// Sign before a negative monetary value.
    pub negative_sign: String,
    /// Number of fractional digits for monetary values.
    pub frac_digits: i8,
    /// Number of fractional digits for international monetary values.
    pub int_frac_digits: i8,
}

#[repr(C)]
struct LConv {
    decimal_point: *mut core::ffi::c_char,
    thousands_sep: *mut core::ffi::c_char,
    grouping: *mut core::ffi::c_char,
    int_curr_symbol: *mut core::ffi::c_char,
    currency_symbol: *mut core::ffi::c_char,
    mon_decimal_point: *mut core::ffi::c_char,
    mon_thousands_sep: *mut core::ffi::c_char,
    mon_grouping: *mut core::ffi::c_char,
    positive_sign: *mut core::ffi::c_char,
    negative_sign: *mut core::ffi::c_char,
    int_frac_digits: core::ffi::c_char,
    frac_digits: core::ffi::c_char,
    p_cs_precedes: core::ffi::c_char,
    p_sep_by_space: core::ffi::c_char,
    n_cs_precedes: core::ffi::c_char,
    n_sep_by_space: core::ffi::c_char,
    p_sign_posn: core::ffi::c_char,
    n_sign_posn: core::ffi::c_char,
    int_p_cs_precedes: core::ffi::c_char,
    int_p_sep_by_space: core::ffi::c_char,
    int_n_cs_precedes: core::ffi::c_char,
    int_n_sep_by_space: core::ffi::c_char,
    int_p_sign_posn: core::ffi::c_char,
    int_n_sign_posn: core::ffi::c_char,
}

mod ffi {
    use super::{CInt, CSize, CVoid, LConv};

    unsafe extern "C" {
        pub(super) fn setlocale(
            category: CInt,
            locale: *const core::ffi::c_char,
        ) -> *mut core::ffi::c_char;
        pub(super) fn newlocale(
            mask: CInt,
            locale: *const core::ffi::c_char,
            base: *mut CVoid,
        ) -> *mut CVoid;
        pub(super) fn uselocale(locale: *mut CVoid) -> *mut CVoid;
        pub(super) fn freelocale(locale: *mut CVoid);
        pub(super) fn duplocale(locale: *mut CVoid) -> *mut CVoid;
        pub(super) fn strcoll(a: *const core::ffi::c_char, b: *const core::ffi::c_char) -> CInt;
        pub(super) fn strcoll_l(
            a: *const core::ffi::c_char,
            b: *const core::ffi::c_char,
            locale: *mut CVoid,
        ) -> CInt;
        pub(super) fn strxfrm(
            dest: *mut core::ffi::c_char,
            src: *const core::ffi::c_char,
            n: CSize,
        ) -> CSize;
        pub(super) fn strxfrm_l(
            dest: *mut core::ffi::c_char,
            src: *const core::ffi::c_char,
            n: CSize,
            locale: *mut CVoid,
        ) -> CSize;
        pub(super) fn nl_langinfo(item: CInt) -> *mut core::ffi::c_char;
        pub(super) fn localeconv() -> *mut LConv;
    }
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

fn nul_input() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "string contains an interior NUL",
    )
}

fn c_string(value: &str) -> io::Result<CString> {
    CString::new(value).map_err(|_| nul_input())
}

fn global_locale() -> *mut CVoid {
    usize::MAX as *mut CVoid
}

/// Sets a locale category and returns the resulting locale name.
///
/// `None` only queries the current value. This changes process-global state and
/// is not thread-safe; use [`setlocale_guard`] to restore the previous value, or
/// [`Locale`] for per-thread and per-call locales.
///
/// # Errors
///
/// Returns [`io::ErrorKind::NotFound`] when the locale is not installed and
/// [`io::ErrorKind::InvalidInput`] when the name contains an interior NUL.
pub fn setlocale(category: LocaleCategory, locale: Option<&str>) -> io::Result<String> {
    let name = locale.map(c_string).transpose()?;
    // SAFETY: name is a live NUL-terminated string (or null for a query) and
    // the returned pointer refers to storage owned by libc.
    let ptr = unsafe {
        ffi::setlocale(
            category.as_int(),
            name.as_ref().map_or(null(), |value| value.as_ptr()),
        )
    };
    if ptr.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "locale is not available",
        ));
    }
    // SAFETY: setlocale returned a non-null NUL-terminated string.
    Ok(unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned())
}

/// Restores a locale category to its previous value when dropped.
#[derive(Debug)]
pub struct LocaleRestoreGuard {
    category: LocaleCategory,
    previous: CString,
}

impl Drop for LocaleRestoreGuard {
    fn drop(&mut self) {
        // SAFETY: previous is a live NUL-terminated locale name and category is
        // the one that was changed.
        unsafe {
            ffi::setlocale(self.category.as_int(), self.previous.as_ptr());
        }
    }
}

/// Sets a locale category and returns the new name plus a restoring guard.
///
/// The guard must be dropped on the same thread that called this function,
/// because `setlocale` manipulates process-global state.
pub fn setlocale_guard(
    category: LocaleCategory,
    locale: Option<&str>,
) -> io::Result<(String, LocaleRestoreGuard)> {
    let previous = setlocale(category, None)?;
    let current = setlocale(category, locale)?;
    let previous = CString::new(previous).map_err(|_| nul_input())?;
    Ok((current, LocaleRestoreGuard { category, previous }))
}

/// An owned `locale_t` handle.
///
/// The handle is released with `freelocale` when dropped. It can be used
/// concurrently from several threads, but must outlive every [`LocaleGuard`]
/// created from it.
pub struct Locale {
    raw: NonNull<CVoid>,
}

impl Locale {
    fn from_raw(raw: *mut CVoid) -> io::Result<Self> {
        // SAFETY: callers only pass a handle returned by newlocale/duplocale;
        // a null handle is rejected here.
        NonNull::new(raw).map(|raw| Self { raw }).ok_or_else(|| {
            let err = last_error();
            if err.raw_os_error().unwrap_or(0) == 0 {
                io::Error::new(io::ErrorKind::NotFound, "locale is not available")
            } else {
                err
            }
        })
    }

    /// Creates a locale object for `category` from the named locale.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] for an interior NUL and the
    /// kernel error (usually `ENOENT`) when the locale is not installed.
    pub fn new(category: LocaleCategory, name: &str) -> io::Result<Self> {
        let name = c_string(name)?;
        // SAFETY: name is a live NUL-terminated string and the base handle is
        // null, so a fresh locale object is created.
        let raw = unsafe { ffi::newlocale(category.as_mask(), name.as_ptr(), null_mut()) };
        Self::from_raw(raw)
    }

    /// Creates a locale object from the environment, as `setlocale(category, "")`.
    pub fn from_environment(category: LocaleCategory) -> io::Result<Self> {
        // SAFETY: the empty string is NUL-terminated and the base handle is
        // null, so a fresh locale object is created.
        let raw = unsafe { ffi::newlocale(category.as_mask(), c"".as_ptr(), null_mut()) };
        Self::from_raw(raw)
    }

    /// Creates an independent copy of this locale object.
    pub fn duplicate(&self) -> io::Result<Self> {
        // SAFETY: self.raw is a live locale handle owned by self.
        let raw = unsafe { ffi::duplocale(self.raw.as_ptr()) };
        Self::from_raw(raw)
    }

    /// Installs this locale for the calling thread and returns a guard that
    /// restores the previous thread locale on drop.
    ///
    /// # Errors
    ///
    /// Returns the kernel error when `uselocale` rejects the handle.
    pub fn set_thread_locale(&self) -> io::Result<LocaleGuard<'_>> {
        // SAFETY: self.raw is a live locale handle and the returned previous
        // handle (possibly LC_GLOBAL_LOCALE) is restored by the guard.
        let previous = unsafe { ffi::uselocale(self.raw.as_ptr()) };
        if previous.is_null() {
            return Err(last_error());
        }
        Ok(LocaleGuard {
            previous,
            _locale: PhantomData,
        })
    }
}

impl Drop for Locale {
    fn drop(&mut self) {
        // SAFETY: self owns this handle and releases it exactly once.
        unsafe {
            ffi::freelocale(self.raw.as_ptr());
        }
    }
}

/// Restores the calling thread's previous locale when dropped.
///
/// The guard borrows the [`Locale`] it was created from, so that locale cannot
/// be freed while the thread still uses it.
pub struct LocaleGuard<'a> {
    previous: *mut CVoid,
    _locale: PhantomData<&'a Locale>,
}

impl Drop for LocaleGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: previous is the handle returned by uselocale when the guard
        // was created; it is either LC_GLOBAL_LOCALE or a live locale_t, and
        // the borrowed Locale outlives this guard.
        unsafe {
            ffi::uselocale(self.previous);
        }
    }
}

/// Whether the calling thread uses the process-global locale.
///
/// Returns `false` after [`Locale::set_thread_locale`] has installed a
/// thread-local locale.
pub fn thread_locale_is_global() -> bool {
    // SAFETY: a null argument only queries the current thread locale.
    let current = unsafe { ffi::uselocale(null_mut()) };
    current == global_locale()
}

/// Compares two strings with the current locale.
///
/// # Errors
///
/// Returns [`io::ErrorKind::InvalidInput`] when either string contains an
/// interior NUL.
pub fn strcoll(a: &str, b: &str) -> io::Result<Ordering> {
    let a = c_string(a)?;
    let b = c_string(b)?;
    // SAFETY: both are live NUL-terminated strings.
    let rc = unsafe { ffi::strcoll(a.as_ptr(), b.as_ptr()) };
    Ok(ordering(rc))
}

/// Compares two strings with the collation of `locale`.
pub fn strcoll_l(a: &str, b: &str, locale: &Locale) -> io::Result<Ordering> {
    let a = c_string(a)?;
    let b = c_string(b)?;
    // SAFETY: both strings are NUL-terminated and locale.raw is a live handle.
    let rc = unsafe { ffi::strcoll_l(a.as_ptr(), b.as_ptr(), locale.raw.as_ptr()) };
    Ok(ordering(rc))
}

fn ordering(rc: CInt) -> Ordering {
    rc.cmp(&0)
}

fn transform(value: &str, locale: Option<&Locale>) -> io::Result<Vec<u8>> {
    let source = c_string(value)?;
    // A concurrent setlocale could change the required size between the
    // measuring and the filling call; retry a bounded number of times.
    for _ in 0..8 {
        // SAFETY: a null destination with size zero only asks for the length,
        // and source is a live NUL-terminated string.
        let needed = unsafe {
            match locale {
                Some(locale) => ffi::strxfrm_l(null_mut(), source.as_ptr(), 0, locale.raw.as_ptr()),
                None => ffi::strxfrm(null_mut(), source.as_ptr(), 0),
            }
        };
        let mut key = vec![0u8; needed + 1];
        // SAFETY: key is writable for key.len() bytes and source is a live
        // NUL-terminated string.
        let written = unsafe {
            match locale {
                Some(locale) => ffi::strxfrm_l(
                    key.as_mut_ptr().cast(),
                    source.as_ptr(),
                    key.len(),
                    locale.raw.as_ptr(),
                ),
                None => ffi::strxfrm(key.as_mut_ptr().cast(), source.as_ptr(), key.len()),
            }
        };
        if written <= needed {
            key.truncate(written);
            return Ok(key);
        }
    }
    Err(io::Error::other(
        "locale changed while computing the collation key",
    ))
}

/// Computes a collation key with the current locale.
///
/// Keys compare with [`Ordering`] exactly like [`strcoll`] compares the
/// original strings.
pub fn strxfrm(value: &str) -> io::Result<Vec<u8>> {
    transform(value, None)
}

/// Computes a collation key with the collation of `locale`.
pub fn strxfrm_l(value: &str, locale: &Locale) -> io::Result<Vec<u8>> {
    transform(value, Some(locale))
}

/// Returns a locale-dependent string such as the character encoding name.
///
/// # Errors
///
/// Returns [`io::ErrorKind::InvalidData`] when the C library has no value for
/// the requested item.
pub fn nl_langinfo(item: LangInfo) -> io::Result<String> {
    // SAFETY: nl_langinfo returns a pointer to static NUL-terminated storage.
    let ptr = unsafe { ffi::nl_langinfo(item.as_int()) };
    if ptr.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "nl_langinfo returned no value",
        ));
    }
    // SAFETY: the pointer is non-null and NUL-terminated.
    Ok(unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned())
}

fn lconv_string(ptr: *const core::ffi::c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    // SAFETY: lconv string fields are NUL-terminated per POSIX.
    unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned()
}

fn lconv_bytes(ptr: *const core::ffi::c_char) -> Vec<u8> {
    if ptr.is_null() {
        return Vec::new();
    }
    // SAFETY: lconv string fields are NUL-terminated per POSIX.
    unsafe { CStr::from_ptr(ptr) }.to_bytes().to_vec()
}

/// Returns the numeric and monetary formatting data of the current locale.
///
/// Like the C function, the result is a snapshot of process-global state; the
/// returned struct is fully owned and remains valid if the locale changes.
pub fn localeconv() -> LocaleConv {
    // SAFETY: localeconv returns a pointer to a static lconv (never null in
    // practice); all fields are copied out before returning.
    let raw = unsafe { ffi::localeconv() };
    if raw.is_null() {
        return LocaleConv::default();
    }
    // SAFETY: raw is non-null and points to a valid lconv for the duration of
    // this function.
    let conv = unsafe { &*raw };
    LocaleConv {
        decimal_point: lconv_string(conv.decimal_point),
        thousands_sep: lconv_string(conv.thousands_sep),
        grouping: lconv_bytes(conv.grouping),
        int_curr_symbol: lconv_string(conv.int_curr_symbol),
        currency_symbol: lconv_string(conv.currency_symbol),
        mon_decimal_point: lconv_string(conv.mon_decimal_point),
        mon_thousands_sep: lconv_string(conv.mon_thousands_sep),
        mon_grouping: lconv_bytes(conv.mon_grouping),
        positive_sign: lconv_string(conv.positive_sign),
        negative_sign: lconv_string(conv.negative_sign),
        frac_digits: conv.frac_digits as i32 as i8,
        int_frac_digits: conv.int_frac_digits as i32 as i8,
    }
}

/// The `CHAR_MAX` marker reported for unset `lconv` fields.
pub const LOCALE_CONV_UNSET: i8 = CHAR_MAX;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};

    static LOCALE_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock_locale() -> MutexGuard<'static, ()> {
        LOCALE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn setlocale_selects_c_locale() {
        let _lock = lock_locale();
        let (value, guard) = setlocale_guard(LocaleCategory::All, Some("C")).unwrap();
        assert_eq!(value, "C");
        assert_eq!(setlocale(LocaleCategory::All, None).unwrap(), "C");
        drop(guard);
    }

    #[test]
    fn setlocale_guard_restores_previous() {
        let _lock = lock_locale();
        let original = setlocale(LocaleCategory::Collate, None).unwrap();
        {
            let (_value, _guard) = setlocale_guard(LocaleCategory::Collate, Some("C")).unwrap();
            assert_eq!(setlocale(LocaleCategory::Collate, None).unwrap(), "C");
        }
        assert_eq!(setlocale(LocaleCategory::Collate, None).unwrap(), original);
    }

    #[test]
    fn strcoll_orders_in_c_locale() {
        let _lock = lock_locale();
        let (_value, _guard) = setlocale_guard(LocaleCategory::All, Some("C")).unwrap();
        assert_eq!(strcoll("apple", "banana").unwrap(), Ordering::Less);
        assert_eq!(strcoll("banana", "apple").unwrap(), Ordering::Greater);
        assert_eq!(strcoll("same", "same").unwrap(), Ordering::Equal);
    }

    #[test]
    fn strxfrm_key_matches_strcoll() {
        let _lock = lock_locale();
        let (_value, _guard) = setlocale_guard(LocaleCategory::All, Some("C")).unwrap();
        for (a, b) in [
            ("apple", "banana"),
            ("banana", "apple"),
            ("a", "ab"),
            ("z", "a"),
            ("x", "x"),
        ] {
            let key_a = strxfrm(a).unwrap();
            let key_b = strxfrm(b).unwrap();
            assert_eq!(key_a.cmp(&key_b), strcoll(a, b).unwrap(), "{a} vs {b}");
        }
    }

    #[test]
    fn locale_specific_collation_matches_global() {
        let _lock = lock_locale();
        let (_value, _guard) = setlocale_guard(LocaleCategory::All, Some("C")).unwrap();
        let locale = Locale::new(LocaleCategory::All, "C").unwrap();
        for (a, b) in [("a", "b"), ("b", "a"), ("ab", "a")] {
            assert_eq!(strcoll_l(a, b, &locale).unwrap(), strcoll(a, b).unwrap());
            assert_eq!(strxfrm_l(a, &locale).unwrap(), strxfrm(a).unwrap());
        }
    }

    #[test]
    fn locale_handles_for_c_and_utf8() {
        let c_locale = Locale::new(LocaleCategory::All, "C").unwrap();
        let copy = c_locale.duplicate().unwrap();
        assert_eq!(strcoll_l("a", "b", &copy).unwrap(), Ordering::Less);
        drop(copy);
        let from_env = Locale::from_environment(LocaleCategory::Ctype).unwrap();
        drop(from_env);

        // A UTF-8 locale is optional; try common names and skip if none exists.
        for name in ["C.UTF-8", "en_US.UTF-8", "en_US.utf8"] {
            if let Ok(locale) = Locale::new(LocaleCategory::All, name) {
                assert_eq!(strcoll_l("a", "b", &locale).unwrap(), Ordering::Less);
                break;
            }
        }
    }

    #[test]
    fn thread_local_guard_restores() {
        assert!(thread_locale_is_global());
        let locale = Locale::new(LocaleCategory::All, "C").unwrap();
        {
            let _guard = locale.set_thread_locale().unwrap();
            assert!(!thread_locale_is_global());
        }
        assert!(thread_locale_is_global());
    }

    #[test]
    fn interior_nul_is_rejected() {
        assert!(setlocale(LocaleCategory::All, Some("C\0x")).is_err());
        assert!(Locale::new(LocaleCategory::All, "C\0x").is_err());
        assert!(strcoll("a\0b", "a").is_err());
        assert!(strcoll_l("a", "b\0c", &Locale::new(LocaleCategory::All, "C").unwrap()).is_err());
        assert!(strxfrm("a\0b").is_err());
    }

    #[test]
    fn nl_langinfo_reports_codeset() {
        let _lock = lock_locale();
        let (_value, _guard) = setlocale_guard(LocaleCategory::All, Some("C")).unwrap();
        let codeset = nl_langinfo(LangInfo::Codeset).unwrap();
        assert!(!codeset.is_empty());
        assert_eq!(nl_langinfo(LangInfo::RadixChar).unwrap(), ".");
    }

    #[test]
    fn localeconv_reports_radix_character() {
        let _lock = lock_locale();
        let (_value, _guard) = setlocale_guard(LocaleCategory::All, Some("C")).unwrap();
        let conv = localeconv();
        assert_eq!(conv.decimal_point, ".");
        assert!(conv.thousands_sep.is_empty());
        assert!(conv.grouping.is_empty());
        assert!(conv.currency_symbol.is_empty());
        assert_eq!(conv.frac_digits, LOCALE_CONV_UNSET);
    }
}
