// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use symphonia_core::dsp::mdct::Imdct;
use symphonia_core::audio::{AudioBuffer, AudioMut};

use super::window::Windows;

pub struct Dsp {
    /// DSP channels (max. 256 per-spec, but actually limited to 32 by Symphonia).
    pub channels: Vec<DspChannel>,
    /// IMDCT for short-blocks.
    pub imdct_short: Imdct,
    /// IMDCT for long-blocks.
    pub imdct_long: Imdct,
    /// Windows for overlap-add.
    pub windows: Windows,
    /// Previous block flag.
    pub prev_block_flag: Option<bool>,
    /// Short block size.
    pub bs0: usize,
    /// Long block size.
    pub bs1: usize,
}

impl Dsp {
    pub fn reset(&mut self) {
        for channel in &mut self.channels {
            channel.reset();
        }

        self.prev_block_flag = None;
    }

    pub fn flush_tail(&mut self, buf: &mut AudioBuffer<f32>, n_channels: u8, map_ch: fn(u8, usize) -> usize) {
        let Some(prev_block_flag) = self.prev_block_flag else {
            return;
        };

        let prev_block_n = if prev_block_flag { self.bs1 } else { self.bs0 };
        let n2 = prev_block_n >> 1;

        let win = if prev_block_flag { &self.windows.long } else { &self.windows.short };

        buf.clear();
        buf.render_uninit(Some(n2));

        for (i, channel) in self.channels.iter().enumerate() {
            let ch_idx = map_ch(n_channels, i);
            let Some(plane) = buf.plane_mut(ch_idx) else {
                continue;
            };
            for (out, (&ov, &w)) in
                plane[..n2].iter_mut().zip(channel.overlap[..n2].iter().zip(win.iter().rev()))
            {
                *out = ov * w;
            }
        }
    }
}

pub struct DspChannel {
    /// The channel floor buffer.
    pub floor: Vec<f32>,
    /// The channel residue buffer.
    pub residue: Vec<f32>,
    /// Do not decode!
    pub do_not_decode: bool,
    /// The output buffer for the IMDCT.
    imdct: Vec<f32>,
    /// Samples saved from the last IMDCT for overlap-add.
    overlap: Vec<f32>,
    /// Short block size.
    bs0: usize,
    /// Long block size.
    bs1: usize,
}

impl DspChannel {
    pub fn new(bs0_exp: u8, bs1_exp: u8) -> Self {
        let bs0 = 1 << bs0_exp;
        let bs1 = 1 << bs1_exp;

        DspChannel {
            floor: vec![0.0; bs1 >> 1],
            residue: vec![0.0; bs1 >> 1],
            imdct: vec![0.0; bs1],
            overlap: vec![0.0; bs1 >> 1],
            do_not_decode: false,
            bs0,
            bs1,
        }
    }

    pub fn synth(
        &mut self,
        block_flag: bool,
        prev_block_flag: bool,
        windows: &Windows,
        imdct: &mut Imdct,
        buf: &mut [f32],
    ) {
        // Block size of the current block.
        let bs = if block_flag { self.bs1 } else { self.bs0 };

        // Perform the inverse MDCT on the audio spectrum.
        imdct.imdct(&self.floor[..bs / 2], &mut self.imdct[..bs]);

        // Overlap-add and windowing with the previous buffer.
        let win = if block_flag && prev_block_flag { &windows.long } else { &windows.short };

        if prev_block_flag == block_flag {
            // Both the previous and current blocks are either short or long, or there was no
            // previous block. In the former case, there is a complete overlap, in the latter, the
            // current block will only be windowed.
            overlap_add(buf, &self.overlap[..bs / 2], &self.imdct[..bs / 2], win);
        }
        else if prev_block_flag && !block_flag {
            // The previous block is long and the current block is short.
            let start = (self.bs1 - self.bs0) / 4;
            let end = start + self.bs0 / 2;

            // Unity samples (no overlap).
            buf[..start].copy_from_slice(&self.overlap[..start]);

            // Overlapping samples.
            overlap_add(
                &mut buf[start..],
                &self.overlap[start..end],
                &self.imdct[..self.bs0 / 2],
                win,
            );
        }
        else {
            // The previous block is short and the current block is long.
            let start = (self.bs1 - self.bs0) / 4;
            let end = start + self.bs0 / 2;

            // Overlapping samples.
            overlap_add(
                &mut buf[..self.bs0 / 2],
                &self.overlap[..self.bs0 / 2],
                &self.imdct[start..end],
                win,
            );

            // Unity samples (no overlap).
            buf[self.bs0 / 2..].copy_from_slice(&self.imdct[end..self.bs1 / 2]);
        }

        // Save right-half of IMDCT buffer for later.
        self.overlap[..bs / 2].copy_from_slice(&self.imdct[bs / 2..bs]);
    }

    pub fn reset(&mut self) {
        // Clear the overlap buffer. Nothing else is used across packets.
        self.overlap.fill(0.0);
    }
}

