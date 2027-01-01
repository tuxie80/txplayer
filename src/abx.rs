//! Loudness-Matched Blind ABX Comparison Lab math & trial state.
//!
//! Uses exact upper-tail binomial probability `P(X >= k | n, p = 0.5)` and
//! EBU R128 Integrated LUFS gain trimming so louder mastering never biases blind listening.

use rand::Rng;

/// Lanczos approximation to `ln(Gamma(z))` for `z > 0` (~15 digits of precision).
fn ln_gamma(z: f64) -> f64 {
    const COEFFS: [f64; 9] = [
        0.999_999_999_999_809_9,
        676.520_368_121_885_1,
        -1_259.139_216_722_402_8,
        771.323_428_777_653_1,
        -176.615_029_162_140_6,
        12.507_343_278_686_905,
        -0.138_571_095_265_720_12,
        9.984_369_578_019_572e-6,
        1.505_632_735_149_311_6e-7,
    ];
    let z = z - 1.0;
    let mut x = COEFFS[0];
    for (i, &c) in COEFFS.iter().enumerate().skip(1) {
        x += c / (z + i as f64);
    }
    let t = z + 7.5;
    0.5 * (2.0 * std::f64::consts::PI).ln() + (z + 0.5) * t.ln() - t + x.ln()
}

/// Exact two-choice blind ABX upper-tail p-value: probability of scoring at least `correct`
/// out of `trials` purely by guessing (`p = 0.5`).
/// Computed in log-space via Lanczos `ln_gamma` so arbitrarily large `trials` never overflow.
pub fn binomial_p_value(correct: usize, trials: usize) -> f64 {
    if trials == 0 || correct == 0 {
        return 1.0;
    }
    if correct > trials {
        return 0.0;
    }
    let n = trials as f64;
    let ln_n_fact = ln_gamma(n + 1.0);
    let ln_half_n = -n * std::f64::consts::LN_2;

    // For p = 0.5, log P(X = k) is unimodal with peak at floor(n / 2), so over k in correct..=trials
    // the maximum term is always at k_peak = correct.max(trials / 2).
    let k_peak = correct.max(trials / 2) as f64;
    let max_log = ln_n_fact - ln_gamma(k_peak + 1.0) - ln_gamma(n - k_peak + 1.0) + ln_half_n;

    let mut scaled_sum = 0.0_f64;
    for k in correct..=trials {
        let kf = k as f64;
        let log_pmf = ln_n_fact - ln_gamma(kf + 1.0) - ln_gamma(n - kf + 1.0) + ln_half_n;
        scaled_sum += (log_pmf - max_log).exp();
    }
    let p = (max_log + scaled_sum.ln()).exp();
    if p.is_finite() {
        p.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Computes exact loudness-matching attenuation (dB <= 0.0) for Track A and Track B
/// so both play at the quieter track's Integrated LUFS (zero clipping!).
pub fn compute_loudness_match_trims(
    lufs_a: Option<f32>,
    lufs_b: Option<f32>,
) -> (f32, f32) {
    match (lufs_a, lufs_b) {
        (Some(a), Some(b)) if a.is_finite() && b.is_finite() => {
            let target = a.min(b);
            let trim_a = (target - a).clamp(-24.0, 0.0);
            let trim_b = (target - b).clamp(-24.0, 0.0);
            (trim_a, trim_b)
        }
        _ => (0.0, 0.0),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbxSlot {
    A,
    B,
    X,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct AbxTrialRecord {
    pub trial_num: usize,
    pub x_was_b: bool,
    pub guessed_b: bool,
    pub correct: bool,
}

#[derive(Debug, Clone)]
pub struct AbxLabState {
    pub open: bool,
    pub track_a_id: Option<u64>,
    pub track_b_id: Option<u64>,
    pub loudness_matched: bool,
    pub active_slot: Option<AbxSlot>,
    pub current_x_is_b: bool,
    pub revealed: bool,
    pub history: Vec<AbxTrialRecord>,
}

impl Default for AbxLabState {
    fn default() -> Self {
        Self {
            open: false,
            track_a_id: None,
            track_b_id: None,
            loudness_matched: true,
            active_slot: None,
            current_x_is_b: rand::thread_rng().r#gen::<bool>(),
            revealed: false,
            history: Vec::new(),
        }
    }
}

impl AbxLabState {
    pub fn reset_trials(&mut self) {
        self.history.clear();
        self.revealed = false;
        self.current_x_is_b = rand::thread_rng().r#gen::<bool>();
    }

    pub fn record_guess(&mut self, guessed_b: bool) -> bool {
        let correct = guessed_b == self.current_x_is_b;
        let trial_num = self.history.len() + 1;
        self.history.push(AbxTrialRecord {
            trial_num,
            x_was_b: self.current_x_is_b,
            guessed_b,
            correct,
        });
        // Immediately randomize X for next blind trial
        self.current_x_is_b = rand::thread_rng().r#gen::<bool>();
        correct
    }

    pub fn correct_count(&self) -> usize {
        self.history.iter().filter(|r| r.correct).count()
    }

    pub fn p_value(&self) -> f64 {
        binomial_p_value(self.correct_count(), self.history.len())
    }

    pub fn resolved_track_id(&self, slot: AbxSlot) -> Option<u64> {
        match slot {
            AbxSlot::A => self.track_a_id,
            AbxSlot::B => self.track_b_id,
            AbxSlot::X => {
                if self.current_x_is_b {
                    self.track_b_id
                } else {
                    self.track_a_id
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_binomial_p_values_match_statistical_tables() {
        // 10/10 = 1/1024 = 0.0009765625
        let p10 = binomial_p_value(10, 10);
        assert!((p10 - (1.0 / 1024.0)).abs() < 1e-9, "got {p10}");
        // 9/10 = 11/1024 = 0.0107421875
        let p9 = binomial_p_value(9, 10);
        assert!((p9 - (11.0 / 1024.0)).abs() < 1e-9, "got {p9}");
        // 5/10 = 638/1024 = 0.623046875
        let p5 = binomial_p_value(5, 10);
        assert!((p5 - (638.0 / 1024.0)).abs() < 1e-9, "got {p5}");
    }

    #[test]
    fn large_trial_binomial_p_value_never_overflows_to_nan() {
        // 1050 correct out of 2000 trials (~+2.24 sigma -> p ~ 0.0132)
        let p = binomial_p_value(1050, 2000);
        assert!(p.is_finite(), "expected finite p-value, got {p}");
        assert!(p > 0.0 && p < 1.0, "expected p in (0, 1), got {p}");
        assert!((p - 0.013_19).abs() < 0.002, "unexpected p-value {p}");

        // Extreme tail & trivial cases at large N
        let p_extreme = binomial_p_value(2000, 2000);
        assert!(p_extreme.is_finite() && (0.0..=1.0).contains(&p_extreme));
        let p_zero = binomial_p_value(0, 2000);
        assert_eq!(p_zero, 1.0);
    }

    #[test]
    fn loudness_match_attenuates_only_louder_master() {
        // Track A is -10.0 LUFS (loud modern), Track B is -16.4 LUFS (dynamic original)
        let (ta, tb) = compute_loudness_match_trims(Some(-10.0), Some(-16.4));
        assert!((ta - (-6.4)).abs() < 1e-4, "expected -6.4 dB trim on A, got {ta}");
        assert!(tb.abs() < 1e-4, "expected 0.0 dB trim on B, got {tb}");
    }
}
