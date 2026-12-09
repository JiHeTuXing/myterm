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
    /// The operator revoked this key with `@revoked`. Never trusted, and the
    /// user is not offered the chance to trust it.
    Revoked,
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

/// Keys recorded for `host:port`, split by what the database says about them.
///
/// A `@revoked` line is an explicit "never trust this key again" from the
/// operator; a `@cert-authority` line is a CA, not a host key, and myterm
/// does not verify certificate chains so it cannot be used as one. Plain
/// lines are the host keys themselves.
fn lookup_all(host: &str, port: u16) -> (Vec<PublicKey>, Vec<PublicKey>) {
    let target = pattern(host, port);
    let mut keys = Vec::new();
    let mut revoked = Vec::new();
    for path in files() {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        collect_entries(&text, &target, &mut keys, &mut revoked);
    }
    (keys, revoked)
}

/// Parse one `known_hosts` file's text, appending to `keys` and `revoked`.
///
/// Split out from [`lookup_all`] so the marker handling can be tested against
/// exact text without a settings directory or an environment override.
fn collect_entries(
    text: &str,
    target: &str,
    keys: &mut Vec<PublicKey>,
    revoked: &mut Vec<PublicKey>,
) {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // OpenSSH marks a line with a leading `@marker`. Without peeling it
        // off, `@revoked` was read as a host name that matches nothing, so a
        // key the operator revoked stayed trusted.
        let (marker, rest) = match line.split_once(char::is_whitespace) {
            Some((first, rest)) if first.starts_with('@') => (first, rest),
            _ => ("", line),
        };
        let mut parts = rest.split_whitespace();
        let (Some(hosts), Some(algo), Some(blob)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if hosts.starts_with('|') {
            if !hashed_matches(hosts, target) {
                continue;
            }
        } else if !matches_pattern(hosts, target) {
            continue;
        }
        let Ok(key) = parse_public_key_base64(blob) else {
            continue;
        };
        if key.algorithm().as_str() != algo {
            continue;
        }
        match marker {
            "@revoked" => revoked.push(key),
            // A CA key is not a host key. Accepting it as one would trust
            // every certificate that CA signed without verifying any of
            // them, so it is skipped rather than compared.
            "@cert-authority" => {}
            // An unrecognised marker is not a host key. Treating the rest of
            // the line as one would let a typo (or a future OpenSSH marker)
            // silently become trust.
            "" => keys.push(key),
            _ => {}
        }
    }
}

/// Keys recorded for `host:port` (any algorithm), excluding revoked ones.
pub fn lookup(host: &str, port: u16) -> Vec<PublicKey> {
    lookup_all(host, port).0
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
    let (recorded, revoked) = lookup_all(host, port);
    classify(&recorded, &revoked, key)
}

