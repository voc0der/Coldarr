//! What the templates format values with.

use std::borrow::Borrow;

use askama::{Result, Values};

use crate::diskusage;
use crate::http;
use crate::time::Time;

/// A number of bytes, in whatever way a template has hold of it.
pub trait Bytes {
    fn count(&self) -> i128;
}

impl Bytes for i64 {
    fn count(&self) -> i128 {
        i128::from(*self)
    }
}

impl Bytes for u64 {
    fn count(&self) -> i128 {
        i128::from(*self)
    }
}

impl<T: Bytes> Bytes for &T {
    fn count(&self) -> i128 {
        T::count(self)
    }
}

#[askama::filter_fn]
pub fn gb(bytes: impl Bytes, _: &dyn Values) -> Result<String> {
    Ok(diskusage::gb(bytes.count()))
}

#[askama::filter_fn]
pub fn size(bytes: impl Borrow<u64>, _: &dyn Values) -> Result<String> {
    Ok(diskusage::size(*bytes.borrow()))
}

#[askama::filter_fn]
pub fn pct(percent: impl Borrow<f64>, _: &dyn Values) -> Result<String> {
    Ok(format!("{:.1}%", percent.borrow()))
}

/// One segment of a URL's path.
#[askama::filter_fn]
pub fn segment(text: impl AsRef<str>, _: &dyn Values) -> Result<String> {
    Ok(http::escape_segment(text.as_ref()))
}

/// The inside of a JavaScript string. It's still HTML-escaped after that, as the scripts
/// that need it are in attributes.
#[askama::filter_fn]
pub fn js(text: impl AsRef<str>, _: &dyn Values) -> Result<String> {
    let mut out = String::new();
    for c in text.as_ref().chars() {
        match c {
            '\\' | '\'' | '"' | '`' | '<' | '>' | '&' | '\u{2028}' | '\u{2029}' | '\0'..' ' => {
                out.push_str(&format!("\\u{:04x}", u32::from(c)));
            }
            _ => out.push(c),
        }
    }
    Ok(out)
}

/// A time as the pages show it, to the minute.
#[askama::filter_fn]
pub fn minute(time: &Time, _: &dyn Values) -> Result<String> {
    Ok(time.format_local("%Y-%m-%d %H:%M"))
}
