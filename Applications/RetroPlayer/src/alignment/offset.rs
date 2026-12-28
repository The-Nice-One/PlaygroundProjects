use super::ctc::{ACOUSTIC_FRAME_MS, ctc_viterbi_align};
use super::text::{VocabSpec, build_line_token_plan, split_words_preserving};
use super::{AlignError, InputLine, ModelKind};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OffsetEstimate {
    pub shift_ms: i64,
    pub baseline_score: f32,
    pub best_score: f32,
}

const MIN_SEARCH_SHIFT_MS: i64 = -30_000;
const MAX_SEARCH_SHIFT_MS: i64 = 45_000;
const COARSE_STEP_MS: i64 = 100;
const FINE_STEP_MS: i64 = 20;
const MIN_ABS_ANCHOR_SCORE: f32 = 0.45;
const MIN_MARGIN_GAIN: f32 = 0.35;
const ANCHOR_CONSISTENCY_GAP: f32 = 0.35;

fn pick_anchor_indices(lines: &[InputLine]) -> (Vec<usize>, Vec<usize>) {
    let valid: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.start_ms.is_some() && l.text.chars().any(|c| c.is_alphabetic()))
        .map(|(i, _)| i)
        .collect();
    if valid.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let early: Vec<usize> = valid.iter().take(3).copied().collect();
    let mid: Vec<usize> = if valid.len() >= 6 {
        let mid_start = (valid.len() * 2) / 5;
        valid.iter().skip(mid_start.max(3)).take(3).copied().collect()
    } else {
        Vec::new()
    };
    (early, mid)
}

fn score_anchor_group(
    log_probs: &[Vec<f32>],
    lines: &[InputLine],
    indices: &[usize],
    vocab: &VocabSpec,
    kind: ModelKind,
    shift_ms: i64,
) -> Option<f32> {
    if indices.is_empty() || log_probs.is_empty() {
        return None;
    }
    let max_frame = log_probs.len() as i64;
    let pad_frames = (500 / ACOUSTIC_FRAME_MS) as i64;
    let blank_id = vocab.blank_id();
    let unif_lp = (1.0 / vocab.vocab_size().max(1) as f32).ln();
    let mut sum_margin = 0.0_f32;
    let mut eligible = 0usize;

    for &idx in indices {
        let line = &lines[idx];
        let words = if line.words.is_empty() {
            split_words_preserving(&line.text)
        } else {
            line.words.clone()
        };
        let plan = build_line_token_plan(idx, &words, vocab, kind);
        if plan.vocab_ids.is_empty() {
            continue;
        }
        let st_ms = line.start_ms?;
        let en_ms = line.end_ms.unwrap_or(st_ms + 3_000).max(st_ms + 400);
        eligible += 1;
        let sf = ((st_ms as i64 + shift_ms) / ACOUSTIC_FRAME_MS as i64) - pad_frames;
        let ef = ((en_ms as i64 + shift_ms) / ACOUSTIC_FRAME_MS as i64) + pad_frames;
        if ef <= 0 || sf >= max_frame {
            continue;
        }
        let sf_u = sf.max(0) as usize;
        let ef_u = ef.min(max_frame) as usize;
        let win = &log_probs[sf_u..ef_u];
        if let Some((path, _)) = ctc_viterbi_align(win, &plan.vocab_ids, blank_id) {
            let mut tok_max_lp = vec![f32::NEG_INFINITY; plan.vocab_ids.len()];
            let mut first_frame: Option<usize> = None;
            for (t, &s) in path.iter().enumerate() {
                if s % 2 == 1 {
                    if first_frame.is_none() {
                        first_frame = Some(t);
                    }
                    let k = s / 2;
                    let lp = win[t][plan.vocab_ids[k]];
                    if lp > tok_max_lp[k] {
                        tok_max_lp[k] = lp;
                    }
                }
            }
            let mut tok_sum = 0.0_f32;
            let mut tok_cnt = 0usize;
            for (k, &lp) in tok_max_lp.iter().enumerate() {
                if plan.token_word_idx[k].is_some() && lp.is_finite() {
                    tok_sum += lp - unif_lp;
                    tok_cnt += 1;
                }
            }
            if tok_cnt > 0 {
                let onset_bonus = first_frame.map_or(0.0, |ft| {
                    let first_ms = (sf_u + ft) as i64 * ACOUSTIC_FRAME_MS as i64;
                    let target_ms = (st_ms as i64 + shift_ms).max(0);
                    let err = (first_ms - target_ms).abs() as f32;
                    0.05 * (1.0 - (err / 2_000.0).min(1.0))
                });
                sum_margin += (tok_sum / tok_cnt as f32) + onset_bonus;
            }
        }
    }

    if eligible == 0 {
        None
    } else {
        Some(sum_margin / eligible as f32)
    }
}

