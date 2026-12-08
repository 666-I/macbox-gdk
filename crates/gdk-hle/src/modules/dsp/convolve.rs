//! The DSP's convolution, computed on the CPU.
//!
//! The title hands over each impulse response already in the coprocessor's
//! layout. Read from the responses the retail title passes to `XDspActivate`
//! (every block below checked against its neighbours): blocks of 2048 floats, each
//! the unscaled 2048-point FFT of a 2048-sample window of the response that
//! starts one block (1024 samples) before that block's own 1024 samples
//! (window k covers samples (k-1)*1024 .. (k+1)*1024, zeros before 0). The
//! bins are interleaved re/im, 0 to 1023 in natural order; bin 0's imaginary
//! slot is 0 (the Nyquist bin is not kept). A last block that starts with
//! the word 0xFFFFACE1 holds the hardware's schedule and is not response data.
//!
//! With windows like that, an input block zero-padded to 2048 samples and
//! multiplied with window k gives, in the second half of the inverse FFT,
//! that block's part of the output k blocks later: each output block is the
//! second half of IFFT(sum over k of X[t-k] * H[k]) / 2048. How the hardware
//! scales its result is not known; `dsp::GAIN` makes up for it.

const N: usize = 2048;
const B: usize = 1024;
const HALF_B: usize = B / 2;
const TRAILER: u32 = 0xFFFF_ACE1;

/// A complex radix-2 FFT of 1024 points plus real-FFT split/merge twiddles for
/// 2048-point real signals (half the butterfly work and memory of a 2048-pt CFFT).
struct Fft {
    cos: Vec<f32>,
    sin: Vec<f32>,
    rcos: Vec<f32>,
    rsin: Vec<f32>,
    rev: Vec<u16>,
}

fn fft() -> &'static Fft {
    static FFT: std::sync::OnceLock<Fft> = std::sync::OnceLock::new();
    FFT.get_or_init(|| {
        let bits = B.trailing_zeros();
        let rev = (0..B).map(|i| (i.reverse_bits() >> (usize::BITS - bits)) as u16).collect();
        let (cos, sin) = (0..HALF_B)
            .map(|k| {
                let a = -2.0 * std::f64::consts::PI * k as f64 / B as f64;
                (a.cos() as f32, a.sin() as f32)
            })
            .unzip();
        let (rcos, rsin) = (0..HALF_B)
            .map(|k| {
                let a = -2.0 * std::f64::consts::PI * k as f64 / N as f64;
                (a.cos() as f32, a.sin() as f32)
            })
            .unzip();
        Fft { cos, sin, rcos, rsin, rev }
    })
}

impl Fft {
    /// In-place 1024-point complex FFT; `inverse` flips the exponent sign (unscaled).
    fn run_c1024(&self, re: &mut [f32; B], im: &mut [f32; B], inverse: bool) {
        for i in 0..B {
            let j = self.rev[i] as usize;
            if i < j {
                re.swap(i, j);
                im.swap(i, j);
            }
        }
        let sign = if inverse { -1.0 } else { 1.0 };
        let mut len = 2;
        while len <= B {
            let half = len / 2;
            let step = B / len;
            for start in (0..B).step_by(len) {
                for k in 0..half {
                    let (wr, wi) = (self.cos[k * step], sign * self.sin[k * step]);
                    let (a, b) = (start + k, start + k + half);
                    let (br, bi) = (re[b] * wr - im[b] * wi, re[b] * wi + im[b] * wr);
                    re[b] = re[a] - br;
                    im[b] = im[a] - bi;
                    re[a] += br;
                    im[a] += bi;
                }
            }
            len *= 2;
        }
    }