#[inline(always)]
fn overlap_add(out: &mut [f32], left: &[f32], right: &[f32], win: &[f32]) {
    assert!(left.len() == right.len());
    assert!(left.len() == win.len());
    assert!(left.len() == out.len());

    let iter = left.iter().zip(right).zip(win.iter().rev()).zip(win).zip(out);

    for ((((&s0, &s1), &w0), &w1), out) in iter {
        *out = s0 * w0 + s1 * w1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use symphonia_core::audio::{Audio, AudioBuffer, AudioSpec, Channels};
    use symphonia_core::audio::Position;
    use symphonia_core::dsp::mdct::Imdct;

    fn map_ch(_n: u8, ch: usize) -> usize {
        ch
    }

    fn make_dsp(bs0: usize, bs1: usize) -> Dsp {
        let windows = Windows::new(bs0, bs1);
        let bs0_exp = bs0.ilog2() as u8;
        let bs1_exp = bs1.ilog2() as u8;
        let channel = DspChannel::new(bs0_exp, bs1_exp);
        let imdct_short = Imdct::new(bs0 >> 1);
        let imdct_long = Imdct::new(bs1 >> 1);
        Dsp {
            windows,
            channels: vec![channel],
            imdct_short,
            imdct_long,
            prev_block_flag: None,
            bs0,
            bs1,
        }
    }

    #[test]
    fn flush_tail_no_prev_block_returns_empty() {
        let mut dsp = make_dsp(256, 2048);
        let spec = AudioSpec::new(48000, Channels::Positioned(Position::FRONT_CENTER));
        let mut buf = AudioBuffer::<f32>::new(spec, 1024);

        dsp.flush_tail(&mut buf, 1, map_ch);

        assert_eq!(buf.frames(), 0);
    }

    #[test]
    fn flush_tail_long_block_produces_windowed_overlap() {
        let bs1: usize = 2048;
        let bs0: usize = 256;
        let mut dsp = make_dsp(bs0, bs1);

        dsp.prev_block_flag = Some(true);
        let n2 = bs1 >> 1;
        for i in 0..n2 {
            dsp.channels[0].overlap[i] = 1.0;
        }

        let spec = AudioSpec::new(48000, Channels::Positioned(Position::FRONT_CENTER));
        let mut buf = AudioBuffer::<f32>::new(spec, n2);

        dsp.flush_tail(&mut buf, 1, map_ch);

        assert_eq!(buf.frames(), n2);
        let plane = buf.plane(0).unwrap();

        let win = &dsp.windows.long;
        for i in 0..n2 {
            let expected = 1.0 * win[n2 - 1 - i];
            assert!(
                (plane[i] - expected).abs() < 1e-6,
                "mismatch at {i}: got {}, expected {}",
                plane[i],
                expected
            );
        }
    }

    #[test]
    fn flush_tail_short_block_produces_windowed_overlap() {
        let bs0: usize = 256;
        let bs1: usize = 2048;
        let mut dsp = make_dsp(bs0, bs1);

        dsp.prev_block_flag = Some(false);
        let n2 = bs0 >> 1;
        for i in 0..n2 {
            dsp.channels[0].overlap[i] = 0.5;
        }

        let spec = AudioSpec::new(48000, Channels::Positioned(Position::FRONT_CENTER));
        let mut buf = AudioBuffer::<f32>::new(spec, n2);

        dsp.flush_tail(&mut buf, 1, map_ch);

        assert_eq!(buf.frames(), n2);
        let plane = buf.plane(0).unwrap();

        let win = &dsp.windows.short;
        for i in 0..n2 {
            let expected = 0.5 * win[n2 - 1 - i];
            assert!(
                (plane[i] - expected).abs() < 1e-6,
                "mismatch at {i}: got {}, expected {}",
                plane[i],
                expected
            );
        }
    }

    #[test]
    fn reset_clears_overlap() {
        let bs0: usize = 256;
        let bs1: usize = 2048;
        let mut dsp = make_dsp(bs0, bs1);

        dsp.prev_block_flag = Some(true);
        let n2 = bs1 >> 1;
        for i in 0..n2 {
            dsp.channels[0].overlap[i] = 0.75;
        }

        dsp.reset();

        assert!(dsp.prev_block_flag.is_none());
        for &v in &dsp.channels[0].overlap[..n2] {
            assert_eq!(v, 0.0);
        }
    }

    #[test]
    fn finalize_then_reset_no_leakage() {
        let bs0: usize = 256;
        let bs1: usize = 2048;
        let mut dsp = make_dsp(bs0, bs1);

        dsp.prev_block_flag = Some(true);
        let n2 = bs1 >> 1;
        for i in 0..n2 {
            dsp.channels[0].overlap[i] = 1.0;
        }

        let spec = AudioSpec::new(48000, Channels::Positioned(Position::FRONT_CENTER));
        let mut buf_a = AudioBuffer::<f32>::new(spec.clone(), n2);
        dsp.flush_tail(&mut buf_a, 1, map_ch);
        assert_eq!(buf_a.frames(), n2);

        dsp.reset();

        let mut buf_b = AudioBuffer::<f32>::new(spec.clone(), n2);
        dsp.flush_tail(&mut buf_b, 1, map_ch);
        assert_eq!(buf_b.frames(), 0);

        for &v in &dsp.channels[0].overlap[..n2] {
            assert_eq!(v, 0.0);
        }
    }
}

