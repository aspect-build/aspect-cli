//! Baseline patches: unified diffs between two sets of files, in the format
//! `git apply` reads (`--- a/<path>`, `+++ b/<path>`, `/dev/null` for an added or
//! deleted file, three lines of context, `\ No newline at end of file`), and an
//! exact applier for them.
//!
//! A baseline is always made by [`diff`] against the pinned commit's files and
//! applied by [`apply`] to the same files, so [`apply`] is strict: every context
//! and removed line must match where the hunk says it is. A tier-3 case's input
//! is a patch of the same format, whose files [`touched`] lists; the fuzzer's
//! minimiser works on the line edit script [`script`] computes.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};

/// Files by path relative to the repository root.
pub type Files = BTreeMap<String, Vec<u8>>;

const CONTEXT: usize = 3;
const NO_NEWLINE: &[u8] = b"\\ No newline at end of file\n";

/// The patch that turns `from` into `to`, empty when they are equal.
pub fn diff(from: &Files, to: &Files) -> Vec<u8> {
    let paths: BTreeSet<&String> = from.keys().chain(to.keys()).collect();
    let mut out = Vec::new();
    for path in paths {
        let (a, b) = (from.get(path), to.get(path));
        if a == b {
            continue;
        }
        let old_name = if a.is_some() {
            format!("a/{path}")
        } else {
            "/dev/null".into()
        };
        let new_name = if b.is_some() {
            format!("b/{path}")
        } else {
            "/dev/null".into()
        };
        out.extend_from_slice(format!("--- {old_name}\n+++ {new_name}\n").as_bytes());
        let a = lines(a.map(Vec::as_slice).unwrap_or(b""));
        let b = lines(b.map(Vec::as_slice).unwrap_or(b""));
        hunks(&a, &b, &mut out);
    }
    out
}

