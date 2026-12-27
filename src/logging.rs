//! Coldarr's log output: timestamped lines on stderr.

use std::fmt::Arguments;
use std::io::Write as _;

/// Writes one timestamped line to stderr. Use it through [`logf!`].
pub fn write(args: Arguments<'_>) {
    let now = jiff::ZonedDateTime::now().strftime("%Y/%m/%d %H:%M:%S");
    let line = format!("{now} {args}\n");
    #[cfg(test)]
    capture::record(&line);
    // A closed stderr is no reason to stop working.
    let _ = std::io::stderr().lock().write_all(line.as_bytes());
}

/// Logs a formatted line, as `format!` would build it.
#[macro_export]
macro_rules! logf {
    ($($arg:tt)*) => { $crate::logging::write(format_args!($($arg)*)) };
}

/// What tests see of the log: every line logged since the process started,
/// from any thread. Tests run in parallel, so look for a line only your test
/// could have written.
#[cfg(test)]
pub mod capture {
    use std::sync::Mutex;

    static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

    pub fn record(line: &str) {
        LINES.lock().unwrap().push(line.to_string());
    }

    pub fn count(needle: &str) -> usize {
        LINES
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.contains(needle))
            .count()
    }

    pub fn contains(needle: &str) -> bool {
        count(needle) > 0
    }
}