    /// Forward 2048-point real FFT using a 1024-point complex FFT; writes bins
    /// `0..1024` (with bin 0 imaginary zeroed, matching the hardware layout).
    fn r2c(&self, time: &[f32; N], out_re: &mut [f32; B], out_im: &mut [f32; B]) {
        let mut zr = [0f32; B];
        let mut zi = [0f32; B];
        for k in 0..B {
            zr[k] = time[2 * k];
            zi[k] = time[2 * k + 1];
        }
        self.run_c1024(&mut zr, &mut zi, false);
        out_re[0] = zr[0] + zi[0];
        out_im[0] = 0.0;
        out_re[HALF_B] = zr[HALF_B];
        out_im[HALF_B] = -zi[HALF_B];
        for k in 1..HALF_B {
            let m = B - k;
            let er = 0.5 * (zr[k] + zr[m]);
            let ei = 0.5 * (zi[k] - zi[m]);
            let or = 0.5 * (zi[k] + zi[m]);
            let oi = 0.5 * (zr[m] - zr[k]);
            let (wr, wi) = (self.rcos[k], self.rsin[k]);
            let tr = wr * or - wi * oi;
            let ti = wr * oi + wi * or;
            out_re[k] = er + tr;
            out_im[k] = ei + ti;
            out_re[m] = er - tr;
            out_im[m] = ti - ei;
        }
    }

    /// Inverse 2048-point real FFT from bins `0..1024` (Nyquist = 0), writing
    /// the second half (`1024..2048`) scaled by `scale` directly into `out`.
    fn c2r_second_half(&self, yr: &[f32; B], yi: &[f32; B], out: &mut [f32], gain: f32) {
        let mut zr = [0f32; B];
        let mut zi = [0f32; B];
        zr[0] = 0.5 * yr[0];
        zi[0] = 0.5 * yr[0];
        zr[HALF_B] = yr[HALF_B];
        zi[HALF_B] = -yi[HALF_B];
        for k in 1..HALF_B {
            let m = B - k;
            let er = 0.5 * (yr[k] + yr[m]);
            let ei = 0.5 * (yi[k] - yi[m]);
            let dr = 0.5 * (yr[k] - yr[m]);
            let di = 0.5 * (yi[k] + yi[m]);
            // Multiply (dr + i*di) by conj(W_N^k) = (rcos[k] - i*rsin[k]).
            let (wr, wi) = (self.rcos[k], -self.rsin[k]);
            let or = wr * dr - wi * di;
            let oi = wr * di + wi * dr;
            // Z[k] = even + i * odd, Z[m] = conj(even - i * odd).
            zr[k] = er - oi;
            zi[k] = ei + or;
            zr[m] = er + oi;
            zi[m] = or - ei;
        }
        self.run_c1024(&mut zr, &mut zi, true);
        let scale = gain / B as f32;
        for (i, chunk) in out.chunks_mut(2).enumerate() {
            let k = HALF_B + i;
            chunk[0] = zr[k] * scale;
            if chunk.len() > 1 {
                chunk[1] = zi[k] * scale;
            }
        }
    }
}

/// One mono convolution stream's state.
pub(super) struct Convolver {
    /// The response's windows: `parts` blocks of 1024 bins, split re/im.
    h_re: Vec<f32>,
    h_im: Vec<f32>,
    parts: usize,
    /// The last `parts` input spectra, a ring; `head` is the newest.
    x_re: Vec<f32>,
    x_im: Vec<f32>,
    head: usize,
    /// Input blocks in a row that were silent: once the ring holds only
    /// silence, the output is silence without any arithmetic.
    quiet: usize,
}

impl Convolver {
    /// `None` when the response is not in the layout described above.
    pub(super) fn new(ir: &[f32]) -> Option<Self> {
        if ir.is_empty() || !ir.len().is_multiple_of(N) {
            return None;
        }
        let mut blocks = ir.len() / N;
        if ir[(blocks - 1) * N].to_bits() == TRAILER {
            blocks -= 1;
        }
        // trailing windows of zeros add nothing
        while blocks > 0 && ir[(blocks - 1) * N..blocks * N].iter().all(|&v| v == 0.0) {
            blocks -= 1;
        }
        let parts = blocks.max(1);
        let mut h_re = vec![0f32; parts * B];
        let mut h_im = vec![0f32; parts * B];
        for k in 0..blocks {
            let block = &ir[k * N..(k + 1) * N];
            for bin in 0..B {
                let (r, i) = (block[2 * bin], block[2 * bin + 1]);
                // a non-finite value is not response data; leave it out
                h_re[k * B + bin] = if r.is_finite() { r } else { 0.0 };
                h_im[k * B + bin] = if i.is_finite() { i } else { 0.0 };
            }
        }
        Some(Self {
            h_re,
            h_im,
            parts,
            x_re: vec![0f32; parts * B],
            x_im: vec![0f32; parts * B],
            head: 0,
            quiet: usize::MAX,
        })
    }

