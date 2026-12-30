//! What devices take of the machine's memory, and how many it has room for.
//!
//! A device's footprint, as Activity Monitor adds it up, is no measure: most
//! of what a simulator writes it never looks at again, and the system
//! compresses it. One with a footprint of 11.2 GB gave back 4.7 GB when it
//! was shut down. So what is compressed counts by the space it takes in the
//! compressor, at the ratio of the whole machine.

use std::collections::HashSet;

const MB: u64 = 1 << 20;
const GB: u64 = 1 << 30;

/// How many of Chasm's own devices may be booted at once, however much memory
/// there is: each also takes processor time and hundreds of processes.
pub(super) const CEILING: usize = chasm_config::Devices::LIMIT as usize;

/// The most the memory of a device is taken to compress. The machine's ratio
/// is about this with many simulators, but it went to 16 when another
/// program filled memory with much the same bytes.
const RATIO: f64 = 4.0;

/// The machine's memory, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Room {
    pub total: u64,
    pub used: u64,
}

impl Room {
    /// What devices may still take. An eighth is left to everything else,
    /// which grows too.
    pub fn free(self) -> u64 {
        (self.total - self.total / 8).saturating_sub(self.used)
    }
}

/// What a device is taken to need until one was measured here.
pub(super) fn guess(slim: bool) -> u64 {
    if slim { 3 * GB } else { 5 * GB }
}

/// What the next device is expected to take, when one that was expected to
/// take `known` takes `measured`: at once more, but only slowly less, since
/// devices grow while they are used.
pub(super) fn expected(known: Option<u64>, measured: u64) -> u64 {
    known.map_or(measured, |known| measured.max(known - known / 20))
}

/// The physical memory processes `pids` take by `top`, what
/// `top -l 1 -stats pid,mem,cmprs` printed. The compressor holds `ratio`
/// bytes in one, but no more than [`RATIO`] are believed of a device.
pub(super) fn taken(top: &str, pids: &[i32], ratio: f64) -> u64 {
    let pids: HashSet<_> = pids.iter().copied().collect();
    let ratio = ratio.clamp(1.0, RATIO);
    top.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let pid: i32 = words.next()?.parse().ok()?;
            let (all, compressed) = (bytes(words.next()?)?, bytes(words.next()?)?);
            pids.contains(&pid)
                .then(|| all.saturating_sub(compressed) + (compressed as f64 / ratio) as u64)
        })
        .sum()
}

/// A size as `top` prints it, such as `12M` or, if it grew, `12M+`.
fn bytes(text: &str) -> Option<u64> {
    let text = text.trim_end_matches(['+', '-']);
    let unit = match text.chars().last()? {
        'B' => 1,
        'K' => 1 << 10,
        'M' => MB,
        'G' => GB,
        _ => return None,
    };
    let number: f64 = text[..text.len() - 1].parse().ok()?;
    Some((number * unit as f64) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_compressed_counts_by_the_space_it_takes() {
        let top = "Processes: 700 total\n\nPID    MEM   CMPRS\n\
                   12     100M+ 60M\n13     1G    0B\n99     5G    0B\n14     512K  0B-\n";
        assert_eq!(taken(top, &[12, 14], 3.0), 60 * MB + (512 << 10));
        assert_eq!(taken(top, &[13], 3.0), GB);
        assert_eq!(taken(top, &[12], 16.0), 55 * MB);
        assert_eq!(taken(top, &[], 3.0), 0);
    }
}
