//! Environment variables, which override stored settings throughout Coldarr.

use std::time::Duration;

use crate::time::parse_duration;

/// The variable's value, if it is set and valid UTF-8.
pub fn lookup(name: &str) -> Option<String> {
    #[cfg(test)]
    if let Some(value) = testing::overridden(name) {
        return value;
    }
    std::env::var(name).ok()
}

/// The variable's value, empty when it isn't set.
pub fn get(name: &str) -> String {
    lookup(name).unwrap_or_default()
}

/// The first of `names` that is set to something.
pub fn first(names: &[&str]) -> String {
    names
        .iter()
        .map(|name| get(name))
        .find(|v| !v.is_empty())
        .unwrap_or_default()
}

/// Replaces `value` with the variable's duration ("5s", "6h"), if it has a usable one.
pub fn override_duration(value: &mut Duration, name: &str) {
    let set = lookup(name).and_then(|v| parse_duration(&v));
    if let Some(duration) = set.filter(|d| !d.is_zero()) {
        *value = duration;
    }
}

/// Reads a boolean as Coldarr's settings spell them: 1/0, t/f, true/false.
pub fn parse_bool(s: &str) -> Option<bool> {
    match s {
        "1" | "t" | "T" | "true" | "TRUE" | "True" => Some(true),
        "0" | "f" | "F" | "false" | "FALSE" | "False" => Some(false),
        _ => None,
    }
}

/// Per-thread variables for tests: the real environment is shared by every test
/// running in the process.
#[cfg(test)]
pub mod testing {
    use std::cell::RefCell;
    use std::collections::HashMap;

    thread_local! {
        static VARS: RefCell<HashMap<String, Option<String>>> = RefCell::default();
    }

    pub fn overridden(name: &str) -> Option<Option<String>> {
        VARS.with_borrow(|vars| vars.get(name).cloned())
    }

    /// Sets a variable for the rest of this test's thread.
    pub fn set(name: &str, value: &str) {
        VARS.with_borrow_mut(|vars| vars.insert(name.into(), Some(value.into())));
    }

    pub fn unset(name: &str) {
        VARS.with_borrow_mut(|vars| vars.insert(name.into(), None));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_first_one_set() {
        testing::set("COLDARR_TEST_A", "");
        testing::set("COLDARR_TEST_B", "b");
        assert_eq!(first(&["COLDARR_TEST_A", "COLDARR_TEST_B"]), "b");
        testing::unset("COLDARR_TEST_B");
        assert_eq!(first(&["COLDARR_TEST_A", "COLDARR_TEST_B"]), "");
        assert!(lookup("PATH").is_some());
    }

    #[test]
    fn booleans() {
        assert_eq!(parse_bool("True"), Some(true));
        assert_eq!(parse_bool("0"), Some(false));
        assert_eq!(parse_bool("yes"), None);
    }
}