    /// One block: 1024 input samples in, 1024 output samples out, times `gain`.
    pub(super) fn process(&mut self, input: &[f32], output: &mut [f32], gain: f32) {
        let silent = input.iter().all(|&v| v == 0.0 || !v.is_finite());
        self.quiet = if silent { self.quiet.saturating_add(1) } else { 0 };
        self.head = (self.head + 1) % self.parts;
        let slot = self.head * B;
        if silent {
            self.x_re[slot..slot + B].fill(0.0);
            self.x_im[slot..slot + B].fill(0.0);
            if self.quiet >= self.parts {
                output.fill(0.0);
                return;
            }
        } else {
            let mut time = [0f32; N];
            for (r, &v) in time.iter_mut().zip(input) {
                *r = if v.is_finite() { v } else { 0.0 };
            }
            let mut xr = [0f32; B];
            let mut xi = [0f32; B];
            fft().r2c(&time, &mut xr, &mut xi);
            self.x_re[slot..slot + B].copy_from_slice(&xr);
            self.x_im[slot..slot + B].copy_from_slice(&xi);
        }
        // sum over k of X[t-k] * H[k]
        let mut yr = [0f32; B];
        let mut yi = [0f32; B];
        for k in 0..self.parts {
            let x = ((self.head + self.parts - k) % self.parts) * B;
            let h = k * B;
            let (xr, xi) = (&self.x_re[x..x + B], &self.x_im[x..x + B]);
            let (hr, hi) = (&self.h_re[h..h + B], &self.h_im[h..h + B]);
            for bin in 0..B {
                yr[bin] += xr[bin] * hr[bin] - xi[bin] * hi[bin];
                yi[bin] += xr[bin] * hi[bin] + xi[bin] * hr[bin];
            }
        }
        yi[0] = 0.0;
        fft().c2r_second_half(&yr, &yi, output, gain);
    }
}

/// Builds a response in the hardware layout from time-domain samples, as
/// the title's responses were found to be laid out.
#[cfg(test)]
pub(super) fn layout(ir: &[f32]) -> Vec<f32> {
    // one window more than the response has blocks: its first half holds the last block
    let blocks = ir.len().div_ceil(B) + 1;
    let mut out = vec![0f32; (blocks + 1) * N];
    for k in 0..blocks {
        let mut time = [0f32; N];
        for (i, r) in time.iter_mut().enumerate() {
            let t = (k * B + i) as isize - B as isize;
            if t >= 0 && (t as usize) < ir.len() {
                *r = ir[t as usize];
            }
        }
        let mut re = [0f32; B];
        let mut im = [0f32; B];
        fft().r2c(&time, &mut re, &mut im);
        for bin in 0..B {
            out[k * N + 2 * bin] = re[bin];
            out[k * N + 2 * bin + 1] = if bin == 0 { 0.0 } else { im[bin] };
        }
    }
    out[blocks * N] = f32::from_bits(TRAILER);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_a_direct_convolution_across_blocks() {
        let ir: Vec<f32> = (0..2500).map(|i| ((i * 37 % 101) as f32 - 50.0) / 400.0 * (-(i as f32) / 900.0).exp()).collect();
        let mut c = Convolver::new(&layout(&ir)).unwrap();
        let input: Vec<f32> = (0..B * 5).map(|i| ((i * 13 % 29) as f32 - 14.0) / 20.0).collect();
        let mut got = vec![0f32; B * 5];
        for (i, o) in input.chunks(B).zip(got.chunks_mut(B)) {
            c.process(i, o, 1.0);
        }
        for n in 0..B * 5 {
            let want: f32 = (0..=n).filter(|&m| n - m < ir.len()).map(|m| input[m] * ir[n - m]).sum();
            assert!((got[n] - want).abs() < 2e-3, "sample {n}: {} vs {want}", got[n]);
        }
    }

    #[test]
    fn a_silent_ring_gives_silence() {
        let mut c = Convolver::new(&layout(&[1.0, 0.5])).unwrap();
        let mut out = vec![1f32; B];
        for _ in 0..4 {
            c.process(&[0.0; B], &mut out, 1.0);
        }
        assert!(out.iter().all(|&v| v == 0.0));
    }
}
