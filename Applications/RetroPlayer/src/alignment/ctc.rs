use super::audio::{build_acoustic_chunk_schedule, normalize_zero_mean_unit_var};
use super::backend::InferenceBackend;
use super::text::{
    TrackTokenPlan, VocabSpec, build_line_token_plan, build_track_token_plan,
    split_words_preserving,
};
use super::{AlignError, AlignedLine, AlignedWord, InputLine, ModelKind};

pub const ACOUSTIC_FRAME_MS: u64 = 20;
const SENTENCE_PAD_MS: u64 = 1_200;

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
    base_ms: u64,
) -> (Vec<AlignedWord>, f32) {
    let l_len = vocab_ids.len();
    let mut tok_start = vec![None::<usize>; l_len];
    let mut tok_end = vec![None::<usize>; l_len];
    let mut tok_prob_sum = vec![0.0_f32; l_len];
    let mut tok_frames = vec![0_usize; l_len];

    for (t, &s) in path.iter().enumerate() {
        if s % 2 == 1 {
            let k = s / 2;
            if tok_start[k].is_none() {
                tok_start[k] = Some(t);
            }
            tok_end[k] = Some(t + 1);
            tok_prob_sum[k] += log_probs[t][vocab_ids[k]].exp();
            tok_frames[k] += 1;
        }
    }

    let mut word_bounds: Vec<Option<(usize, usize, f32)>> = vec![None; word_texts.len()];
    let mut tok_counts = vec![0_usize; word_texts.len()];
    for k in 0..l_len {
        if let (Some(w), Some(s), Some(e)) = (token_word_idx[k], tok_start[k], tok_end[k]) {
            let p = tok_prob_sum[k] / (tok_frames[k].max(1) as f32);
            tok_counts[w] += 1;
            word_bounds[w] = match word_bounds[w] {
                None => Some((s, e, p)),
                Some((ps, pe, pp)) => Some((ps.min(s), pe.max(e), (pp + p) * 0.5)),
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
    for w in 0..word_texts.len() {
        if let Some((s, e, conf)) = word_bounds[w] {
            let start_ms = base_ms + s as u64 * ACOUSTIC_FRAME_MS;
            let end_ms = base_ms + e as u64 * ACOUSTIC_FRAME_MS;
            if tok_counts[w] >= 4 && e.saturating_sub(s) <= 2 {
                collapsed_penalty_count += 1;
            }
            words[w] = AlignedWord {
                text: word_texts[w].clone(),
                start_ms,
                end_ms,
                confidence: conf,
            };
        }
    }

    for w in 0..word_texts.len() {
        if !word_has_tokens[w] || word_bounds[w].is_none() {
            let prev_end = (0..w).rev().find_map(|p| {
                word_bounds[p].map(|(_, e, _)| base_ms + e as u64 * ACOUSTIC_FRAME_MS)
            });
            let next_start = ((w + 1)..word_texts.len()).find_map(|n| {
                word_bounds[n].map(|(s, _, _)| base_ms + s as u64 * ACOUSTIC_FRAME_MS)
            });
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

    let valid: Vec<f32> = words
        .iter()
        .enumerate()
        .filter(|(i, _)| word_has_tokens[*i])
        .map(|(_, w)| w.confidence)
        .collect();
    let mean_conf = if valid.is_empty() {
        0.0
    } else {
        let base = valid.iter().sum::<f32>() / valid.len() as f32;
        let penalty = (collapsed_penalty_count as f32 / valid.len() as f32) * 0.25;
        (base - penalty).clamp(0.0, 1.0)
    };
    (words, mean_conf)
}

pub fn align_sentence_lines(
    log_probs: &[Vec<f32>],
    lines: &[InputLine],
    vocab: &VocabSpec,
    kind: ModelKind,
    shift_ms: i64,
) -> Result<(Vec<AlignedLine>, f32), AlignError> {
    if log_probs.is_empty() || lines.is_empty() {
        return Err(AlignError::DisabledOrEmptyInput);
    }
    let max_frame = log_probs.len();
    let pad_frames = (SENTENCE_PAD_MS / ACOUSTIC_FRAME_MS) as usize;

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
    let mut conf_sum = 0.0_f32;
    let mut conf_cnt = 0usize;

    for (idx, line) in lines.iter().enumerate() {
        let words = if line.words.is_empty() {
            split_words_preserving(&line.text)
        } else {
            line.words.clone()
        };
        let plan = build_line_token_plan(idx, &words, vocab, kind);
        let (orig_s, orig_e) = raw_ranges[idx];
        let min_s = if idx > 0 {
            let prev_end = aligned_lines
                .last()
                .map(|l: &AlignedLine| (l.end_ms / ACOUSTIC_FRAME_MS) as usize)
                .unwrap_or(0);
            prev_end.min(orig_s)
        } else {
            0
        };
        let max_e = if idx + 1 < lines.len() {
            let next_start = raw_ranges[idx + 1].0;
            (next_start + pad_frames / 2).min(max_frame)
        } else {
            max_frame
        };

        let win_s = orig_s.saturating_sub(pad_frames).max(min_s);
        let win_e = (orig_e + pad_frames).min(max_e).min(max_frame);
        let base_ms = win_s as u64 * ACOUSTIC_FRAME_MS;

        if !plan.vocab_ids.is_empty() && win_e > win_s {
            if let Some((path, _)) = ctc_viterbi_align(
                &log_probs[win_s..win_e],
                &plan.vocab_ids,
                vocab.blank_id(),
            ) {
                let (w_out, conf) = reconstruct_word_timings(
                    &plan.words,
                    &plan.word_has_tokens,
                    &plan.vocab_ids,
                    &plan.token_word_idx,
                    &path,
                    &log_probs[win_s..win_e],
                    base_ms,
                );
                let l_start = w_out
                    .first()
                    .map(|w| w.start_ms)
                    .unwrap_or(orig_s as u64 * ACOUSTIC_FRAME_MS);
                let l_end = w_out
                    .last()
                    .map(|w| w.end_ms)
                    .unwrap_or(orig_e as u64 * ACOUSTIC_FRAME_MS);
                conf_sum += conf;
                conf_cnt += 1;
                aligned_lines.push(AlignedLine {
                    text: line.text.clone(),
                    start_ms: l_start,
                    end_ms: l_end.max(l_start + 100),
                    words: w_out,
                    confidence: conf,
                });
                continue;
            }
        }

        let fallback_start = orig_s as u64 * ACOUSTIC_FRAME_MS;
        let fallback_end = (orig_e as u64 * ACOUSTIC_FRAME_MS).max(fallback_start + 500);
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

    let track_conf = if conf_cnt == 0 {
        0.0
    } else {
        conf_sum / conf_cnt as f32
    };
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
}