pub fn solve_global_offset(
    log_probs: &[Vec<f32>],
    lines: &[InputLine],
    vocab: &VocabSpec,
    kind: ModelKind,
    cancel_check: &dyn Fn() -> bool,
) -> Result<Option<OffsetEstimate>, AlignError> {
    let (early_idx, mid_idx) = pick_anchor_indices(lines);
    if early_idx.is_empty() {
        return Ok(None);
    }

    let baseline_early = score_anchor_group(log_probs, lines, &early_idx, vocab, kind, 0);
    let baseline_mid = score_anchor_group(log_probs, lines, &mid_idx, vocab, kind, 0);

    let mut best_early: Option<(i64, f32)> = None;
    let mut best_mid: Option<(i64, f32)> = None;
    let mut best_joint: Option<(i64, f32)> = None;

    for shift in (MIN_SEARCH_SHIFT_MS..=MAX_SEARCH_SHIFT_MS).step_by(COARSE_STEP_MS as usize) {
        if cancel_check() {
            return Err(AlignError::Cancelled);
        }
        let se = score_anchor_group(log_probs, lines, &early_idx, vocab, kind, shift);
        let sm = score_anchor_group(log_probs, lines, &mid_idx, vocab, kind, shift);
        if let Some(v) = se {
            if best_early.map_or(true, |(_, bs)| v > bs) {
                best_early = Some((shift, v));
            }
        }
        if let Some(v) = sm {
            if best_mid.map_or(true, |(_, bs)| v > bs) {
                best_mid = Some((shift, v));
            }
        }
        if let (Some(ve), Some(vm)) = (se, sm) {
            let joint = (ve + vm) * 0.5;
            if best_joint.map_or(true, |(_, bj)| joint > bj) {
                best_joint = Some((shift, joint));
            }
        }
    }

    let base_e = baseline_early.unwrap_or(f32::NEG_INFINITY);

    if !mid_idx.is_empty() {
        if let (Some((coarse_j, _)), Some((_, max_e_coarse)), Some((_, max_m_coarse))) =
            (best_joint, best_early, best_mid)
        {
            let mut fine_best = (coarse_j, f32::NEG_INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
            for shift in
                ((coarse_j - COARSE_STEP_MS)..=(coarse_j + COARSE_STEP_MS)).step_by(FINE_STEP_MS as usize)
            {
                if let (Some(ve), Some(vm)) = (
                    score_anchor_group(log_probs, lines, &early_idx, vocab, kind, shift),
                    score_anchor_group(log_probs, lines, &mid_idx, vocab, kind, shift),
                ) {
                    let vj = (ve + vm) * 0.5;
                    if vj > fine_best.1 {
                        fine_best = (shift, vj, ve, vm);
                    }
                }
            }

            let base_m = baseline_mid.unwrap_or(f32::NEG_INFINITY);
            let base_j = if base_e.is_finite() && base_m.is_finite() {
                (base_e + base_m) * 0.5
            } else {
                base_e
            };

            let early_peaked = base_e.is_finite() && (max_e_coarse - base_e) >= MIN_MARGIN_GAIN;
            let mid_peaked = base_m.is_finite() && (max_m_coarse - base_m) >= MIN_MARGIN_GAIN;

            if fine_best.1 < MIN_ABS_ANCHOR_SCORE {
                return Ok(None);
            }
            if (early_peaked && (max_e_coarse - fine_best.2) > ANCHOR_CONSISTENCY_GAP)
                || (mid_peaked && (max_m_coarse - fine_best.3) > ANCHOR_CONSISTENCY_GAP)
            {
                log::debug!(
                    "Anchor disagreement on offset probe at {}ms: early gap={:.3}, mid gap={:.3}",
                    fine_best.0,
                    max_e_coarse - fine_best.2,
                    max_m_coarse - fine_best.3
                );
                return Ok(None);
            }

            if fine_best.1 - base_j < MIN_MARGIN_GAIN {
                return Ok(Some(OffsetEstimate {
                    shift_ms: 0,
                    baseline_score: base_j,
                    best_score: base_j,
                }));
            }

            return Ok(Some(OffsetEstimate {
                shift_ms: fine_best.0,
                baseline_score: base_j,
                best_score: fine_best.1,
            }));
        }
    }

    let Some((coarse_early, _)) = best_early else {
        return Ok(None);
    };
    let mut fine_early = (coarse_early, f32::NEG_INFINITY);
    for shift in ((coarse_early - COARSE_STEP_MS)..=(coarse_early + COARSE_STEP_MS))
        .step_by(FINE_STEP_MS as usize)
    {
        if let Some(se) = score_anchor_group(log_probs, lines, &early_idx, vocab, kind, shift) {
            if se > fine_early.1 {
                fine_early = (shift, se);
            }
        }
    }

    if fine_early.1 < MIN_ABS_ANCHOR_SCORE {
        return Ok(None);
    }

    if fine_early.1 - base_e < MIN_MARGIN_GAIN {
        return Ok(Some(OffsetEstimate {
            shift_ms: 0,
            baseline_score: base_e,
            best_score: base_e,
        }));
    }

    Ok(Some(OffsetEstimate {
        shift_ms: fine_early.0,
        baseline_score: base_e,
        best_score: fine_early.1,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_VOCAB: &str = r#"{"<blank>":0,"<pad>":1,"</s>":2,"<unk>":3,"h":4,"e":5,"l":6,"o":7,"w":8,"r":9,"d":10,"m":11,"i":12}"#;

    fn plant_word_spans(mat: &mut [Vec<f32>], vocab: &VocabSpec, offset_frames: usize, high_p: f32) {
        let letters = ['h', 'e', 'l', 'l', 'o', 'w', 'o', 'r', 'd'];
        let mut cursor = offset_frames;
        for (idx, ch) in letters.iter().enumerate() {
            if idx == 3 {
                cursor += 2;
            }
            let id = vocab.char_id(*ch).unwrap();
            for t in cursor..(cursor + 4).min(mat.len()) {
                let other = (1.0 - high_p) / (vocab.vocab_size() - 1) as f32;
                for v in 0..vocab.vocab_size() {
                    mat[t][v] = if v == id { high_p.ln() } else { other.ln() };
                }
            }
            cursor += 5;
        }
    }

    fn base_matrix(t_len: usize, vocab: &VocabSpec, high_p: f32) -> Vec<Vec<f32>> {
        let v_len = vocab.vocab_size();
        let blank = vocab.blank_id();
        let other = (1.0 - high_p) / (v_len - 1) as f32;
        vec![
            (0..v_len)
                .map(|v| if v == blank { high_p.ln() } else { other.ln() })
                .collect();
            t_len
        ]
    }

    #[test]
    fn test_offset_solver_detects_intro_keeps_clean_and_rejects_divergent_solo() {
        let vocab = VocabSpec::from_json_str(TEST_VOCAB).unwrap();
        let lines: Vec<InputLine> = (0..8)
            .map(|i| InputLine {
                text: "hello word".into(),
                start_ms: Some(10_000 + i * 10_000),
                end_ms: Some(12_000 + i * 10_000),
                words: vec!["hello".into(), "word".into()],
            })
            .collect();

        let mut mat1 = base_matrix(6500, &vocab, 0.88);
        for l in &lines {
            plant_word_spans(
                &mut mat1,
                &vocab,
                ((l.start_ms.unwrap() + 14_000) / 20) as usize,
                0.90,
            );
        }
        let est1 = solve_global_offset(&mat1, &lines, &vocab, ModelKind::MmsMultilingual, &|| false)
            .unwrap()
            .unwrap();
        assert!((est1.shift_ms - 14_000).abs() <= 200, "got {}", est1.shift_ms);

        let mut mat2 = base_matrix(6500, &vocab, 0.88);
        for l in &lines {
            plant_word_spans(&mut mat2, &vocab, (l.start_ms.unwrap() / 20) as usize, 0.90);
        }
        let est2 = solve_global_offset(&mat2, &lines, &vocab, ModelKind::MmsMultilingual, &|| false)
            .unwrap()
            .unwrap();
        assert_eq!(est2.shift_ms, 0);

        let mut mat3 = base_matrix(6500, &vocab, 0.88);
        for (idx, l) in lines.iter().enumerate() {
            let add = if idx < 3 { 4_000 } else { 18_000 };
            plant_word_spans(
                &mut mat3,
                &vocab,
                ((l.start_ms.unwrap() + add) / 20) as usize,
                0.90,
            );
        }
        let est3 =
            solve_global_offset(&mat3, &lines, &vocab, ModelKind::MmsMultilingual, &|| false)
                .unwrap();
        assert!(est3.is_none(), "expected None on divergent solo, got {:?}", est3);
    }

    #[test]
    fn test_offset_solver_handles_realistic_sparse_emissions_and_rejects_noise() {
        let vocab = VocabSpec::from_json_str(TEST_VOCAB).unwrap();
        let phrases = [
            ("hello word", &['h', 'e', 'l', 'l', 'o', 'w', 'o', 'r', 'd'][..]),
            ("mild hero", &['m', 'i', 'l', 'd', 'h', 'e', 'r', 'o'][..]),
        ];
        let lines: Vec<InputLine> = (0..8)
            .map(|i| {
                let text = phrases[i % phrases.len()].0;
                let words = text.split_whitespace().map(str::to_string).collect();
                InputLine {
                    text: text.into(),
                    start_ms: Some(15_000 + i as u64 * 12_000),
                    end_ms: Some(17_000 + i as u64 * 12_000),
                    words,
                }
            })
            .collect();

        let mut mat = base_matrix(6500, &vocab, 0.90);
        for (i, l) in lines.iter().enumerate() {
            let mut cur = ((l.start_ms.unwrap() - 8_400) / 20) as usize;
            let letters = phrases[i % phrases.len()].1;
            for (idx, ch) in letters.iter().enumerate() {
                if idx == 3 {
                    cur += 2;
                }
                let id = vocab.char_id(*ch).unwrap();
                let p_char = 0.35_f32;
                let p_blank = 0.55_f32;
                let other = (1.0 - p_char - p_blank) / (vocab.vocab_size() - 2) as f32;
                for v in 0..vocab.vocab_size() {
                    mat[cur][v] = if v == id {
                        p_char.ln()
                    } else if v == vocab.blank_id() {
                        p_blank.ln()
                    } else {
                        other.ln()
                    };
                }
                cur += 4;
            }
        }
        let est = solve_global_offset(&mat, &lines, &vocab, ModelKind::MmsMultilingual, &|| false)
            .unwrap()
            .unwrap();
        assert!(
            (est.shift_ms - (-8_400)).abs() <= 200,
            "expected -8400ms shift on sparse singing matrix, got {}",
            est.shift_ms
        );

        let noise = base_matrix(6500, &vocab, 1.0 / vocab.vocab_size() as f32);
        let est_noise =
            solve_global_offset(&noise, &lines, &vocab, ModelKind::MmsMultilingual, &|| false)
                .unwrap();
        assert!(
            est_noise.is_none(),
            "expected None on uniform noise, got {:?}",
            est_noise
        );
    }
}
