//! The `known_hosts` database.
//!
//! Entries are read from both `%APPDATA%\myterm\known_hosts` and the
//! user's `~/.ssh/known_hosts`, so keys accepted here are understood by the
//! OpenSSH tools (and vice versa). New approvals are written to ours.

use std::path::PathBuf;
use std::sync::Mutex;

use anyhow::{Context, Result};
use russh::keys::{parse_public_key_base64, PublicKey};

use crate::config::known_hosts_path;

/// Result of comparing a presented key against the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// The host is not in the database yet.
    Unknown,
    /// A key of the same algorithm matches.
    Trusted,
    /// The host is known but the key changed (possible man-in-the-middle).
    Changed { recorded: PublicKey },
}

/// Every file we consult, most trusted first.
pub fn files() -> Vec<PathBuf> {
    let mut out = vec![known_hosts_path()];
    if let Some(home) = dirs::home_dir() {
        out.push(home.join(".ssh").join("known_hosts"));
    }
    out
}

/// The host pattern OpenSSH would use for this endpoint.
pub fn pattern(host: &str, port: u16) -> String {
    if port == 22 {
        host.to_string()
    } else {
        format!("[{host}]:{port}")
    }
}

/// Keys recorded for `host:port` (any algorithm).
pub fn lookup(host: &str, port: u16) -> Vec<PublicKey> {
    let target = pattern(host, port);
    let mut keys = Vec::new();
    for path in files() {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut parts = line.split_whitespace();
            let (Some(hosts), Some(algo), Some(blob)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            if hosts.starts_with('|') {
                if !hashed_matches(hosts, &target) {
                    continue;
                }
            } else if !matches_pattern(hosts, &target) {
                continue;
            }
            if let Ok(key) = parse_public_key_base64(blob) {
                if key.algorithm().as_str() == algo {
                    keys.push(key);
                }
            }
        }
    }
    keys
}

/// Match an OpenSSH hashed host entry (`|1|salt|hash`).
///
/// The salt and digest are base64 of the HMAC-SHA1 of the host pattern with
/// the salt as key. Skipping these entries made a host that only existed in
/// hashed form look unknown on every connection.
fn hashed_matches(entry: &str, target: &str) -> bool {
    use base64::Engine as _;
    use hmac::{KeyInit, Mac};
    let rest = entry.strip_prefix("|1|").unwrap_or("");
    let Some((salt, digest)) = rest.split_once('|') else {
        return false;
    };
    let Ok(salt) = base64::engine::general_purpose::STANDARD.decode(salt) else {
        return false;
    };
    let Ok(expected) = base64::engine::general_purpose::STANDARD.decode(digest) else {
        return false;
    };
    let Ok(mut mac) = hmac::Hmac::<sha1::Sha1>::new_from_slice(&salt) else {
        return false;
    };
    mac.update(target.as_bytes());
    let actual = mac.finalize().into_bytes();
    subtle::ConstantTimeEq::ct_eq(actual.as_slice(), expected.as_slice()).into()
}

/// OpenSSH `known_hosts` matching: a comma separated list where an entry with
/// a leading `!` excludes the host, and any other match includes it.
fn matches_pattern(patterns: &str, target: &str) -> bool {
    let mut matched = false;
    for entry in patterns.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        if let Some(negative) = entry.strip_prefix('!') {
            if pattern_hit(negative, target) {
                return false;
            }
        } else if pattern_hit(entry, target) {
            matched = true;
        }
    }
    matched
}

fn pattern_hit(pattern: &str, target: &str) -> bool {
    if pattern.contains('*') || pattern.contains('?') {
        glob_match(pattern, target)
    } else {
        pattern.eq_ignore_ascii_case(target)
    }
}

/// Small `*`/`?` matcher for `known_hosts` wildcards.
fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi].to_ascii_lowercase() == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = pi;
            mark = ti;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Compare a presented key with the database.
pub fn check(host: &str, port: u16, key: &PublicKey) -> Status {
    let recorded = lookup(host, port);
    let same_algo = recorded
        .iter()
        .filter(|k| k.algorithm() == key.algorithm())
        .collect::<Vec<_>>();
    if same_algo.is_empty() {
        // A different algorithm may still be known; treat the new one as unknown.
        return Status::Unknown;
    }
    if same_algo.iter().any(|k| *k == key) {
        Status::Trusted
    } else {
        Status::Changed {
            recorded: (*same_algo[0]).clone(),
        }
    }
}

/// One read/modify/write at a time. Two simultaneous approvals used to race
/// and one could erase the other's line.
static TRUST_LOCK: Mutex<()> = Mutex::new(());

