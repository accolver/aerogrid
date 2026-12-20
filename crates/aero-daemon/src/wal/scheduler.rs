//! Diagnostic Linux worker only. Proc reads are outside the X11 rename
//! or GNOME open timestamps. Publish deltas together, never absolute counters.
use std::fmt::Write;
use std::fs::File;
use std::io::Read;
use std::time::Instant;

fn bounded(reader: impl Read, limit: u64) -> Option<String> {
    let mut text = String::new();
    reader.take(limit + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= limit && text.ends_with('\n')).then_some(text)
}

fn number(s: &str) -> Option<u64> {
    s.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| s.parse().ok())?
}

fn schedstat(text: &str) -> Option<[u64; 3]> {
    let line = text.strip_suffix('\n')?;
    if line.contains('\n') {
        return None;
    }
    let mut fields = line.split_ascii_whitespace();
    let values = [
        number(fields.next()?)?,
        number(fields.next()?)?,
        number(fields.next()?)?,
    ];
    // Linux emits an absolute 0 0 0 when sched_info accounting is disabled.
    // Identical nonzero snapshots can still yield a genuine zero delta.
    (fields.next().is_none() && values != [0; 3]).then_some(values)
}

fn switches(text: &str) -> Option<[u64; 2]> {
    let field = |prefix| {
        let mut matches = text.lines().filter_map(|line| line.strip_prefix(prefix));
        let value = number(matches.next()?.trim())?;
        matches.next().is_none().then_some(value)
    };
    Some([
        field("voluntary_ctxt_switches:")?,
        field("nonvoluntary_ctxt_switches:")?,
    ])
}

fn delta<const N: usize>(before: Option<[u64; N]>, after: Option<[u64; N]>) -> Option<[u64; N]> {
    let before = before?;
    let mut values = after?;
    for (value, old) in values.iter_mut().zip(before) {
        *value = value.checked_sub(old)?;
    }
    Some(values)
}

struct Counters {
    stat: Option<[u64; 3]>,
    switches: Option<[u64; 2]>,
}

impl Counters {
    fn read() -> Self {
        let read = |path, limit| bounded(File::open(path).ok()?, limit);
        Self {
            stat: read("/proc/thread-self/schedstat", 128)
                .as_deref()
                .and_then(schedstat),
            switches: read("/proc/thread-self/status", 16384)
                .as_deref()
                .and_then(switches),
        }
    }
}

pub(super) struct Sample {
    start: Instant,
    before: Counters,
}

#[derive(Debug)]
pub(crate) struct Report {
    pre_ns: u128,
    post_ns: u128,
    bracket_ns: u128,
    stat: Option<[u64; 3]>,
    switches: Option<[u64; 2]>,
}

impl Sample {
    pub(super) fn begin() -> Self {
        Self {
            start: Instant::now(),
            before: Counters::read(),
        }
    }

    pub(super) fn finish(self, start: Instant, finish: Instant) -> Report {
        let after = Counters::read();
        let end = Instant::now();
        Report {
            pre_ns: start.duration_since(self.start).as_nanos(),
            post_ns: end.duration_since(finish).as_nanos(),
            bracket_ns: end.duration_since(self.start).as_nanos(),
            stat: delta(self.before.stat, after.stat),
            switches: delta(self.before.switches, after.switches),
        }
    }
}

impl Report {
    pub(crate) fn append(&self, out: &mut String, label: &str) {
        let _ = write!(
            out,
            " {label}=complete pre_ns={} post_ns={} bracket_ns={}",
            self.pre_ns, self.post_ns, self.bracket_ns
        );
        if let Some([cpu, rq, slices]) = self.stat {
            let _ = write!(out, " cpu_ns={cpu} rq_ns={rq} slices={slices}");
        } else {
            out.push_str(" schedstat=unavailable");
        }
        if let Some([v, i]) = self.switches {
            let _ = write!(out, " voluntary={v} involuntary={i}");
        } else {
            out.push_str(" switches=unavailable");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_partial_ambiguous_or_decreasing_counters() {
        assert_eq!(bounded(&b"1 2 3"[..], 128), None);
        assert_eq!(bounded(&b"1 2 3\n4\n"[..], 6), None);
        for invalid in [
            "0 0 0\n",
            "1 2\n",
            "1 2\n3\n",
            "1 2 3 4\n",
            "-1 2 3\n",
            "18446744073709551616 0 0\n",
        ] {
            assert_eq!(schedstat(invalid), None);
        }
        let status = "voluntary_ctxt_switches:\t8\nnonvoluntary_ctxt_switches:\t2\n";
        assert_eq!(switches(status), Some([8, 2]));
        assert_eq!(switches(&status.repeat(2)), None);
        assert_eq!(switches("nonvoluntary_ctxt_switches: 3\n"), None);
        assert_eq!(delta(Some([8, 2]), Some([9, 1])), None);
        assert_eq!(delta(None, Some([0, 0])), None);
        let same = schedstat("9 8 1\n");
        assert_eq!(delta(same, same), Some([0, 0, 0]));
        assert_eq!(
            delta(schedstat("9 8 1\n"), schedstat("9 10 1\n")),
            Some([0, 2, 0])
        );
    }
}
