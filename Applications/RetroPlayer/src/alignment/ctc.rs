use super::audio::{build_acoustic_chunk_schedule, normalize_zero_mean_unit_var};
use super::backend::InferenceBackend;
use super::text::{
    TrackTokenPlan, VocabSpec, build_line_token_plan, build_track_token_plan,
    split_words_preserving,
};
use super::{AlignError, AlignedLine, AlignedWord, ConfidenceMode, InputLine, ModelKind};

pub const ACOUSTIC_FRAME_MS: u64 = 20;
const SENTENCE_PAD_MS: u64 = 1_200;
const SENTENCE_TAIL_TOLERANCE_MS: u64 = 160;

pub fn calibrated_confidence(ll_margin: f32, cond_peak: f32, collapse_frac: f32) -> f32 {
    let ll_score = if ll_margin <= 0.0 {
        0.0
    } else {
        (ll_margin / (ll_margin + 0.25)).clamp(0.0, 1.0)
    };
    let cond_score = ((cond_peak - 0.10) / 0.45).clamp(0.0, 1.0);
    (0.65 * ll_score + 0.35 * cond_score - collapse_frac * 0.25).clamp(0.0, 1.0)
}

pub fn extract_sentence_window_log_probs(
    mono_16khz: &[f32],
    lines: &[InputLine],
    backend: &mut dyn InferenceBackend,
    cancel_check: &dyn Fn() -> bool,
) -> Result<Vec<Vec<f32>>, AlignError> {
    if mono_16khz.is_empty() {
        return Ok(Vec::new());
    }
    let total_frames = mono_16khz.len().div_ceil(320);
    let mut out: Vec<Vec<f32>> = vec![Vec::new(); total_frames];

    let mut i = 0usize;
    while i < lines.len() {
        if cancel_check() {
            return Err(AlignError::Cancelled);
        }
        let st_ms = lines[i].start_ms.unwrap_or(0);
        let mut end_ms = lines[i].end_ms.unwrap_or(st_ms + 4_000);
        while i + 1 < lines.len() {
            let next_end = lines[i + 1].end_ms.unwrap_or(end_ms + 4_000);
            if next_end.saturating_sub(st_ms) <= 14_000 {
                end_ms = next_end;
                i += 1;
            } else {
                break;
            }
        }

        let start_frame = ((st_ms.saturating_sub(1_500) as usize) * 16 / 320)
            .min(mono_16khz.len() / 320);
        let s_samp = start_frame * 320;
        let e_samp = (((end_ms + 1_500) as usize * 16) + 80).min(mono_16khz.len());
        if e_samp > s_samp + 640 {
            let norm = normalize_zero_mean_unit_var(&mono_16khz[s_samp..e_samp]);
            let logits = backend.run_acoustic(&norm)?;
            for (df, row) in logits.into_iter().enumerate() {
                let f = start_frame + df;
                if f < out.len() && out[f].is_empty() {
                    out[f] = log_softmax_frame(&row);
                }
            }
        }
        i += 1;
    }

    if let Some(dim) = out.iter().find(|v| !v.is_empty()).map(|v| v.len()) {
        let uniform = vec![(1.0_f32 / dim as f32).ln(); dim];
        for row in &mut out {
            if row.is_empty() {
                *row = uniform.clone();
            }
        }
        Ok(out)
    } else {
        extract_chunked_log_probs(mono_16khz, backend, cancel_check)
    }
}

pub fn log_softmax_frame(logits: &[f32]) -> Vec<f32> {
    if logits.is_empty() {
        return Vec::new();
    }
    let max_val = logits.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let sum_exp: f32 = logits.iter().map(|&v| (v - max_val).exp()).sum();
    let lse = max_val + sum_exp.ln();
    logits.iter().map(|&v| v - lse).collect()
}