/// Read our own database. Only a missing file is an empty database; a read
/// error must not be treated as "no hosts" or the rewrite would erase them.
fn read_own_database(path: &std::path::Path) -> Result<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(err) => Err(err).with_context(|| format!("reading {}", path.display())),
    }
}

/// Append an approval to our own database.
pub fn trust(host: &str, port: u16, key: &PublicKey) -> Result<()> {
    let _guard = TRUST_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let path = known_hosts_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let openssh = key.to_openssh().context("encoding public key")?;
    let line = format!("{} {}\n", pattern(host, port), openssh);

    // Replace a conflicting entry rather than leaving two keys for one host.
    if check(host, port, key) != Status::Trusted {
        replace_host_entry(host, port, &line)?;
        return Ok(());
    }
    let mut text = read_own_database(&path)?;
    text.push_str(&line);
    crate::config::atomic_write(&path, text.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Remove every line that names `target`, including hashed entries.
///
/// A line may name several hosts (`a,b`), use a wildcard, or exclude one host
/// with `!`. Dropping such a line to replace one key would silently remove the
/// other hosts' trust, so refuse and leave the file for a deliberate edit.
fn without_target(text: &str, target: &str) -> anyhow::Result<String> {
    let mut kept = String::new();
    for existing in text.lines() {
        let first = existing.split_whitespace().next().unwrap_or("");
        if first.starts_with('|') {
            if !hashed_matches(first, target) {
                kept.push_str(existing);
                kept.push('\n');
            }
            continue;
        }
        if !matches_pattern(first, target) {
            kept.push_str(existing);
            kept.push('\n');
            continue;
        }
        let shared = first.contains(',')
            || first.contains('*')
            || first.contains('?')
            || first.starts_with('!');
        if shared {
            anyhow::bail!(
                "known_hosts line for {target} also names other hosts; edit {} by hand",
                known_hosts_path().display()
            );
        }
        // A single exact host: this line belongs to the target and is removed.
    }
    Ok(kept)
}

/// Drop every line for `host:port` in our own file and append `line`.
fn replace_host_entry(host: &str, port: u16, line: &str) -> Result<()> {
    let path = known_hosts_path();
    let target = pattern(host, port);
    let text = read_own_database(&path)?;
    let mut kept = without_target(&text, &target)?;
    kept.push_str(line);
    crate::config::atomic_write(&path, kept.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Human readable `SHA256:...` fingerprint.
pub fn fingerprint(key: &PublicKey) -> String {
    key.fingerprint(russh::keys::HashAlg::Sha256).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        assert_eq!(pattern("example.com", 22), "example.com");
        assert_eq!(pattern("example.com", 2222), "[example.com]:2222");
        assert!(matches_pattern("example.com", "example.com"));
        assert!(matches_pattern("*.example.com", "host.example.com"));
        assert!(!matches_pattern("*.example.com", "example.com"));
        assert!(matches_pattern(
            "!bad.example.com,*.example.com",
            "ok.example.com"
        ));
        assert!(!matches_pattern(
            "!bad.example.com,*.example.com",
            "bad.example.com"
        ));
        assert!(matches_pattern("[example.com]:2222", "[example.com]:2222"));
    }

    #[test]
    fn hashed_host_entries_match_their_host() {
        // |1|base64(salt)|base64(HMAC-SHA1(salt, "example.com"))
        let entry = "|1|MDEyMzQ1Njc4OWFiY2RlZg==|SRLY8gP13Q2WpJBR1mnYWd8QETQ=";
        assert!(hashed_matches(entry, "example.com"));
        assert!(!hashed_matches(entry, "other.example.com"));
        assert!(!hashed_matches("|1|bad", "example.com"));
    }

    #[test]
    fn replacing_a_key_removes_its_hashed_record_too() {
        let hashed = "|1|MDEyMzQ1Njc4OWFiY2RlZg==|SRLY8gP13Q2WpJBR1mnYWd8QETQ=";
        let text = format!("{hashed} ssh-ed25519 AAAA\nother.example.com ssh-ed25519 BBBB\n");
        let kept = without_target(&text, "example.com").unwrap();
        assert!(!kept.contains("|1|"), "the old hashed key survived");
        assert!(kept.contains("other.example.com"));

        let shared = "example.com,other.example.com ssh-ed25519 CCCC\n";
        assert!(
            without_target(shared, "example.com").is_err(),
            "a shared host line was silently removed"
        );
    }

    #[test]
    fn glob_basics() {
        assert!(glob_match("*", "anything"));
        assert!(glob_match("a*c", "abc"));
        assert!(!glob_match("a?c", "ac"));
    }
}
