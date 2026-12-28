use std::collections::HashMap;

use any_ascii::any_ascii;

use super::{InputLine, ModelKind, ModelTier};

#[derive(Debug, Clone)]
pub struct VocabSpec {
    char_to_id: HashMap<char, usize>,
    blank_id: usize,
    word_sep_id: Option<usize>,
    vocab_size: usize,
}

impl VocabSpec {
    pub fn from_json_str(json: &str) -> Result<Self, String> {
        let raw: HashMap<String, usize> =
            serde_json::from_str(json).map_err(|e| format!("invalid vocab.json: {}", e))?;
        let vocab_size = raw.values().copied().max().map(|m| m + 1).unwrap_or(0);
        let blank_id = raw
            .get("<blank>")
            .or_else(|| raw.get("<pad>"))
            .copied()
            .ok_or_else(|| "vocab.json missing <blank> or <pad> token".to_string())?;
        let word_sep_id = raw.get("|").copied();

        let mut char_to_id = HashMap::new();
        for (tok, id) in raw {
            let mut chars = tok.chars();
            if let (Some(ch), None) = (chars.next(), chars.next()) {
                if ch != '|' {
                    char_to_id.insert(ch.to_ascii_lowercase(), id);
                }
            }
        }

        Ok(Self {
            char_to_id,
            blank_id,
            word_sep_id,
            vocab_size,
        })
    }

    pub fn blank_id(&self) -> usize {
        self.blank_id
    }

    pub fn word_sep_id(&self) -> Option<usize> {
        self.word_sep_id
    }

    pub fn vocab_size(&self) -> usize {
        self.vocab_size
    }

    pub fn char_id(&self, c: char) -> Option<usize> {
        self.char_to_id.get(&c.to_ascii_lowercase()).copied()
    }
}

pub fn split_words_preserving(line: &str) -> Vec<String> {
    line.split_whitespace().map(|s| s.to_string()).collect()
}

pub fn route_model_kind(lines: &[InputLine], tier: ModelTier) -> ModelKind {
    match tier {
        ModelTier::English => return ModelKind::EnWav2Vec2,
        ModelTier::Multilingual => return ModelKind::MmsMultilingual,
        ModelTier::Auto => {}
    }

    let mut non_ascii_alpha = 0usize;
    let mut non_latin = 0usize;
    for line in lines {
        for ch in line.text.chars().filter(|c| c.is_alphabetic()) {
            if !ch.is_ascii_alphabetic() {
                non_ascii_alpha += 1;
                if !is_latin_extended_char(ch) {
                    non_latin += 1;
                }
            }
        }
    }

    if non_latin > 0 || non_ascii_alpha >= 2 {
        ModelKind::MmsMultilingual
    } else {
        ModelKind::EnWav2Vec2
    }
}

fn is_latin_extended_char(ch: char) -> bool {
    matches!(ch as u32, 0x00C0..=0x024F | 0x1E00..=0x1EFF)
}

#[derive(Debug, Clone)]
pub struct AcousticTokenPlan {
    #[allow(dead_code)]
    pub line_idx: usize,
    pub words: Vec<String>,
    pub vocab_ids: Vec<usize>,
    pub token_word_idx: Vec<Option<usize>>,
    pub word_has_tokens: Vec<bool>,
}

#[derive(Debug, Clone)]
pub struct TrackTokenPlan {
    /// Global word descriptors: (line_idx, word_idx_in_line, verbatim_text, has_tokens)
    pub global_words: Vec<(usize, usize, String, bool)>,
    pub vocab_ids: Vec<usize>,
    pub token_word_idx: Vec<Option<usize>>,
}