pub fn extract_chunked_log_probs(
    mono_16khz: &[f32],
    backend: &mut dyn InferenceBackend,
    cancel_check: &dyn Fn() -> bool,
) -> Result<Vec<Vec<f32>>, AlignError> {
    let schedule = build_acoustic_chunk_schedule(mono_16khz.len());
    let mut stitched = Vec::new();

    for win in schedule {
        if cancel_check() {
            return Err(AlignError::Cancelled);
        }
        let len = win.end_sample - win.start_sample;
        let mut raw = vec![0.0_f32; len];
        let avail_end = win.end_sample.min(mono_16khz.len());
        if avail_end > win.start_sample {
            let copy_len = avail_end - win.start_sample;
            raw[..copy_len].copy_from_slice(&mono_16khz[win.start_sample..avail_end]);
        }
        let norm = normalize_zero_mean_unit_var(&raw);
        let logits = backend.run_acoustic(&norm)?;
        if logits.len() < win.left_trim_frames + win.keep_frames {
            return Err(AlignError::Inference(format!(
                "acoustic model returned {} frames, expected at least {}",
                logits.len(),
                win.left_trim_frames + win.keep_frames
            )));
        }
        let end = win.left_trim_frames + win.keep_frames;
        for frame in &logits[win.left_trim_frames..end] {
            stitched.push(log_softmax_frame(frame));
        }
    }

    Ok(stitched)
}

pub fn ctc_viterbi_align(
    log_probs: &[Vec<f32>],
    tokens: &[usize],
    blank_id: usize,
) -> Option<(Vec<usize>, f32)> {
    let t_len = log_probs.len();
    let l_len = tokens.len();
    if t_len == 0 || l_len == 0 {
        return None;
    }
    let required_repeats = tokens.windows(2).filter(|w| w[0] == w[1]).count();
    if t_len < l_len + required_repeats {
        return None;
    }

    let s_len = 2 * l_len + 1;
    let neg_inf = -1.0e30_f32;
    let mut prev = vec![neg_inf; s_len];
    let mut curr = vec![neg_inf; s_len];
    let mut back = vec![vec![0_u32; s_len]; t_len];

    let label_at = |s: usize| -> usize {
        if s % 2 == 0 {
            blank_id
        } else {
            tokens[s / 2]
        }
    };

    prev[0] = log_probs[0][blank_id];
    prev[1] = log_probs[0][tokens[0]];

    for t in 1..t_len {
        curr.fill(neg_inf);
        let frame = &log_probs[t];
        for s in 0..s_len {
            let emit = frame[label_at(s)];
            let mut best = prev[s];
            let mut best_prev = s;

            if s >= 1 && prev[s - 1] > best {
                best = prev[s - 1];
                best_prev = s - 1;
            }
            if s >= 2 && s % 2 == 1 {
                let k = s / 2;
                if k >= 1 && tokens[k] != tokens[k - 1] && prev[s - 2] > best {
                    best = prev[s - 2];
                    best_prev = s - 2;
                }
            }

            if best > neg_inf * 0.5 {
                curr[s] = best + emit;
                back[t][s] = best_prev as u32;
            }
        }
        std::mem::swap(&mut prev, &mut curr);
    }

    let end_s = if prev[s_len - 1] >= prev[s_len - 2] {
        s_len - 1
    } else {
        s_len - 2
    };
    let total_score = prev[end_s];
    if total_score <= neg_inf * 0.5 {
        return None;
    }

    let mut path = vec![0_usize; t_len];
    let mut s = end_s;
    for t in (0..t_len).rev() {
        path[t] = s;
        if t > 0 {
            s = back[t][s] as usize;
        }
    }
    Some((path, total_score))
}

