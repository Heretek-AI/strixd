//! Embedding pooling and rerank scoring contracts (pure helpers).
//!
//! Adapted from `MBufo` `src/core/pooling_norm.hpp` and
//! `src/core/rerank_score.hpp` at commit
//! `235c2736e5a3eb2a1a9e14245f09733e7db81d3b` (Copyright (c) 2026 gufo
//! contributors, MIT License). See `THIRD_PARTY_NOTICES.md`.
//!
//! Gateway routes proxy `/v1/embeddings`, `/v1/rerank`, and `/v2/rerank`
//! verbatim; these contract helpers are for runner qualification tests,
//! recipe/GGUF metadata mapping, and optional non-default validation.

/// Sequence-to-vector reduction an embedding artifact declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PoolingStrategy {
    /// Last non-padding row (causal decoders with EOS pooling).
    LastToken,
    /// Mean over all rows (bidirectional encoders).
    Mean,
    /// First row (CLS-style encoders).
    Cls,
}

/// Maps a GGUF `<arch>.pooling_type` metadata value onto a strategy.
///
/// llama.cpp convention: `0` = unspecified/none, `1` = mean, `2` = CLS,
/// `3` = last. `0`, unknown, and out-of-range values yield `None`: the
/// caller must refuse the embedding explicitly rather than guess.
#[must_use]
pub const fn pooling_strategy_from_gguf_type(pooling_type: u32) -> Option<PoolingStrategy> {
    match pooling_type {
        1 => Some(PoolingStrategy::Mean),
        2 => Some(PoolingStrategy::Cls),
        3 => Some(PoolingStrategy::LastToken),
        _ => None,
    }
}

/// Reduces row-major `[token_count, dim]` hidden states to one `dim`
/// vector in `out`. Returns `false` (and leaves `out` untouched) when the
/// shapes mismatch or `token_count` is zero.
#[allow(clippy::cast_possible_truncation)]
#[must_use]
pub fn apply_pooling(
    hidden: &[f32],
    token_count: usize,
    dim: usize,
    strategy: PoolingStrategy,
    out: &mut [f32],
) -> bool {
    if dim == 0 || out.len() != dim || token_count == 0 {
        return false;
    }
    let Some(expected) = token_count.checked_mul(dim) else {
        return false;
    };
    if hidden.len() != expected {
        return false;
    }
    match strategy {
        PoolingStrategy::LastToken => {
            let start = (token_count - 1) * dim;
            out.copy_from_slice(&hidden[start..start + dim]);
        }
        PoolingStrategy::Cls => {
            out.copy_from_slice(&hidden[..dim]);
        }
        PoolingStrategy::Mean => {
            for (d, slot) in out.iter_mut().enumerate() {
                let mut acc = 0.0_f64;
                for t in 0..token_count {
                    acc += f64::from(hidden[t * dim + d]);
                }
                let count = f64::from(u32::try_from(token_count).unwrap_or(u32::MAX));
                *slot = (acc / count) as f32;
            }
        }
    }
    true
}

/// Euclidean norm of a vector.
#[must_use]
pub fn vector_norm(vec: &[f32]) -> f64 {
    let acc: f64 = vec
        .iter()
        .map(|value| {
            let value = f64::from(*value);
            value * value
        })
        .sum();
    acc.sqrt()
}

/// Scales `vec` to unit L2 norm in place and returns the pre-norm.
///
/// A zero or non-finite vector is left untouched and reports `0.0`;
/// callers must treat that as an explicit refusal, never as a silent
/// zero embedding.
#[allow(clippy::cast_possible_truncation)]
pub fn l2_normalize(vec: &mut [f32]) -> f64 {
    let norm = vector_norm(vec);
    if !norm.is_finite() || norm <= 0.0 {
        return 0.0;
    }
    let inv = (1.0 / norm) as f32;
    for value in vec.iter_mut() {
        *value *= inv;
    }
    norm
}

/// Logistic sigmoid mapping a raw relevance logit to `(0, 1)`.
#[must_use]
pub fn sigmoid(logit: f32) -> f32 {
    1.0 / (1.0 + (-logit).exp())
}

/// `P("yes")` from yes/no logits (softmax over the two candidates).
///
/// A non-finite input yields `NaN` rather than a silent ranking.
#[must_use]
pub fn yes_no_score(logit_yes: f32, logit_no: f32) -> f32 {
    if !logit_yes.is_finite() || !logit_no.is_finite() {
        return f32::NAN;
    }
    let max_logit = logit_yes.max(logit_no);
    let exp_yes = (logit_yes - max_logit).exp();
    let exp_no = (logit_no - max_logit).exp();
    exp_yes / (exp_yes + exp_no)
}

