//! Speed of a model that is not measured, from another one measured here.
//!
//! Decoding reads all weights once per token, so on the same CPU and memory
//! tokens/s is inversely proportional to the size of the model file. Checked
//! only for the conditions below (docs/lm-speed-estimate-2026-12-17.ja.md);
//! anything else stays unknown. Extend them with
//! scripts/eval-lm-speed-estimate.mjs, not by analogy.
use crate::catalog::Model;

/// 9 of 10 checks were within this, for the worst pair of models.
pub(crate) const ERROR_PERCENT: u32 = 16;

const CPUS: &[(&str, usize)] = &[("AMD Ryzen 9 7950X 16-Core Processor", 32)];
const ENGINE: &str = "b13358";
const CTX: u32 = 8192;
const THREADS: u32 = 8;
/// Highest load average at the start of a checked measurement. With 24 other
/// busy threads, neither the estimate nor the measurement itself was repeatable.
const MAX_LOAD: f64 = 10.0;
/// Files that were measured. A new pin has to be checked again.
const WEIGHTS: &[&str] = &[
    "9465e63a22add5354d9bb4b99e90117043c7124007664907259bd16d043bb031",
    "061b54daade076b5d3362dac252678d17da8c68f07560be70818cace6590cb1a",
    "7485fe6f11af29433bc51cab58009521f205840f5b4ae3a32fa7f92e8534fdf5",
];

#[derive(Clone, Copy)]
pub(crate) struct Conditions<'a> {
    pub cpu: Option<&'a str>,
    pub logical_cpus: Option<usize>,
    pub engine: &'a str,
    pub ctx: u32,
    pub threads: u32,
}

/// A recorded CPU benchmark of this machine.
#[derive(Clone, Copy)]
pub(crate) struct Measured {
    pub rate: f64,
    /// Load average when the benchmark started.
    pub load: Option<f64>,
    /// When the record was written, in seconds since 1970.
    pub at: Option<u64>,
}

/// Whether a measurement started on a quiet machine: the load per CPU thread of
/// the checked measurements (`MAX_LOAD` on 32). `None` if that is not known.
/// This only labels and orders saved speeds; `speed` has its own conditions.
pub(crate) fn low_load(load: Option<f64>, logical_cpus: Option<usize>) -> Option<bool> {
    Some(load? <= MAX_LOAD * logical_cpus? as f64 / 32.0)
}

/// The estimate and the model it is based on.
pub(crate) fn speed<'a>(
    on: Conditions,
    target: &Model,
    measured: &[(&'a Model, Measured)],
) -> Option<(f64, &'a Model)> {
    let checked = |model: &Model| WEIGHTS.contains(&model.sha256);
    let known = CPUS
        .iter()
        .any(|(cpu, count)| on.cpu == Some(*cpu) && on.logical_cpus == Some(*count))
        && (on.engine, on.ctx, on.threads) == (ENGINE, CTX, THREADS)
        && checked(target);
    // The largest one: its longer steps are the least sensitive to noise.
    let (anchor, found) = measured
        .iter()
        .filter(|(model, found)| {
            known
                && checked(model)
                && model.sha256 != target.sha256
                && found.load.is_some_and(|load| load <= MAX_LOAD)
        })
        .max_by_key(|(model, _)| model.size)?;
    Some((found.rate * anchor.size as f64 / target.size as f64, anchor))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{catalog::MODELS, engine};

    const HERE: Conditions = Conditions {
        cpu: Some("AMD Ryzen 9 7950X 16-Core Processor"),
        logical_cpus: Some(32),
        engine: ENGINE,
        ctx: CTX,
        threads: THREADS,
    };
    const IDLE: Measured = Measured {
        rate: 24.0,
        load: Some(2.0),
        at: None,
    };

    #[test]
    fn scales_with_the_file_size_from_the_largest_measured_model() {
        let [small, middle, large] = MODELS else {
            panic!("check the estimate for the new catalog")
        };
        let (rate, from) = speed(HERE, large, &[(small, IDLE), (middle, IDLE)]).unwrap();
        assert_eq!(from.alias(), "qwen3:1.7b");
        assert!((rate - 24.0 * middle.size as f64 / large.size as f64).abs() < 1e-9);
        assert!(speed(HERE, small, &[(small, IDLE)]).is_none());
        assert!(speed(HERE, small, &[]).is_none());
    }

    #[test]
    fn unchecked_conditions_stay_unknown() {
        let base = [(&MODELS[0], IDLE)];
        let target = &MODELS[2];
        assert!(speed(HERE, target, &base).is_some());
        for on in [
            Conditions { cpu: None, ..HERE },
            Conditions {
                cpu: Some("AMD Ryzen 7 7700X 8-Core Processor"),
                ..HERE
            },
            Conditions {
                logical_cpus: Some(8),
                ..HERE
            },
            Conditions {
                engine: "b99999",
                ..HERE
            },
            Conditions { ctx: 4096, ..HERE },
            Conditions { threads: 4, ..HERE },
        ] {
            assert!(speed(on, target, &base).is_none());
        }
        for load in [None, Some(MAX_LOAD + 1.0)] {
            let busy = Measured { load, ..IDLE };
            assert!(speed(HERE, target, &[(&MODELS[0], busy)]).is_none());
        }
        let other = Model {
            sha256: "other",
            ..MODELS[2]
        };
        assert!(speed(HERE, &other, &base).is_none());
    }

    #[test]
    fn low_load_scales_with_the_cpu_and_is_not_guessed() {
        assert_eq!(low_load(Some(10.0), Some(32)), Some(true));
        assert_eq!(low_load(Some(10.1), Some(32)), Some(false));
        assert_eq!(low_load(Some(10.0), Some(8)), Some(false));
        assert_eq!(low_load(None, Some(32)), None);
        assert_eq!(low_load(Some(1.0), None), None);
    }

    #[test]
    fn the_checked_engine_and_weights_are_the_pinned_ones() {
        // Fails when a pin moves: measure again, then update the constants.
        assert_eq!(engine::BUILD, ENGINE);
        assert!(MODELS.iter().all(|model| WEIGHTS.contains(&model.sha256)));
        assert_eq!(crate::DEFAULT_CONTEXT_TOKENS, CTX);
    }
}
