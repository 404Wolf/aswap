//! Per-host account policy: which accounts a host may be sent and assigned.
//!
//! A host's policy is two lists of `kind:label` globs. An account matching
//! any `deny` glob is refused (deny wins); otherwise an empty `allow` list
//! admits every account and a non-empty one admits only matches. Globs know
//! `*` (any run of characters, `:` included) and `?` (one character); every
//! other character stands for itself, case-sensitively.
use crate::account::Account;
use serde::{Deserialize, Serialize};

/// One host's allow/deny lists (docs/ASWAPD-DESIGN.md section 7).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostPolicy {
    pub allow: Vec<String>,
    pub deny: Vec<String>,
}
impl HostPolicy {
    /// Whether this host may use `account`.
    pub fn allows(&self, account: &Account) -> bool {
        let subject = format!("{}:{}", account.kind, account.label);
        if self.deny.iter().any(|g| glob(g, &subject)) {
            return false;
        }
        self.allow.is_empty() || self.allow.iter().any(|g| glob(g, &subject))
    }
}

/// Whether `text` matches `pattern` (`*` and `?` wildcards): the classic
/// backtrack-to-last-star walk, O(pattern × text) at worst.
pub fn glob(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || (p[pi] != '*' && p[pi] == t[ti])) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::{AccountId, KindId};

    fn account(kind: &str, label: &str) -> Account {
        Account {
            id: AccountId::new("a1").unwrap(),
            kind: KindId::new(kind).unwrap(),
            label: label.into(),
            identity: None,
            reserved: false,
        }
    }
    fn policy(allow: &[&str], deny: &[&str]) -> HostPolicy {
        HostPolicy {
            allow: allow.iter().map(|s| s.to_string()).collect(),
            deny: deny.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn globs_match_stars_and_question_marks() {
        for (p, t) in [
            ("*", ""),
            ("*", "fake:work"),
            ("fake:*", "fake:work"),
            ("fake:w?rk", "fake:work"),
            ("*:work", "other:work"),
            ("f*k*:*", "fake:x"),
            ("a*b*c", "aXbYbZc"),
            ("**", "x"),
        ] {
            assert!(glob(p, t), "{p} ~ {t}");
        }
        for (p, t) in [
            ("fake:*", "other:work"),
            ("fake:w?rk", "fake:wrk"),
            ("?", ""),
            ("fake", "fake:work"),
            ("Fake:*", "fake:work"),
            ("a*b*c", "aXbYbZ"),
        ] {
            assert!(!glob(p, t), "{p} !~ {t}");
        }
    }

    #[test]
    fn empty_policy_allows_everything() {
        assert!(HostPolicy::default().allows(&account("fake", "work")));
    }

    #[test]
    fn allow_narrows_and_deny_wins() {
        let p = policy(&["fake:team-*"], &[]);
        assert!(p.allows(&account("fake", "team-a")));
        assert!(!p.allows(&account("fake", "personal")));
        assert!(!p.allows(&account("other", "team-a")));
        let p = policy(&["fake:*"], &["fake:team-b"]);
        assert!(p.allows(&account("fake", "team-a")));
        assert!(!p.allows(&account("fake", "team-b")));
        let p = policy(&[], &["other:*"]);
        assert!(p.allows(&account("fake", "x")));
        assert!(!p.allows(&account("other", "x")));
    }
}
