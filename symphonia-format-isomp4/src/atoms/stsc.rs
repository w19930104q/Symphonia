// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use crate::atoms::limits::*;
use crate::atoms::{Atom, AtomHeader, AtomIterator, ReadAtom, Result, decode_error};

#[derive(Debug)]
pub struct StscEntry {
    pub first_chunk: u32,
    pub first_sample: u32,
    pub samples_per_chunk: u32,
    #[allow(dead_code)]
    pub sample_desc_index: u32,
}

/// Sample to Chunk Atom
#[allow(dead_code)]
#[derive(Debug)]
pub struct StscAtom {
    /// Entries.
    pub entries: Vec<StscEntry>,
}

impl StscAtom {
    /// Finds the `StscEntry` for the sample indicated by `sample_num`. Note, `sample_num` is indexed
    /// relative to the `StscAtom`. Complexity is O(log2 N).
    pub fn find_entry_for_sample(&self, sample_num: u32) -> Option<&StscEntry> {
        let mut left = 1;
        let mut right = self.entries.len();

        while left < right {
            let mid = left + (right - left) / 2;

            let entry = self.entries.get(mid).expect("mid is always within entries bounds");

            if entry.first_sample < sample_num {
                left = mid + 1;
            }
            else {
                right = mid;
            }
        }

        // The index found above (left) is the first entry where first_sample >= sample_num.
        // If left points to an entry whose first_sample exactly equals sample_num, that is
        // the correct entry; otherwise fall back to left-1.
        if left < self.entries.len() && self.entries[left].first_sample == sample_num {
            self.entries.get(left)
        }
        else {
            self.entries.get(left - 1)
        }
    }
}

impl Atom for StscAtom {
    fn read<R: ReadAtom>(it: &mut AtomIterator<R>, _header: &AtomHeader) -> Result<Self> {
        let (_, _) = it.read_extended_header()?;

        let entry_count = it.read_u32()?;

        // Limit the maximum initial capacity to prevent malicious files from using all the
        // available memory.
        let mut entries = Vec::with_capacity(MAX_TABLE_INITIAL_CAPACITY.min(entry_count as usize));

        for _ in 0..entry_count {
            let first_chunk_raw = it.read_u32()?;

            if first_chunk_raw == 0 {
                return decode_error("isomp4 (stsc): first_chunk must be >= 1");
            }

            entries.push(StscEntry {
                first_chunk: first_chunk_raw - 1,
                first_sample: 0,
                samples_per_chunk: it.read_u32()?,
                sample_desc_index: it.read_u32()?,
            });
        }

        // Post-process entries to check for errors and calculate the file sample.
        if entry_count > 0 {
            for i in 0..entry_count as usize - 1 {
                // Validate that first_chunk is monotonic across all entries.
                if entries[i + 1].first_chunk < entries[i].first_chunk {
                    return decode_error("isomp4 (stsc): entry first chunk not monotonic");
                }

                // Validate that samples per chunk is > 0. Could the entry be ignored?
                if entries[i].samples_per_chunk == 0 {
                    return decode_error("isomp4 (stsc): entry has 0 samples per chunk");
                }

                let n = entries[i + 1].first_chunk - entries[i].first_chunk;

                let Some(chunk_samples) = n
                    .checked_mul(entries[i].samples_per_chunk)
                    .and_then(|v| entries[i].first_sample.checked_add(v))
                else {
                    return decode_error("isomp4 (stsc): sample count overflow");
                };

                entries[i + 1].first_sample = chunk_samples;
            }

            // Validate that samples per chunk is > 0. Could the entry be ignored?
            if entries[entry_count as usize - 1].samples_per_chunk == 0 {
                return decode_error("isomp4 (stsc): entry has 0 samples per chunk");
            }
        }

        Ok(StscAtom { entries })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_stsc(entries: Vec<(u32, u32)>) -> StscAtom {
        // entries: Vec of (first_chunk_raw, samples_per_chunk)
        // first_chunk_raw is 1-indexed as in the MP4 spec
        let mut raw: Vec<StscEntry> = entries
            .iter()
            .map(|&(fc, spc)| StscEntry {
                first_chunk: fc - 1,
                first_sample: 0,
                samples_per_chunk: spc,
                sample_desc_index: 1,
            })
            .collect();

        // Post-process to compute first_sample (same logic as Atom::read)
        if raw.len() > 0 {
            for i in 0..raw.len() - 1 {
                let n = raw[i + 1].first_chunk - raw[i].first_chunk;
                let chunk_samples = n * raw[i].samples_per_chunk;
                raw[i + 1].first_sample = raw[i].first_sample + chunk_samples;
            }
        }

        StscAtom { entries: raw }
    }

    #[test]
    fn single_entry() {
        let stsc = make_stsc(vec![(1, 1)]);
        // All samples map to the only entry
        assert_eq!(stsc.find_entry_for_sample(0).unwrap().first_sample, 0);
        assert_eq!(stsc.find_entry_for_sample(5).unwrap().first_sample, 0);
    }

    #[test]
    fn boundary_between_entries() {
        // Two entries with different samples_per_chunk
        // Entry 0: chunks 1-2 (0-1 in 0-indexed), spc=2 → samples 0-3
        // Entry 1: chunks 3+ (2 in 0-indexed), spc=1 → samples 4+
        let stsc = make_stsc(vec![(1, 2), (3, 1)]);

        // Verify first_sample values
        assert_eq!(stsc.entries[0].first_sample, 0);
        assert_eq!(stsc.entries[1].first_sample, 4); // (3-1)*2 = 4

        // Sample 3: should be in entry 0 (last sample before boundary)
        assert_eq!(stsc.find_entry_for_sample(3).unwrap().first_sample, 0);

        // Sample 4: exactly at the boundary → should be in entry 1
        let entry = stsc.find_entry_for_sample(4).unwrap();
        assert_eq!(entry.first_sample, 4, "boundary sample should map to entry 1");
        assert_eq!(entry.samples_per_chunk, 1);

        // Sample 5: beyond boundary → should be in entry 1
        assert_eq!(stsc.find_entry_for_sample(5).unwrap().first_sample, 4);
    }

    #[test]
    fn chunk_with_gap() {
        // Entry 0: chunk 1 (0-indexed), spc=1 → sample 0
        // Entry 1: chunk 3 (2-indexed), spc=1 → samples 1+ (gap at chunk 1)
        let stsc = make_stsc(vec![(1, 1), (3, 1)]);

        assert_eq!(stsc.entries[0].first_sample, 0);
        assert_eq!(stsc.entries[1].first_sample, 2); // (3-1)*1 = 2

        // Sample 0: entry 0
        assert_eq!(stsc.find_entry_for_sample(0).unwrap().first_sample, 0);

        // Sample 1: should be in entry 0 (before boundary)
        assert_eq!(stsc.find_entry_for_sample(1).unwrap().first_sample, 0);

        // Sample 2: exactly at the boundary → should be in entry 1
        let entry = stsc.find_entry_for_sample(2).unwrap();
        assert_eq!(entry.first_sample, 2, "boundary with gap should map to entry 1");
        assert_eq!(entry.samples_per_chunk, 1);
    }

    #[test]
    fn empty_entries() {
        let stsc = StscAtom { entries: vec![] };
        assert_eq!(stsc.find_entry_for_sample(0), None);
    }
}