fn reconstruct_word_timings(
    word_texts: &[String],
    word_has_tokens: &[bool],
    vocab_ids: &[usize],
    token_word_idx: &[Option<usize>],
    path: &[usize],
    log_probs: &[Vec<f32>],
    vocab: &VocabSpec,
    base_ms: u64,
) -> (Vec<AlignedWord>, f32) {
    let l_len = vocab_ids.len();
    let blank_id = vocab.blank_id();
    let unif_lp = (1.0 / vocab.vocab_size().max(1) as f32).ln();

    let mut tok_start = vec![None::<usize>; l_len];
    let mut tok_end = vec![None::<usize>; l_len];
    let mut tok_max_lp = vec![f32::NEG_INFINITY; l_len];
    let mut tok_max_cond = vec![0.0_f32; l_len];

    for (t, &s) in path.iter().enumerate() {
        if s % 2 == 1 {
            let k = s / 2;
            if tok_start[k].is_none() {
                tok_start[k] = Some(t);
            }
            tok_end[k] = Some(t + 1);
            let lp = log_probs[t][vocab_ids[k]];
            let p = lp.exp();
            let nonblank = (1.0 - log_probs[t][blank_id].exp()).max(1.0e-4);
            tok_max_lp[k] = tok_max_lp[k].max(lp);
            tok_max_cond[k] = tok_max_cond[k].max((p / nonblank).min(1.0));
        }
    }

    let mut word_bounds: Vec<Option<(usize, usize)>> = vec![None; word_texts.len()];
    let mut w_lp_sum = vec![0.0_f32; word_texts.len()];
    let mut w_cond_sum = vec![0.0_f32; word_texts.len()];
    let mut tok_counts = vec![0_usize; word_texts.len()];
    for k in 0..l_len {
        if let (Some(w), Some(s), Some(e)) = (token_word_idx[k], tok_start[k], tok_end[k]) {
            tok_counts[w] += 1;
            if tok_max_lp[k].is_finite() {
                w_lp_sum[w] += tok_max_lp[k] - unif_lp;
            }
            w_cond_sum[w] += tok_max_cond[k];
            word_bounds[w] = match word_bounds[w] {
                None => Some((s, e)),
                Some((ps, pe)) => Some((ps.min(s), pe.max(e))),
            };
        }
    }

    let mut words = vec![
        AlignedWord {
            text: String::new(),
            start_ms: 0,
            end_ms: 0,
            confidence: 0.0,
        };
        word_texts.len()
    ];

    let mut collapsed_penalty_count = 0usize;
    let mut total_ll_margin = 0.0_f32;
    let mut total_cond = 0.0_f32;
    let mut total_tokens = 0usize;

    for w in 0..word_texts.len() {
        if let Some((s, e)) = word_bounds[w] {
            let start_ms = base_ms + s as u64 * ACOUSTIC_FRAME_MS;
            let end_ms = base_ms + e as u64 * ACOUSTIC_FRAME_MS;
            if tok_counts[w] >= 4 && e.saturating_sub(s) <= 2 {
                collapsed_penalty_count += 1;
            }
            let w_cnt = tok_counts[w].max(1) as f32;
            let w_llm = w_lp_sum[w] / w_cnt;
            let w_cond = w_cond_sum[w] / w_cnt;
            total_ll_margin += w_lp_sum[w];
            total_cond += w_cond_sum[w];
            total_tokens += tok_counts[w];
            words[w] = AlignedWord {
                text: word_texts[w].clone(),
                start_ms,
                end_ms,
                confidence: calibrated_confidence(w_llm, w_cond, 0.0),
            };
        }
    }

    for w in 0..word_texts.len() {
        if !word_has_tokens[w] || word_bounds[w].is_none() {
            let prev_end = (0..w)
                .rev()
                .find_map(|p| word_bounds[p].map(|(_, e)| base_ms + e as u64 * ACOUSTIC_FRAME_MS));
            let next_start = ((w + 1)..word_texts.len())
                .find_map(|n| word_bounds[n].map(|(s, _)| base_ms + s as u64 * ACOUSTIC_FRAME_MS));
            let (st, en) = match (prev_end, next_start) {
                (Some(p), Some(n)) => (p, n.max(p + ACOUSTIC_FRAME_MS)),
                (Some(p), None) => (p, p + ACOUSTIC_FRAME_MS),
                (None, Some(n)) => (n.saturating_sub(ACOUSTIC_FRAME_MS), n),
                (None, None) => (base_ms, base_ms + ACOUSTIC_FRAME_MS),
            };
            words[w] = AlignedWord {
                text: word_texts[w].clone(),
                start_ms: st,
                end_ms: en,
                confidence: 0.5,
            };
        }
    }

    for w in 1..words.len() {
        if words[w].start_ms < words[w - 1].start_ms {
            words[w].start_ms = words[w - 1].end_ms;
        }
        if words[w].end_ms < words[w].start_ms {
            words[w].end_ms = words[w].start_ms;
        }
    }

    let valid_words = word_has_tokens.iter().filter(|&&h| h).count();
    let mean_conf = if valid_words == 0 || total_tokens == 0 {
        0.0
    } else {
        let collapse_frac = collapsed_penalty_count as f32 / valid_words as f32;
        calibrated_confidence(
            total_ll_margin / total_tokens as f32,
            total_cond / total_tokens as f32,
            collapse_frac,
        )
    };
    (words, mean_conf)
}