fn normalize_word(word: &str) -> String {
    any_ascii(word)
        .chars()
        .filter(|c| c.is_ascii_alphabetic() || *c == '\'')
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

pub fn build_line_token_plan(
    line_idx: usize,
    words: &[String],
    vocab: &VocabSpec,
    _kind: ModelKind,
) -> AcousticTokenPlan {
    let mut vocab_ids = Vec::new();
    let mut token_word_idx = Vec::new();
    let mut word_has_tokens = vec![false; words.len()];

    for (w_idx, word) in words.iter().enumerate() {
        let norm = normalize_word(word);
        let mut emitted = false;
        for ch in norm.chars() {
            if let Some(id) = vocab.char_id(ch) {
                if id != vocab.blank_id() {
                    if !emitted && !vocab_ids.is_empty() {
                        if let Some(sep) = vocab.word_sep_id() {
                            if *vocab_ids.last().unwrap() != sep {
                                vocab_ids.push(sep);
                                token_word_idx.push(None);
                            }
                        }
                    }
                    vocab_ids.push(id);
                    token_word_idx.push(Some(w_idx));
                    emitted = true;
                    word_has_tokens[w_idx] = true;
                }
            }
        }
    }

    AcousticTokenPlan {
        line_idx,
        words: words.to_vec(),
        vocab_ids,
        token_word_idx,
        word_has_tokens,
    }
}

pub fn build_track_token_plan(
    lines: &[InputLine],
    vocab: &VocabSpec,
    _kind: ModelKind,
) -> TrackTokenPlan {
    let mut global_words = Vec::new();
    let mut vocab_ids = Vec::new();
    let mut token_word_idx = Vec::new();

    for (l_idx, line) in lines.iter().enumerate() {
        let line_words = if line.words.is_empty() {
            split_words_preserving(&line.text)
        } else {
            line.words.clone()
        };
        for (w_idx, word) in line_words.into_iter().enumerate() {
            let g_idx = global_words.len();
            let norm = normalize_word(&word);
            let mut emitted = false;
            for ch in norm.chars() {
                if let Some(id) = vocab.char_id(ch) {
                    if id != vocab.blank_id() {
                        if !emitted && !vocab_ids.is_empty() {
                            if let Some(sep) = vocab.word_sep_id() {
                                if *vocab_ids.last().unwrap() != sep {
                                    vocab_ids.push(sep);
                                    token_word_idx.push(None);
                                }
                            }
                        }
                        vocab_ids.push(id);
                        token_word_idx.push(Some(g_idx));
                        emitted = true;
                    }
                }
            }
            global_words.push((l_idx, w_idx, word, emitted));
        }
    }

    TrackTokenPlan {
        global_words,
        vocab_ids,
        token_word_idx,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W2V2_VOCAB: &str = r#"{"<pad>":0,"<s>":1,"</s>":2,"<unk>":3,"|":4,"E":5,"T":6,"A":7,"O":8,"N":9,"I":10,"H":11,"S":12,"R":13,"D":14,"L":15,"U":16,"M":17,"W":18,"C":19,"F":20,"G":21,"Y":22,"P":23,"B":24,"V":25,"K":26,"'":27,"X":28,"J":29,"Q":30,"Z":31}"#;
    const MMS_VOCAB: &str = r#"{"<blank>":0,"<pad>":1,"</s>":2,"<unk>":3,"a":4,"i":5,"e":6,"n":7,"o":8,"u":9,"t":10,"s":11,"r":12,"m":13,"k":14,"l":15,"d":16,"g":17,"h":18,"y":19,"b":20,"p":21,"w":22,"c":23,"v":24,"j":25,"z":26,"f":27,"'":28,"q":29,"x":30}"#;

    #[test]
    fn test_vocab_parsing_both_schemas() {
        let w2v2 = VocabSpec::from_json_str(W2V2_VOCAB).unwrap();
        assert_eq!(w2v2.blank_id(), 0);
        assert_eq!(w2v2.word_sep_id(), Some(4));
        assert_eq!(w2v2.char_id('a'), Some(7));

        let mms = VocabSpec::from_json_str(MMS_VOCAB).unwrap();
        assert_eq!(mms.blank_id(), 0);
        assert_eq!(mms.word_sep_id(), None);
        assert_eq!(mms.char_id('A'), Some(4));
    }

    #[test]
    fn test_script_routing_and_romanization() {
        let en = vec![InputLine {
            text: "Don't stop believing!".into(),
            start_ms: None,
            end_ms: None,
            words: vec!["Don't".into(), "stop".into(), "believing!".into()],
        }];
        let jp = vec![InputLine {
            text: "こんにちは world".into(),
            start_ms: None,
            end_ms: None,
            words: vec!["こんにちは".into(), "world".into()],
        }];
        assert_eq!(route_model_kind(&en, ModelTier::Auto), ModelKind::EnWav2Vec2);
        assert_eq!(route_model_kind(&jp, ModelTier::Auto), ModelKind::MmsMultilingual);
        assert_eq!(route_model_kind(&jp, ModelTier::English), ModelKind::EnWav2Vec2);
        assert_eq!(route_model_kind(&en, ModelTier::Multilingual), ModelKind::MmsMultilingual);
    }

    #[test]
    fn test_token_plan_preserves_words_and_symbols() {
        let w2v2 = VocabSpec::from_json_str(W2V2_VOCAB).unwrap();
        let words = vec!["Don't".to_string(), "♪".to_string(), "stop!".to_string()];
        let plan = build_line_token_plan(0, &words, &w2v2, ModelKind::EnWav2Vec2);
        assert_eq!(plan.words, words);
        assert_eq!(plan.word_has_tokens, vec![true, false, true]);
        assert!(plan.vocab_ids.contains(&4));

        let mms = VocabSpec::from_json_str(MMS_VOCAB).unwrap();
        let mms_plan = build_line_token_plan(0, &["Привет".into(), "Café".into()], &mms, ModelKind::MmsMultilingual);
        assert_eq!(mms_plan.word_has_tokens, vec![true, true]);
        assert!(!mms_plan.vocab_ids.is_empty());
    }
}
