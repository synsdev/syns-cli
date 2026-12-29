//! The paths `syns watch` and a webhook take (work/roadmap-122-webhooks
//! FEATURE_SPEC § 5.1): a PATH with no `*` covers that file, or that
//! folder and everything under it, every other character ordinary; one
//! with a `*` is a pattern over whole file paths, as `syns glob` reads
//! `*` and `**`, and keeps that plain meaning too.

use globset::{GlobBuilder, GlobMatcher};

use crate::errors::CliError;
use crate::repo::folder::lies_under;

/// One PATH as the address serves it, its patterns compiled.
#[derive(Debug, Clone)]
pub struct WatchedPath {
    plain: String,
    patterns: Vec<GlobMatcher>,
}

impl WatchedPath {
    /// `path` with no trailing `/`, compiled where it holds a `*`.
    pub fn of(path: String) -> Result<WatchedPath, CliError> {
        let mut patterns = Vec::new();
        if path.contains('*') {
            patterns.push(compiled(&path)?);
            // A last segment naming no `*` covers what lies under it, as
            // a plain path does.
            if !path.rsplit('/').next().is_some_and(|s| s.contains('*')) {
                patterns.push(compiled(&format!("{path}/**"))?);
            }
        }
        Ok(WatchedPath {
            plain: path,
            patterns,
        })
    }

    pub fn covers(&self, path: &str) -> bool {
        path == self.plain
            || lies_under(path, &self.plain)
            || (!self.patterns.is_empty() && {
                let path = with_no_backslash(path);
                self.patterns.iter().any(|p| p.is_match(&path))
            })
    }
}

/// `\` as NUL, which no path holds: on Windows the matcher reads a `\` of a
/// path as `/`, and here it is an ordinary character of a name.
fn with_no_backslash(path: &str) -> String {
    path.replace('\\', "\0")
}

/// `pattern` with every special character but `*` ordinary.
fn compiled(pattern: &str) -> Result<GlobMatcher, CliError> {
    let mut escaped = String::with_capacity(pattern.len());
    for c in with_no_backslash(pattern).chars() {
        if matches!(c, '?' | '[' | ']' | '{' | '}') {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    GlobBuilder::new(&escaped)
        .literal_separator(true)
        // Off by default on Windows.
        .backslash_escape(true)
        .build()
        .map(|glob| glob.compile_matcher())
        .map_err(|e| CliError::BadPattern {
            message: format!("invalid pattern {pattern}: {e}"),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::glob::compile_whole_path;
    use serde_json::Value;

    /// The cases the server's own matcher answers alike.
    const CASES: &str = include_str!("../../tests/fixtures/watch-patterns.json");

    fn strings(value: &Value) -> Vec<&str> {
        value
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default()
    }

    fn cases() -> Vec<Value> {
        let fixture: Value = serde_json::from_str(CASES).unwrap();
        fixture["paths"].as_array().unwrap().clone()
    }

    #[test]
    fn the_shared_cases_are_covered_as_the_server_covers_them() {
        for case in cases() {
            let path = case["path"].as_str().unwrap();
            let watched = WatchedPath::of(path.trim_end_matches('/').to_string()).unwrap();
            for file in strings(&case["matches"]) {
                assert!(watched.covers(file), "{path} covers {file}");
            }
            for file in strings(&case["misses"]) {
                assert!(!watched.covers(file), "{path} leaves out {file}");
            }
        }
    }

    // `syns glob` lists the same files, but for those each case names.
    #[test]
    fn glob_reads_the_same_patterns_alike_but_for_the_cases_marked() {
        for case in cases() {
            let path = case["path"].as_str().unwrap();
            if !path.contains('*') || case["globMisses"] == "other" {
                continue;
            }
            let glob = compile_whole_path(path).unwrap();
            let left_out = strings(&case["globMisses"]);
            for file in strings(&case["matches"]) {
                assert_eq!(
                    glob.is_match(file),
                    !left_out.contains(&file),
                    "{path} on {file}"
                );
            }
            for file in strings(&case["misses"]) {
                assert!(!glob.is_match(file), "{path} on {file}");
            }
        }
    }
}