/// Roberta-style sequence-classification logit:
/// `tanh(cls * dense^T + dense_b) . out_w + out_b`.
///
/// Shape mismatches yield `NaN`, never a silent score.
#[allow(clippy::cast_possible_truncation)]
#[must_use]
pub fn sequence_head_logit(
    cls: &[f32],
    dense_w: &[f32],
    dense_b: &[f32],
    out_w: &[f32],
    out_b: f32,
) -> f32 {
    let hidden = cls.len();
    let Some(matrix_len) = hidden.checked_mul(hidden) else {
        return f32::NAN;
    };
    if hidden == 0
        || dense_w.len() != matrix_len
        || dense_b.len() != hidden
        || out_w.len() != hidden
    {
        return f32::NAN;
    }
    let mut logit = 0.0_f64;
    for j in 0..hidden {
        let mut acc = f64::from(dense_b[j]);
        let row = &dense_w[j * hidden..(j + 1) * hidden];
        for c in 0..hidden {
            acc += f64::from(cls[c]) * f64::from(row[c]);
        }
        logit += acc.tanh() * f64::from(out_w[j]);
    }
    (logit + f64::from(out_b)) as f32
}

/// Descending rank indices with stable ties.
///
/// `top_n == 0` (or `top_n >= scores.len()`) ranks everything.
#[must_use]
pub fn rank_indices(scores: &[f32], top_n: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..scores.len()).collect();
    order.sort_by(|left, right| {
        scores[*right]
            .partial_cmp(&scores[*left])
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    if top_n != 0 && top_n < order.len() {
        order.truncate(top_n);
    }
    order
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gguf_pooling_mapping_refuses_unknown_types() {
        assert_eq!(
            pooling_strategy_from_gguf_type(1),
            Some(PoolingStrategy::Mean)
        );
        assert_eq!(
            pooling_strategy_from_gguf_type(2),
            Some(PoolingStrategy::Cls)
        );
        assert_eq!(
            pooling_strategy_from_gguf_type(3),
            Some(PoolingStrategy::LastToken)
        );
        assert_eq!(pooling_strategy_from_gguf_type(0), None);
        assert_eq!(pooling_strategy_from_gguf_type(4), None);
        assert_eq!(pooling_strategy_from_gguf_type(u32::MAX), None);
    }

    #[test]
    fn pooling_modes_and_shape_refusals() {
        let hidden = [1.0_f32, 2.0, 3.0, 4.0, 5.0, 6.0];
        let mut out = [0.0_f32; 2];
        assert!(apply_pooling(
            &hidden,
            3,
            2,
            PoolingStrategy::LastToken,
            &mut out
        ));
        assert_eq!(out, [5.0, 6.0]);
        assert!(apply_pooling(&hidden, 3, 2, PoolingStrategy::Cls, &mut out));
        assert_eq!(out, [1.0, 2.0]);
        assert!(apply_pooling(
            &hidden,
            3,
            2,
            PoolingStrategy::Mean,
            &mut out
        ));
        assert_eq!(out, [3.0, 4.0]);

        let untouched = [9.0_f32; 2];
        let mut out = untouched;
        assert!(!apply_pooling(
            &hidden,
            0,
            2,
            PoolingStrategy::Mean,
            &mut out
        ));
        assert_eq!(out, untouched);
        assert!(!apply_pooling(
            &hidden,
            3,
            3,
            PoolingStrategy::Mean,
            &mut out
        ));
        assert_eq!(out, untouched);
        let mut wrong_out = [0.0_f32; 3];
        assert!(!apply_pooling(
            &hidden,
            3,
            2,
            PoolingStrategy::Mean,
            &mut wrong_out
        ));
        assert_eq!(wrong_out, [0.0; 3]);
    }

    #[test]
    fn l2_normalize_refuses_zero_and_non_finite_vectors() {
        let mut vec = [3.0_f32, 4.0];
        let norm = l2_normalize(&mut vec);
        assert!((norm - 5.0).abs() < 1e-6);
        assert!((vec[0] - 0.6).abs() < 1e-5);
        assert!((vec[1] - 0.8).abs() < 1e-5);

        let mut zero = [0.0_f32, 0.0];
        assert_eq!(l2_normalize(&mut zero), 0.0);
        assert_eq!(zero, [0.0, 0.0]);

        let mut nan = [f32::NAN, 1.0];
        assert_eq!(l2_normalize(&mut nan), 0.0);
        assert!(nan[0].is_nan());
        assert_eq!(nan[1], 1.0);
    }

    #[test]
    fn rerank_scores_fail_loud_on_non_finite_and_rank_stably() {
        assert!((sigmoid(0.0) - 0.5).abs() < 1e-6);
        assert!((yes_no_score(0.0, 0.0) - 0.5).abs() < 1e-6);
        assert!(yes_no_score(f32::NAN, 1.0).is_nan());
        assert!(yes_no_score(f32::INFINITY, 1.0).is_nan());

        let logit = sequence_head_logit(
            &[1.0, 2.0],
            &[0.0, 0.0, 0.0, 0.0],
            &[0.0, 0.0],
            &[0.0, 0.0],
            0.5,
        );
        assert!((logit - 0.5).abs() < 1e-6);
        assert!(
            sequence_head_logit(&[1.0, 2.0], &[0.0], &[0.0, 0.0], &[0.0, 0.0], 0.0).is_nan(),
            "shape mismatch yields NaN"
        );

        let scores = [0.2_f32, 0.9, 0.9, 0.1];
        assert_eq!(rank_indices(&scores, 0), vec![1, 2, 0, 3]);
        assert_eq!(rank_indices(&scores, 2), vec![1, 2]);
        assert_eq!(rank_indices(&[], 0), Vec::<usize>::new());
    }
}