/// Decide a presented key's status against what the database already holds.
///
/// Split out from [`check`] so every branch is reachable from a test without
/// a settings directory: `check` reads the real files, which a unit test
/// cannot point at a fixture.
fn classify(recorded: &[PublicKey], revoked: &[PublicKey], key: &PublicKey) -> Status {
    if revoked.iter().any(|k| k == key) {
        return Status::Revoked;
    }
    let same_algo = recorded
        .iter()
        .filter(|k| k.algorithm() == key.algorithm())
        .collect::<Vec<_>>();
    if same_algo.is_empty() {
        // The host may still be known under other algorithms. Reporting that
        // as `Unknown` let a server that switched algorithms (or an attacker
        // who offers one the user never approved) look like a first visit and
        // earn a plain "unknown host" prompt instead of the warning it is.
        return match recorded.first() {
            Some(previous) => Status::Changed {
                recorded: previous.clone(),
            },
            None => Status::Unknown,
        };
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

    // Two real public keys of *different* algorithms, in `known_hosts` blob
    // form, so the tests exercise the same parse path production uses and can
    // tell an algorithm switch from a first visit.
    const ED25519: &str = "AAAAC3NzaC1lZDI1NTE5AAAAICBQgHAMYqDM1Rh2/VVln5gmfcixRSTEXL0i0+4fL/nI";
    const ED25519_OTHER: &str =
        "AAAAC3NzaC1lZDI1NTE5AAAAIHIsoShneyRbNsndNC19Dnw+tDCyVJmT78xsVc6o4ZNl";
    const RSA: &str = "AAAAB3NzaC1yc2EAAAADAQABAAABAQCf2aej51Rmj5BXPOBX+WsCOvqEFEuiCdPdfYtZitor2iYM7Sp4p4EYH0TmE++BednIQyelZ+F+CJVqyt1r7pr/ViFJ7SslVSn6wkh4Od5JA4BmUNNAGZcTeZ3tB/+xfmZmv++d9ejGV1rfk3Bv0xJxCNjWcrXuejLUEk3qtY/+SdYILN6I5N9v7cRivicQiyS8uCv1SIxbKDyzGqdSqZw2DKv46zVUsJ+28mhZjpyvtar2tcCGvp/D3JNmCHvtfMxKAPeJqnBu7iXBDzEZyI5iZUddclTAVoI970//+Ha5wP5XALJcbqeqJa3OnAao1AQ5HaOil6H5ExAz49uSovdZ";

    fn parse(text: &str, target: &str) -> (Vec<PublicKey>, Vec<PublicKey>) {
        let (mut keys, mut revoked) = (Vec::new(), Vec::new());
        collect_entries(text, target, &mut keys, &mut revoked);
        (keys, revoked)
    }

    #[test]
    fn a_revoked_marker_is_not_read_as_a_host_name() {
        // Before the marker was peeled off, `@revoked` was taken as the host
        // pattern, matched nothing, and the key stayed trusted.
        let text = format!("@revoked example.com ssh-ed25519 {ED25519}\n");
        let (keys, revoked) = parse(&text, "example.com");
        assert!(keys.is_empty(), "a revoked key was offered as a host key");
        assert_eq!(revoked.len(), 1, "the revocation was not collected");
    }

    #[test]
    fn a_cert_authority_line_is_not_a_host_key() {
        // A CA entry names a CA, not this host's key. Comparing against it
        // would trust any certificate the CA signed, none of them verified.
        let text = format!("@cert-authority example.com ssh-ed25519 {ED25519}\n");
        let (keys, revoked) = parse(&text, "example.com");
        assert!(keys.is_empty(), "a CA key was accepted as a host key");
        assert!(revoked.is_empty(), "a CA key was treated as revoked");
    }

    #[test]
    fn an_unknown_marker_is_not_a_host_key() {
        let text = format!("@future-marker example.com ssh-ed25519 {ED25519}\n");
        let (keys, revoked) = parse(&text, "example.com");
        assert!(keys.is_empty(), "an unknown marker became host trust");
        assert!(revoked.is_empty());
    }

    #[test]
    fn a_plain_line_is_still_a_host_key() {
        let text = format!("example.com ssh-ed25519 {ED25519}\n");
        let (keys, revoked) = parse(&text, "example.com");
        assert_eq!(keys.len(), 1, "an ordinary entry was dropped");
        assert!(revoked.is_empty());
    }

    /// The downgrade this closes: a host already known under one algorithm
    /// must not present a *different* algorithm as a first visit. `Changed`
    /// makes the dialog show the red man-in-the-middle warning; `Unknown`
    /// would show the harmless-looking "Unknown host key".
    #[test]
    fn a_known_host_offering_a_new_algorithm_is_a_change() {
        let recorded = parse_public_key_base64(RSA).unwrap();
        let presented = parse_public_key_base64(ED25519).unwrap();
        assert_ne!(
            recorded.algorithm(),
            presented.algorithm(),
            "the fixture must offer an algorithm the database lacks"
        );
        match classify(&[recorded], &[], &presented) {
            Status::Changed { .. } => {}
            other => panic!("an algorithm switch on a known host reported {other:?}"),
        }
    }

    /// The other half: a genuinely new host is still `Unknown`, or every
    /// first connection would raise a false man-in-the-middle warning.
    #[test]
    fn an_unrecorded_host_is_still_unknown() {
        let presented = parse_public_key_base64(ED25519).unwrap();
        assert_eq!(classify(&[], &[], &presented), Status::Unknown);
    }

    #[test]
    fn a_matching_key_is_trusted() {
        let key = parse_public_key_base64(ED25519).unwrap();
        assert_eq!(classify(&[key.clone()], &[], &key), Status::Trusted);
    }

    #[test]
    fn a_same_algorithm_mismatch_is_a_change() {
        let recorded = parse_public_key_base64(ED25519).unwrap();
        let presented = parse_public_key_base64(ED25519_OTHER).unwrap();
        assert_eq!(recorded.algorithm(), presented.algorithm());
        assert_ne!(recorded, presented);
        assert_eq!(
            classify(&[recorded.clone()], &[], &presented),
            Status::Changed { recorded }
        );
    }

    #[test]
    fn a_revoked_key_is_revoked_even_if_also_recorded() {
        let key = parse_public_key_base64(ED25519).unwrap();
        // A revocation must win over an ordinary entry naming the same key.
        assert_eq!(
            classify(&[key.clone()], &[key.clone()], &key),
            Status::Revoked
        );
    }

    #[test]
    fn a_revoked_key_is_reported_as_revoked() {
        let text = format!("@revoked example.com ssh-ed25519 {ED25519}\n");
        let (_, revoked) = parse(&text, "example.com");
        let key = parse_public_key_base64(ED25519).unwrap();
        assert!(
            revoked.iter().any(|k| *k == key),
            "check() would not see the revocation"
        );
    }
}