/// Splits into lines, each keeping its `\n` (the last may lack one).
pub fn lines(text: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, &c) in text.iter().enumerate() {
        if c == b'\n' {
            out.push(&text[start..=i]);
            start = i + 1;
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// One step of an edit script from one list of lines to another.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Op {
    /// The next line of both.
    Keep,
    /// The next line of the first is deleted.
    Del,
    /// The next line of the second is inserted.
    Add,
}

/// The edit script from `a` to `b`: common prefix and suffix, then a longest
/// common subsequence of the middle (or a full replacement when the middle is
/// too large for the quadratic table).
pub fn script(a: &[&[u8]], b: &[&[u8]]) -> Vec<Op> {
    let prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (ma, mb) = (&a[prefix..a.len() - suffix], &b[prefix..b.len() - suffix]);
    let mut ops = vec![Op::Keep; prefix];
    if (ma.len() + 1).saturating_mul(mb.len() + 1) > 16_000_000 {
        ops.extend(std::iter::repeat_n(Op::Del, ma.len()));
        ops.extend(std::iter::repeat_n(Op::Add, mb.len()));
    } else {
        let w = mb.len() + 1;
        let mut t = vec![0u32; (ma.len() + 1) * w];
        for i in (0..ma.len()).rev() {
            for j in (0..mb.len()).rev() {
                t[i * w + j] = if ma[i] == mb[j] {
                    t[(i + 1) * w + j + 1] + 1
                } else {
                    t[(i + 1) * w + j].max(t[i * w + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < ma.len() || j < mb.len() {
            if i < ma.len() && j < mb.len() && ma[i] == mb[j] {
                ops.push(Op::Keep);
                i += 1;
                j += 1;
            } else if i < ma.len() && (j == mb.len() || t[(i + 1) * w + j] >= t[i * w + j + 1]) {
                ops.push(Op::Del);
                i += 1;
            } else {
                ops.push(Op::Add);
                j += 1;
            }
        }
    }
    ops.extend(std::iter::repeat_n(Op::Keep, suffix));
    ops
}

fn hunks(a: &[&[u8]], b: &[&[u8]], out: &mut Vec<u8>) {
    let ops = script(a, b);
    // Positions in `ops` of each change, grouped into hunks whose changes are at
    // most 2 * CONTEXT kept lines apart.
    let changes: Vec<usize> = (0..ops.len()).filter(|&k| ops[k] != Op::Keep).collect();
    let mut groups: Vec<(usize, usize)> = Vec::new();
    for &k in &changes {
        match groups.last_mut() {
            Some((_, end)) if k - *end <= 2 * CONTEXT + 1 => *end = k,
            _ => groups.push((k, k)),
        }
    }
    // Line numbers in a and b before each op.
    let mut ai = Vec::with_capacity(ops.len() + 1);
    let mut bi = Vec::with_capacity(ops.len() + 1);
    let (mut x, mut y) = (0usize, 0usize);
    for op in &ops {
        ai.push(x);
        bi.push(y);
        match op {
            Op::Keep => {
                x += 1;
                y += 1;
            }
            Op::Del => x += 1,
            Op::Add => y += 1,
        }
    }
    ai.push(x);
    bi.push(y);
    for (first, last) in groups {
        let start = first.saturating_sub(CONTEXT);
        let end = (last + 1 + CONTEXT).min(ops.len());
        let (a0, a1) = (ai[start], ai[end]);
        let (b0, b1) = (bi[start], bi[end]);
        let range = |s: usize, n: usize| {
            if n == 0 {
                format!("{},0", s)
            } else {
                format!("{},{}", s + 1, n)
            }
        };
        out.extend_from_slice(
            format!("@@ -{} +{} @@\n", range(a0, a1 - a0), range(b0, b1 - b0)).as_bytes(),
        );
        for k in start..end {
            let (sign, line) = match ops[k] {
                Op::Keep => (b' ', a[ai[k]]),
                Op::Del => (b'-', a[ai[k]]),
                Op::Add => (b'+', b[bi[k]]),
            };
            out.push(sign);
            out.extend_from_slice(line);
            if !line.ends_with(b"\n") {
                out.push(b'\n');
                out.extend_from_slice(NO_NEWLINE);
            }
        }
    }
}

/// Applies `patch` (from [`diff`]) to `files` in place.
pub fn apply(files: &mut Files, patch: &[u8]) -> Result<()> {
    let pl = lines(patch);
    let mut k = 0;
    while k < pl.len() {
        let old = header(pl[k], b"--- ").with_context(|| format!("patch line {}", k + 1))?;
        let new = header(pl.get(k + 1).copied().unwrap_or(b""), b"+++ ")
            .with_context(|| format!("patch line {}", k + 2))?;
        k += 2;
        let path = match (&old, &new) {
            (Some(p), _) => p.strip_prefix("a/").unwrap_or(p).to_string(),
            (None, Some(p)) => p.strip_prefix("b/").unwrap_or(p).to_string(),
            (None, None) => bail!("patch line {}: both sides are /dev/null", k - 1),
        };
        let source = match &old {
            Some(_) => files
                .get(&path)
                .with_context(|| format!("patch changes {path}, which does not exist"))?
                .clone(),
            None => {
                if files.contains_key(&path) {
                    bail!("patch adds {path}, which exists");
                }
                Vec::new()
            }
        };
        let src = lines(&source);
        let mut result: Vec<u8> = Vec::new();
        let mut at = 0usize;
        while k < pl.len() && pl[k].starts_with(b"@@ ") {
            let (a0, mut old_left, mut new_left) =
                hunk_header(pl[k]).with_context(|| format!("patch line {}", k + 1))?;
            k += 1;
            if a0 < at || a0 > src.len() {
                bail!(
                    "{path}: hunk at line {} is out of order or past the end",
                    a0 + 1
                );
            }
            for line in &src[at..a0] {
                result.extend_from_slice(line);
            }
            at = a0;
            while old_left + new_left > 0 {
                let Some(&line) = pl.get(k) else {
                    bail!("{path}: patch ends inside a hunk");
                };
                let sign = line.first().copied().unwrap_or(b' ');
                let mut body = line.get(1..).unwrap_or(b"").to_vec();
                match sign {
                    b' ' => {
                        old_left = old_left
                            .checked_sub(1)
                            .context("hunk longer than its header")?;
                        new_left = new_left
                            .checked_sub(1)
                            .context("hunk longer than its header")?;
                    }
                    b'-' => {
                        old_left = old_left
                            .checked_sub(1)
                            .context("hunk longer than its header")?
                    }
                    b'+' => {
                        new_left = new_left
                            .checked_sub(1)
                            .context("hunk longer than its header")?
                    }
                    _ => bail!("{path}: bad hunk line {}", k + 1),
                }
                k += 1;
                if pl.get(k).copied() == Some(NO_NEWLINE) {
                    body.pop();
                    k += 1;
                }
                match sign {
                    b'+' => result.extend_from_slice(&body),
                    _ => {
                        if src.get(at).copied() != Some(body.as_slice()) {
                            bail!("{path}: patch does not apply at line {}", at + 1);
                        }
                        if sign == b' ' {
                            result.extend_from_slice(&body);
                        }
                        at += 1;
                    }
                }
            }
        }
        for line in &src[at..] {
            result.extend_from_slice(line);
        }
        if new.is_none() {
            if !result.is_empty() {
                bail!("{path}: patch deletes the file but leaves content");
            }
            files.remove(&path);
        } else {
            files.insert(path, result);
        }
    }
    Ok(())
}

/// The paths `patch` (from [`diff`]) adds, changes or deletes, in its order.
pub fn touched(patch: &[u8]) -> Result<Vec<String>> {
    let pl = lines(patch);
    let mut out = Vec::new();
    let mut k = 0;
    while k < pl.len() {
        let old = header(pl[k], b"--- ").with_context(|| format!("patch line {}", k + 1))?;
        let new = header(pl.get(k + 1).copied().unwrap_or(b""), b"+++ ")
            .with_context(|| format!("patch line {}", k + 2))?;
        k += 2;
        match (old, new) {
            (Some(p), _) => out.push(p.strip_prefix("a/").unwrap_or(&p).to_string()),
            (None, Some(p)) => out.push(p.strip_prefix("b/").unwrap_or(&p).to_string()),
            (None, None) => bail!("patch line {}: both sides are /dev/null", k - 1),
        }
        while k < pl.len() && pl[k].starts_with(b"@@ ") {
            let (_, old_n, new_n) =
                hunk_header(pl[k]).with_context(|| format!("patch line {}", k + 1))?;
            k += 1;
            let (mut o, mut n) = (old_n, new_n);
            while o + n > 0 {
                let sign = pl.get(k).and_then(|l| l.first()).copied();
                match sign {
                    Some(b' ') => (o, n) = (o.saturating_sub(1), n.saturating_sub(1)),
                    Some(b'-') => o = o.saturating_sub(1),
                    Some(b'+') => n = n.saturating_sub(1),
                    _ => bail!("patch line {}: bad hunk line", k + 1),
                }
                k += 1;
                if pl.get(k).copied() == Some(NO_NEWLINE) {
                    k += 1;
                }
            }
        }
    }
    Ok(out)
}

fn header(line: &[u8], prefix: &[u8]) -> Result<Option<String>> {
    let Some(rest) = line.strip_prefix(prefix) else {
        bail!(
            "expected a {:?} header",
            String::from_utf8_lossy(prefix).trim()
        );
    };
    let name = String::from_utf8(rest.strip_suffix(b"\n").unwrap_or(rest).to_vec())
        .context("non-UTF-8 path in patch")?;
    Ok((name != "/dev/null").then_some(name))
}

/// From a `@@ -s,n +t,m @@` header: the 0-based start line in the old file and
/// the old and new line counts.
fn hunk_header(line: &[u8]) -> Result<(usize, usize, usize)> {
    let text = std::str::from_utf8(line).context("non-UTF-8 hunk header")?;
    let mut ranges = text
        .strip_prefix("@@ -")
        .context("bad hunk header")?
        .split(' ');
    let count = |r: &str| -> Result<(usize, usize)> {
        let (s, n) = r.split_once(',').unwrap_or((r, "1"));
        Ok((s.parse()?, n.parse()?))
    };
    let (s, n) = count(ranges.next().context("bad hunk header")?)?;
    let new = ranges
        .next()
        .and_then(|r| r.strip_prefix('+'))
        .context("bad hunk header")?;
    let (_, m) = count(new)?;
    Ok((if n == 0 { s } else { s - 1 }, n, m))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(entries: &[(&str, &str)]) -> Files {
        entries
            .iter()
            .map(|(p, c)| (p.to_string(), c.as_bytes().to_vec()))
            .collect()
    }

    fn roundtrip(from: &Files, to: &Files) -> String {
        let p = diff(from, to);
        let mut got = from.clone();
        apply(&mut got, &p).unwrap();
        assert_eq!(&got, to, "patch:\n{}", String::from_utf8_lossy(&p));
        String::from_utf8(p).unwrap()
    }

    #[test]
    fn roundtrips_changes_additions_deletions_and_missing_newlines() {
        let long: String = (0..40).map(|i| format!("line {i}\n")).collect();
        let edited = long
            .replace("line 3\n", "line three\n")
            .replace("line 30\n", "")
            + "tail";
        let from = files(&[("a/BUILD", &long), ("gone/BUILD", "x\n"), ("same", "s\n")]);
        let to = files(&[("a/BUILD", &edited), ("new/BUILD", "y\n"), ("same", "s\n")]);
        let p = roundtrip(&from, &to);
        assert!(p.contains("--- a/gone/BUILD\n+++ /dev/null\n"), "{p}");
        assert!(
            p.contains("--- /dev/null\n+++ b/new/BUILD\n@@ -0,0 +1,1 @@\n+y\n"),
            "{p}"
        );
        assert!(p.contains("+tail\n\\ No newline at end of file\n"), "{p}");
        assert_eq!(p.matches("@@ -").count(), 5, "{p}");
        assert!(diff(&from, &from).is_empty());

        roundtrip(&files(&[("f", "a\nb")]), &files(&[("f", "a\nb\n")]));
        roundtrip(&files(&[("f", "")]), &files(&[("f", "x\n")]));
        roundtrip(&files(&[("f", "x\n")]), &files(&[("f", "")]));
    }

    #[test]
    fn lists_the_paths_a_patch_touches() {
        let from = files(&[("a", "1\n2\n"), ("gone", "x\n"), ("same", "s\n")]);
        let to = files(&[("a", "1\n--- a/x\n2"), ("new", ""), ("same", "s\n")]);
        let p = roundtrip(&from, &to);
        assert_eq!(touched(p.as_bytes()).unwrap(), ["a", "gone", "new"]);
        assert!(touched(b"").unwrap().is_empty());
    }

    #[test]
    fn refuses_a_patch_that_does_not_match() {
        let from = files(&[("f", "a\nb\nc\n")]);
        let p = diff(&from, &files(&[("f", "a\nB\nc\n")]));
        let mut other = files(&[("f", "a\nX\nc\n")]);
        assert!(apply(&mut other, &p).is_err());
        assert!(apply(&mut Files::new(), &p).is_err());
    }
}