fn aggregate_sentence_confidence(confs: &[f32], mode: ConfidenceMode) -> f32 {
    if confs.is_empty() {
        return 0.0;
    }
    match mode {
        ConfidenceMode::Mean => confs.iter().sum::<f32>() / confs.len() as f32,
        ConfidenceMode::Top50 => {
            let mut sorted = confs.to_vec();
            sorted.sort_by(|a, b| a.total_cmp(b));
            let k = sorted.len().div_ceil(2);
            sorted[sorted.len() - k..].iter().sum::<f32>() / k as f32
        }
    }
}

pub fn align_sentence_lines(
    log_probs: &[Vec<f32>],
    lines: &[InputLine],
    vocab: &VocabSpec,
    kind: ModelKind,
    shift_ms: i64,
) -> Result<(Vec<AlignedLine>, f32), AlignError> {
    align_sentence_lines_with_mode(log_probs, lines, vocab, kind, shift_ms, ConfidenceMode::Mean)
}

pub fn align_sentence_lines_with_mode(
    log_probs: &[Vec<f32>],
    lines: &[InputLine],
    vocab: &VocabSpec,
    kind: ModelKind,
    shift_ms: i64,
    mode: ConfidenceMode,
) -> Result<(Vec<AlignedLine>, f32), AlignError> {
    if log_probs.is_empty() || lines.is_empty() {
        return Err(AlignError::DisabledOrEmptyInput);
    }
    let max_frame = log_probs.len();
    let pad_frames = (SENTENCE_PAD_MS / ACOUSTIC_FRAME_MS) as usize;
    let tail_tol = (SENTENCE_TAIL_TOLERANCE_MS / ACOUSTIC_FRAME_MS) as usize;

    let mut raw_ranges: Vec<(usize, usize)> = Vec::with_capacity(lines.len());
    for (idx, line) in lines.iter().enumerate() {
        let st_ms = ((line.start_ms.unwrap_or(0) as i64) + shift_ms).max(0) as u64;
        let en_ms = line
            .end_ms
            .map(|e| ((e as i64) + shift_ms).max(st_ms as i64 + 200) as u64)
            .unwrap_or_else(|| {
                lines
                    .get(idx + 1)
                    .and_then(|n| n.start_ms)
                    .map(|ns| ((ns as i64) + shift_ms).max(st_ms as i64 + 200) as u64)
                    .unwrap_or(st_ms + 4_000)
            });
        let sf = (st_ms / ACOUSTIC_FRAME_MS) as usize;
        let ef = (en_ms / ACOUSTIC_FRAME_MS) as usize;
        raw_ranges.push((sf.min(max_frame), ef.min(max_frame).max(sf.min(max_frame))));
    }

    let mut aligned_lines = Vec::with_capacity(lines.len());
    let mut line_confs = Vec::with_capacity(lines.len());
    let mut prev_end_ms = 0u64;

    for (idx, line) in lines.iter().enumerate() {
        let words = if line.words.is_empty() {
            split_words_preserving(&line.text)
        } else {
            line.words.clone()
        };
        let plan = build_line_token_plan(idx, &words, vocab, kind);
        let (orig_s, orig_e) = raw_ranges[idx];
        let min_s = if idx > 0 {
            (prev_end_ms / ACOUSTIC_FRAME_MS) as usize
        } else {
            0
        };
        let max_e = if idx + 1 < lines.len() {
            (raw_ranges[idx + 1].0 + tail_tol).min(max_frame)
        } else {
            max_frame
        };

        let win_s = orig_s.saturating_sub(pad_frames).max(min_s).min(max_frame);
        let win_e = (orig_e + pad_frames).min(max_e).max(win_s).min(max_frame);
        let base_ms = win_s as u64 * ACOUSTIC_FRAME_MS;

        if !plan.vocab_ids.is_empty() && win_e > win_s {
            if let Some((path, _)) = ctc_viterbi_align(
                &log_probs[win_s..win_e],
                &plan.vocab_ids,
                vocab.blank_id(),
            ) {
                let (mut w_out, conf) = reconstruct_word_timings(
                    &plan.words,
                    &plan.word_has_tokens,
                    &plan.vocab_ids,
                    &plan.token_word_idx,
                    &path,
                    &log_probs[win_s..win_e],
                    vocab,
                    base_ms,
                );
                for w in &mut w_out {
                    if w.start_ms < prev_end_ms {
                        w.start_ms = prev_end_ms;
                    }
                    if w.end_ms < w.start_ms {
                        w.end_ms = w.start_ms;
                    }
                }
                let l_start = w_out
                    .first()
                    .map(|w| w.start_ms)
                    .unwrap_or(orig_s as u64 * ACOUSTIC_FRAME_MS)
                    .max(prev_end_ms);
                let l_end = w_out
                    .last()
                    .map(|w| w.end_ms)
                    .unwrap_or(l_start + 100)
                    .max(l_start + 100);
                prev_end_ms = l_end;
                line_confs.push(conf);
                aligned_lines.push(AlignedLine {
                    text: line.text.clone(),
                    start_ms: l_start,
                    end_ms: l_end,
                    words: w_out,
                    confidence: conf,
                });
                continue;
            }
        }

        let fallback_start = (orig_s as u64 * ACOUSTIC_FRAME_MS).max(prev_end_ms);
        let fallback_end = (orig_e as u64 * ACOUSTIC_FRAME_MS).max(fallback_start + 500);
        prev_end_ms = fallback_end;
        let fallback_words = words
            .into_iter()
            .map(|text| AlignedWord {
                text,
                start_ms: fallback_start,
                end_ms: fallback_end,
                confidence: 0.5,
            })
            .collect();
        aligned_lines.push(AlignedLine {
            text: line.text.clone(),
            start_ms: fallback_start,
            end_ms: fallback_end,
            words: fallback_words,
            confidence: 0.5,
        });
    }

    let track_conf = aggregate_sentence_confidence(&line_confs, mode);
    Ok((aligned_lines, track_conf))
}

