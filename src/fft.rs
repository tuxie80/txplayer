//! Shared pure-Rust in-place iterative Cooley-Tukey radix-2 FFT / IFFT.
//!
//! Used by both the real-time partitioned convolution engine (`dsp.rs`) and the
//! spectral authenticity / Hi-Res bandwidth analyzer (`analyzer.rs`).

use std::f64::consts::TAU;

/// In-place iterative Cooley-Tukey radix-2 FFT/IFFT in `f64`.
///
/// - `re` and `im` must have identical power-of-two lengths.
/// - `inverse = false`: forward DFT `X[k] = sum_n x[n] * exp(-j * 2*pi * k * n / N)`.
/// - `inverse = true`: inverse DFT `x[n] = (1/N) * sum_k X[k] * exp(+j * 2*pi * k * n / N)`.
pub fn fft_f64(re: &mut [f64], im: &mut [f64], inverse: bool) {
    let n = re.len();
    debug_assert!(n.is_power_of_two() && im.len() == n);
    if n <= 1 || im.len() != n || !n.is_power_of_two() {
        return;
    }

    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while (j & bit) != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }

    let sign = if inverse { 1.0 } else { -1.0 };
    let mut len = 2;
    while len <= n {
        let half = len >> 1;
        let ang = sign * TAU / len as f64;
        let wlen_re = ang.cos();
        let wlen_im = ang.sin();
        let mut i = 0;
        while i < n {
            let mut w_re = 1.0;
            let mut w_im = 0.0;
            for k in 0..half {
                let u_re = re[i + k];
                let u_im = im[i + k];
                let v_re = re[i + k + half] * w_re - im[i + k + half] * w_im;
                let v_im = re[i + k + half] * w_im + im[i + k + half] * w_re;
                re[i + k] = u_re + v_re;
                im[i + k] = u_im + v_im;
                re[i + k + half] = u_re - v_re;
                im[i + k + half] = u_im - v_im;
                let next_re = w_re * wlen_re - w_im * wlen_im;
                w_im = w_re * wlen_im + w_im * wlen_re;
                w_re = next_re;
            }
            i += len;
        }
        len <<= 1;
    }

    if inverse {
        let inv_n = 1.0 / n as f64;
        for (r, i) in re.iter_mut().zip(im.iter_mut()) {
            *r *= inv_n;
            *i *= inv_n;
        }
    }
}

