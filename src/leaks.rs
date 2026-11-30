//! Flags processes whose private memory keeps climbing: the signature of a leak.
//! Private bytes rather than working set: the working set also grows from cache-like use
//! and shrinks whenever something trims it, so it says little about leaks.

use std::collections::{HashMap, HashSet, VecDeque};

/// One sample a minute: a 30-minute window.
pub const SAMPLES: usize = 30;
pub const MIN_GROWTH_MB: u64 = 500;
/// Smaller processes are not tracked; a real leak gets past this soon enough.
const TRACK_FROM_MB: u64 = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leak {
    pub pid: u32,
    pub name: String,
    pub growth_mb: u64,
    pub now_mb: u64,
}

struct Track {
    name: String,
    mb: VecDeque<u64>,
    reported: bool,
}

#[derive(Default)]
pub struct LeakDetector {
    tracks: HashMap<u32, Track>,
}

/// Growth over the window if it looks like a leak: grew enough, and the lowest point of
/// the second half sits above the highest point of the first (steady, not a spike).
fn growth(mb: &VecDeque<u64>) -> Option<u64> {
    if mb.len() < SAMPLES {
        return None;
    }
    let (first, second) = mb.as_slices();
    let all: Vec<u64> = first.iter().chain(second).copied().collect();
    let (a, b) = all.split_at(SAMPLES / 2);
    let grew = all[SAMPLES - 1].saturating_sub(all[0]);
    let steady = b.iter().min() > a.iter().max();
    (grew >= MIN_GROWTH_MB && steady).then_some(grew)
}

impl LeakDetector {
    /// Feed one sample per running process (pid, name, private MB). Returns processes
    /// that newly look like leaks.
    pub fn sample<'a>(
        &mut self,
        procs: impl IntoIterator<Item = (u32, &'a str, u64)>,
    ) -> Vec<Leak> {
        let mut seen = HashSet::new();
        let mut fresh = Vec::new();
        for (pid, name, mb) in procs {
            seen.insert(pid);
            if mb < TRACK_FROM_MB && !self.tracks.contains_key(&pid) {
                continue;
            }
            let t = self.tracks.entry(pid).or_insert_with(|| Track {
                name: name.to_string(),
                mb: VecDeque::new(),
                reported: false,
            });
            if t.name != name {
                // The pid was reused by another program.
                *t = Track {
                    name: name.to_string(),
                    mb: VecDeque::new(),
                    reported: false,
                };
            }
            if t.mb.len() == SAMPLES {
                t.mb.pop_front();
            }
            t.mb.push_back(mb);
            if let Some(g) = growth(&t.mb) {
                if !t.reported {
                    t.reported = true;
                    fresh.push(Leak {
                        pid,
                        name: t.name.clone(),
                        growth_mb: g,
                        now_mb: mb,
                    });
                }
            }
        }
        self.tracks.retain(|pid, _| seen.contains(pid));
        fresh
    }

    /// Everything that currently looks like a leak, biggest growth first.
    pub fn suspects(&self) -> Vec<Leak> {
        let mut v: Vec<Leak> = self
            .tracks
            .iter()
            .filter_map(|(&pid, t)| {
                Some(Leak {
                    pid,
                    name: t.name.clone(),
                    growth_mb: growth(&t.mb)?,
                    now_mb: *t.mb.back()?,
                })
            })
            .collect();
        v.sort_by_key(|l| std::cmp::Reverse(l.growth_mb));
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(d: &mut LeakDetector, series: impl Fn(u64) -> u64) -> Vec<Leak> {
        let mut found = Vec::new();
        for i in 0..SAMPLES as u64 {
            found.extend(d.sample([(42, "leaky.exe", series(i)), (7, "steady.exe", 900)]));
        }
        found
    }

    #[test]
    fn steady_growth_is_flagged_once() {
        let mut d = LeakDetector::default();
        let found = feed(&mut d, |i| 300 + i * 25); // +725 MB over the window
        assert_eq!(
            found,
            [Leak {
                pid: 42,
                name: "leaky.exe".into(),
                growth_mb: 725,
                now_mb: 1025
            }]
        );
        assert!(
            d.sample([(42, "leaky.exe", 1050)]).is_empty(),
            "reported once"
        );
        assert_eq!(d.suspects().len(), 1);
    }

    #[test]
    fn spikes_flat_lines_and_small_growth_are_not_leaks() {
        let mut d = LeakDetector::default();
        // A spike that comes back down.
        assert!(feed(&mut d, |i| if i == 20 { 3000 } else { 400 }).is_empty());
        let mut d = LeakDetector::default();
        // Grows, then drops back into the first half's range.
        assert!(feed(&mut d, |i| if i < 25 { 300 + i * 40 } else { 400 }).is_empty());
        let mut d = LeakDetector::default();
        assert!(feed(&mut d, |i| 300 + i * 10).is_empty(), "only +290 MB");
        assert!(d.suspects().is_empty());
    }

    #[test]
    fn exited_and_reused_pids_start_over() {
        let mut d = LeakDetector::default();
        feed(&mut d, |i| 300 + i * 25);
        d.sample([(7, "steady.exe", 900)]); // pid 42 exited
        assert!(d.suspects().is_empty());
        for i in 0..SAMPLES as u64 {
            d.sample([(42, "leaky.exe", 300 + i * 25)]);
        }
        assert!(
            d.sample([(42, "other.exe", 5000)]).is_empty(),
            "new program, new track"
        );
        assert!(d.suspects().is_empty());
    }
}