pub fn align_plain_lines(
    log_probs: &[Vec<f32>],
    lines: &[InputLine],
    vocab: &VocabSpec,
    kind: ModelKind,
) -> Result<(Vec<AlignedLine>, f32), AlignError> {
    if log_probs.is_empty() || lines.is_empty() {
        return Err(AlignError::DisabledOrEmptyInput);
    }
    let TrackTokenPlan {
        global_words,
        vocab_ids,
        token_word_idx,
    } = build_track_token_plan(lines, vocab, kind);
    if vocab_ids.is_empty() {
        return Err(AlignError::DisabledOrEmptyInput);
    }

    let (path, _) = ctc_viterbi_align(log_probs, &vocab_ids, vocab.blank_id())
        .ok_or_else(|| AlignError::Inference("CTC Viterbi failed on full plain track".into()))?;

    let word_texts: Vec<String> = global_words.iter().map(|(_, _, t, _)| t.clone()).collect();
    let word_has_tokens: Vec<bool> = global_words.iter().map(|(_, _, _, h)| *h).collect();
    let (all_words, track_conf) = reconstruct_word_timings(
        &word_texts,
        &word_has_tokens,
        &vocab_ids,
        &token_word_idx,
        &path,
        log_probs,
        vocab,
        0,
    );

    let mut per_line: Vec<Vec<AlignedWord>> = vec![Vec::new(); lines.len()];
    for (g_idx, (line_idx, _, _, _)) in global_words.into_iter().enumerate() {
        per_line[line_idx].push(all_words[g_idx].clone());
    }

    let mut aligned_lines = Vec::with_capacity(lines.len());
    let track_end_ms = log_probs.len() as u64 * ACOUSTIC_FRAME_MS;
    for (idx, line) in lines.iter().enumerate() {
        let words = std::mem::take(&mut per_line[idx]);
        let line_conf = if words.is_empty() {
            0.0
        } else {
            words.iter().map(|w| w.confidence).sum::<f32>() / words.len() as f32
        };
        let fallback_ms = aligned_lines
            .last()
            .map(|l: &AlignedLine| l.end_ms)
            .unwrap_or(0)
            .min(track_end_ms);
        let start_ms = words.first().map(|w| w.start_ms).unwrap_or(fallback_ms);
        let end_ms = words.last().map(|w| w.end_ms).unwrap_or(start_ms + 500);
        aligned_lines.push(AlignedLine {
            text: line.text.clone(),
            start_ms,
            end_ms: end_ms.max(start_ms + 100),
            words,
            confidence: line_conf,
        });
    }

    Ok((aligned_lines, track_conf))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_VOCAB: &str = r#"{"<blank>":0,"<pad>":1,"</s>":2,"<unk>":3,"a":4,"d":5,"e":6,"h":7,"l":8,"o":9,"r":10,"w":11,"'":12}"#;

    struct FakeChunkBackend {
        vocab_size: usize,
        chunk_calls: usize,
    }

    impl InferenceBackend for FakeChunkBackend {
        fn run_acoustic(&mut self, norm_samples: &[f32]) -> Result<Vec<Vec<f32>>, AlignError> {
            self.chunk_calls += 1;
            let frames = crate::alignment::audio::wav2vec2_conv_out_len(norm_samples.len());
            Ok(vec![vec![0.0_f32; self.vocab_size]; frames])
        }
        fn run_mdxnet(&mut self, stft_tensor: &[f32]) -> Result<Vec<f32>, AlignError> {
            Ok(stft_tensor.to_vec())
        }
    }

    fn make_emissions(
        t_len: usize,
        v_len: usize,
        blank_id: usize,
        spans: &[(usize, usize, usize)],
        high_p: f32,
    ) -> Vec<Vec<f32>> {
        let mut mat = vec![vec![0.0_f32; v_len]; t_len];
        for t in 0..t_len {
            let mut tok = blank_id;
            for &(id, s, e) in spans {
                if t >= s && t < e {
                    tok = id;
                    break;
                }
            }
            let other_p = (1.0 - high_p) / (v_len - 1) as f32;
            for v in 0..v_len {
                mat[t][v] = if v == tok { high_p.ln() } else { other_p.ln() };
            }
        }
        mat
    }

    #[test]
    fn test_viterbi_forces_blank_on_repeated_char_and_interpolates_symbol() {
        let vocab = VocabSpec::from_json_str(TEST_VOCAB).unwrap();
        let blank = vocab.blank_id();
        let id = |c: char| vocab.char_id(c).unwrap();

        let spans = vec![
            (id('h'), 10, 14),
            (id('e'), 14, 19),
            (id('l'), 19, 23),
            (blank, 23, 25),
            (id('l'), 25, 30),
            (id('o'), 30, 36),
            (id('w'), 50, 55),
            (id('o'), 55, 61),
            (id('r'), 61, 66),
            (id('l'), 66, 72),
            (id('d'), 72, 78),
        ];
        let em = make_emissions(100, vocab.vocab_size(), blank, &spans, 0.90);
        let lines = vec![InputLine {
            text: "hello ♪ world!".into(),
            start_ms: Some(150),
            end_ms: Some(1_600),
            words: vec!["hello".into(), "♪".into(), "world!".into()],
        }];
        let (aligned, conf) =
            align_sentence_lines(&em, &lines, &vocab, ModelKind::MmsMultilingual, 0).unwrap();
        assert_eq!(aligned.len(), 1);
        assert_eq!(aligned[0].words.len(), 3);
        assert!(aligned[0].words[1].start_ms >= aligned[0].words[0].end_ms);
        assert!(aligned[0].words[1].end_ms <= aligned[0].words[2].start_ms);
        assert!(conf > 0.75);
    }

    #[test]
    fn test_noise_emissions_yield_low_confidence() {
        let vocab = VocabSpec::from_json_str(TEST_VOCAB).unwrap();
        let v_len = vocab.vocab_size();
        let noise = vec![vec![(1.0_f32 / v_len as f32).ln(); v_len]; 100];
        let lines = vec![InputLine {
            text: "hello world".into(),
            start_ms: None,
            end_ms: None,
            words: vec!["hello".into(), "world".into()],
        }];
        let (_out, conf) =
            align_plain_lines(&noise, &lines, &vocab, ModelKind::MmsMultilingual).unwrap();
        assert!(conf < 0.25, "noise confidence too high: {}", conf);
    }

    #[test]
    fn test_chunk_stitching_and_cancellation() {
        let mut backend = FakeChunkBackend {
            vocab_size: 13,
            chunk_calls: 0,
        };
        let audio = vec![0.1_f32; 50 * 16_000];
        let probs = extract_chunked_log_probs(&audio, &mut backend, &|| false).unwrap();
        assert_eq!(probs.len(), 50 * 50);
        assert_eq!(backend.chunk_calls, 3);

        let cancel = extract_chunked_log_probs(&audio, &mut backend, &|| true);
        assert!(matches!(cancel, Err(AlignError::Cancelled)));
    }

    #[test]
    fn test_calibrated_confidence_blank_diluted_and_non_overlapping_bounds() {
        let vocab = VocabSpec::from_json_str(TEST_VOCAB).unwrap();
        let blank = vocab.blank_id();
        let id = |c: char| vocab.char_id(c).unwrap();

        let mut em = make_emissions(150, vocab.vocab_size(), blank, &[], 0.90);
        let letters_l0 = [
            (id('h'), 10),
            (id('e'), 14),
            (id('l'), 18),
            (id('l'), 22),
            (id('o'), 26),
        ];
        let letters_l1 = [
            (id('w'), 52),
            (id('o'), 56),
            (id('r'), 60),
            (id('l'), 64),
            (id('d'), 68),
        ];
        for &(tok, t) in letters_l0.iter().chain(letters_l1.iter()) {
            let p_tok = if t == 56 { 0.38_f32 } else { 0.30_f32 };
            let p_blank = 0.55_f32;
            let other = (1.0 - p_tok - p_blank) / (vocab.vocab_size() - 2) as f32;
            for v in 0..vocab.vocab_size() {
                em[t][v] = if v == tok {
                    p_tok.ln()
                } else if v == blank {
                    p_blank.ln()
                } else {
                    other.ln()
                };
            }
        }
        let lines = vec![
            InputLine {
                text: "hello".into(),
                start_ms: Some(100),
                end_ms: Some(900),
                words: vec!["hello".into()],
            },
            InputLine {
                text: "world".into(),
                start_ms: Some(900),
                end_ms: Some(1_600),
                words: vec!["world".into()],
            },
        ];
        let (aligned, conf) =
            align_sentence_lines(&em, &lines, &vocab, ModelKind::MmsMultilingual, 0).unwrap();
        assert!(
            conf >= 0.45,
            "calibrated singing confidence should pass 0.45 threshold, got {}",
            conf
        );
        assert!(
            aligned[1].start_ms >= aligned[0].end_ms,
            "line bounds overlapped: L0 end {} > L1 start {}",
            aligned[0].end_ms,
            aligned[1].start_ms
        );
        assert!(calibrated_confidence(-0.5, 0.22, 0.0) < 0.25);
    }

    #[test]
    fn test_sentence_confidence_mode_mean_vs_top50() {
        let vocab = VocabSpec::from_json_str(TEST_VOCAB).unwrap();
        let blank = vocab.blank_id();
        let id = |c: char| vocab.char_id(c).unwrap();

        let mut em = make_emissions(150, vocab.vocab_size(), blank, &[], 0.90);
        // Line 0 has strong singing emissions; Line 1 stays all blank (EDM drop simulation).
        let letters_l0 = [
            (id('h'), 10),
            (id('e'), 14),
            (id('l'), 18),
            (id('l'), 22),
            (id('o'), 26),
        ];
        for &(tok, t) in &letters_l0 {
            let p_tok = 0.70_f32;
            let p_blank = 0.20_f32;
            let other = (1.0 - p_tok - p_blank) / (vocab.vocab_size() - 2) as f32;
            for v in 0..vocab.vocab_size() {
                em[t][v] = if v == tok {
                    p_tok.ln()
                } else if v == blank {
                    p_blank.ln()
                } else {
                    other.ln()
                };
            }
        }
        let lines = vec![
            InputLine {
                text: "hello".into(),
                start_ms: Some(100),
                end_ms: Some(900),
                words: vec!["hello".into()],
            },
            InputLine {
                text: "world".into(),
                start_ms: Some(1_100),
                end_ms: Some(2_200),
                words: vec!["world".into()],
            },
        ];

        let (_al_mean, conf_mean) = align_sentence_lines_with_mode(
            &em,
            &lines,
            &vocab,
            ModelKind::MmsMultilingual,
            0,
            ConfidenceMode::Mean,
        )
        .unwrap();
        let (_al_top50, conf_top50) = align_sentence_lines_with_mode(
            &em,
            &lines,
            &vocab,
            ModelKind::MmsMultilingual,
            0,
            ConfidenceMode::Top50,
        )
        .unwrap();

        assert!(conf_mean < 0.50, "mean should be pulled down by line 1: {}", conf_mean);
        assert!(conf_top50 > 0.75, "top50 should preserve line 0 score: {}", conf_top50);
    }
}