/// In-place iterative Cooley-Tukey radix-2 FFT/IFFT in `f32`.
///
/// Twiddle recurrence is accumulated in `f64` to prevent phase drift across large transforms
/// (2048–4096+ points), while operating directly on `f32` buffers.
pub fn fft_f32(re: &mut [f32], im: &mut [f32], inverse: bool) {
    let n = re.len();
    debug_assert!(n.is_power_of_two() && im.len() == n);
    if n <= 1 || im.len() != n || !n.is_power_of_two() {
        return;
    }

    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while (j & bit) != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }

    let sign = if inverse { 1.0_f64 } else { -1.0_f64 };
    let mut len = 2;
    while len <= n {
        let half = len >> 1;
        let ang = sign * TAU / len as f64;
        let wlen_re = ang.cos();
        let wlen_im = ang.sin();
        let mut i = 0;
        while i < n {
            let mut w_re = 1.0_f64;
            let mut w_im = 0.0_f64;
            for k in 0..half {
                let wr = w_re as f32;
                let wi = w_im as f32;
                let u_re = re[i + k];
                let u_im = im[i + k];
                let v_re = re[i + k + half] * wr - im[i + k + half] * wi;
                let v_im = re[i + k + half] * wi + im[i + k + half] * wr;
                re[i + k] = u_re + v_re;
                im[i + k] = u_im + v_im;
                re[i + k + half] = u_re - v_re;
                im[i + k + half] = u_im - v_im;
                let next_re = w_re * wlen_re - w_im * wlen_im;
                w_im = w_re * wlen_im + w_im * wlen_re;
                w_re = next_re;
            }
            i += len;
        }
        len <<= 1;
    }

    if inverse {
        let inv_n = 1.0 / n as f32;
        for (r, i) in re.iter_mut().zip(im.iter_mut()) {
            *r *= inv_n;
            *i *= inv_n;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fft_f64_roundtrip_and_sine_peak_bin() {
        const N: usize = 256;
        const TARGET_BIN: usize = 17;

        let orig_re: Vec<f64> = (0..N)
            .map(|i| {
                let t = i as f64 / N as f64;
                (TAU * TARGET_BIN as f64 * t).sin() + 0.35 * (TAU * 5.0 * t).cos()
            })
            .collect();
        let orig_im: Vec<f64> = (0..N)
            .map(|i| 0.25 * (TAU * 11.0 * i as f64 / N as f64).sin())
            .collect();

        let mut re = orig_re.clone();
        let mut im = orig_im.clone();
        fft_f64(&mut re, &mut im, false);
        fft_f64(&mut re, &mut im, true);

        for i in 0..N {
            assert!(
                (re[i] - orig_re[i]).abs() < 1e-12,
                "f64 round-trip real mismatch at {i}: got {}, expected {}",
                re[i],
                orig_re[i]
            );
            assert!(
                (im[i] - orig_im[i]).abs() < 1e-12,
                "f64 round-trip imag mismatch at {i}: got {}, expected {}",
                im[i],
                orig_im[i]
            );
        }

        // Pure sine at TARGET_BIN must concentrate peak magnitude at TARGET_BIN with |X[k]| = N/2
        let mut sine_re: Vec<f64> = (0..N)
            .map(|i| (TAU * TARGET_BIN as f64 * i as f64 / N as f64).sin())
            .collect();
        let mut sine_im = vec![0.0_f64; N];
        fft_f64(&mut sine_re, &mut sine_im, false);

        let (peak_bin, peak_mag) = sine_re[..N / 2]
            .iter()
            .zip(sine_im[..N / 2].iter())
            .enumerate()
            .map(|(k, (&r, &i))| (k, r.hypot(i)))
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap();
        assert_eq!(peak_bin, TARGET_BIN);
        assert!(
            (peak_mag - (N as f64 / 2.0)).abs() < 1e-9,
            "Expected f64 sine peak {}, got {peak_mag}",
            N as f64 / 2.0
        );
    }

    #[test]
    fn fft_f32_roundtrip_and_sine_peak_bin() {
        const N: usize = 256;
        const TARGET_BIN: usize = 17;

        let orig_re: Vec<f32> = (0..N)
            .map(|i| {
                let t = i as f64 / N as f64;
                ((TAU * TARGET_BIN as f64 * t).sin() + 0.35 * (TAU * 5.0 * t).cos()) as f32
            })
            .collect();
        let orig_im: Vec<f32> = (0..N)
            .map(|i| (0.25 * (TAU * 11.0 * i as f64 / N as f64).sin()) as f32)
            .collect();

        let mut re = orig_re.clone();
        let mut im = orig_im.clone();
        fft_f32(&mut re, &mut im, false);
        fft_f32(&mut re, &mut im, true);

        for i in 0..N {
            assert!(
                (re[i] - orig_re[i]).abs() < 1e-5,
                "f32 round-trip real mismatch at {i}: got {}, expected {}",
                re[i],
                orig_re[i]
            );
            assert!(
                (im[i] - orig_im[i]).abs() < 1e-5,
                "f32 round-trip imag mismatch at {i}: got {}, expected {}",
                im[i],
                orig_im[i]
            );
        }

        let mut sine_re: Vec<f32> = (0..N)
            .map(|i| (TAU * TARGET_BIN as f64 * i as f64 / N as f64).sin() as f32)
            .collect();
        let mut sine_im = vec![0.0_f32; N];
        fft_f32(&mut sine_re, &mut sine_im, false);

        let (peak_bin, peak_mag) = sine_re[..N / 2]
            .iter()
            .zip(sine_im[..N / 2].iter())
            .enumerate()
            .map(|(k, (&r, &i))| (k, r.hypot(i)))
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap();
        assert_eq!(peak_bin, TARGET_BIN);
        assert!(
            (peak_mag - (N as f32 / 2.0)).abs() < 1e-3,
            "Expected f32 sine peak {}, got {peak_mag}",
            N as f32 / 2.0
        );
    }
}
