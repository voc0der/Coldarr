//! Lexical path handling for the paths Coldarr compares as text: tier paths
//! from its settings, and folders as Radarr, Sonarr, Jellyfin and the download clients
//! name them. Nothing here touches the disk.

/// The shortest equivalent path: no repeated or trailing slashes, no `.`, and
/// `..` resolved where it can be. An empty path is `.`.
pub fn clean(path: &str) -> String {
    let rooted = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => match parts.last() {
                Some(&last) if last != ".." => {
                    parts.pop();
                }
                _ if rooted => {}
                _ => parts.push(".."),
            },
            _ => parts.push(part),
        }
    }
    let joined = parts.join("/");
    match (rooted, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".to_string(),
        (false, false) => joined,
    }
}

/// The path without its last element.
pub fn dir(path: &str) -> String {
    match path.rfind('/') {
        Some(i) => clean(&path[..=i]),
        None => ".".to_string(),
    }
}

/// The path's last element.
pub fn base(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_string();
    }
    trimmed[trimmed.rfind('/').map_or(0, |i| i + 1)..].to_string()
}

/// Joins two paths and cleans the result.
pub fn join(a: &str, b: &str) -> String {
    match (a.is_empty(), b.is_empty()) {
        (true, true) => String::new(),
        (true, false) => clean(b),
        (false, true) => clean(a),
        (false, false) => clean(&format!("{a}/{b}")),
    }
}

/// `path` relative to `base` when it is `base` itself (`.`) or inside it.
pub fn inside(base: &str, path: &str) -> Option<String> {
    let (base, path) = (clean(base), clean(path));
    if base == path {
        return Some(".".to_string());
    }
    let rest = if base == "/" {
        path.strip_prefix('/')?
    } else {
        path.strip_prefix(&base)?.strip_prefix('/')?
    };
    Some(rest.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans() {
        for (raw, want) in [
            ("", "."),
            ("/", "/"),
            ("//a//b/", "/a/b"),
            ("/a/./b/../c", "/a/c"),
            ("/../a", "/a"),
            ("a/..", "."),
            ("../a", "../a"),
            ("a/../../b", "../b"),
        ] {
            assert_eq!(clean(raw), want, "{raw}");
        }
    }

    #[test]
    fn splits_and_joins() {
        assert_eq!(dir("/a/b/c.mkv"), "/a/b");
        assert_eq!(dir("/a"), "/");
        assert_eq!(dir("a"), ".");
        assert_eq!(base("/a/b/"), "b");
        assert_eq!(base("/"), "/");
        assert_eq!(base(""), ".");
        assert_eq!(join("/a", "b/../c"), "/a/c");
        assert_eq!(join("", "b"), "b");
        assert_eq!(join("/a/", ""), "/a");
        assert_eq!(join("", ""), "");
    }

    #[test]
    fn inside_only_matches_whole_elements() {
        assert_eq!(inside("/a/b", "/a/b/c/d").as_deref(), Some("c/d"));
        assert_eq!(inside("/a/b", "/a/b/").as_deref(), Some("."));
        assert_eq!(inside("/", "/a").as_deref(), Some("a"));
        assert_eq!(inside("/a/b", "/a/bc"), None);
        assert_eq!(inside("/a/b", "/a"), None);
    }
}
