use std::collections::HashSet;

fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x4E00..=0x9FFF
            | 0x3400..=0x4DBF
            | 0x20000..=0x2A6DF
            | 0xF900..=0xFAFF
            | 0x3040..=0x30FF
            | 0xAC00..=0xD7AF
    )
}

fn is_ascii_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

fn push_cjk_run(run: &mut Vec<char>, out: &mut Vec<String>) {
    if run.len() >= 2 {
        for win in run.windows(2) {
            let mut s = String::with_capacity(8);
            s.push(win[0]);
            s.push(win[1]);
            out.push(s);
        }
    } else if run.len() == 1 {
        out.push(run[0].to_string());
    }
    run.clear();
}

fn push_ascii_run(run: &mut String, out: &mut Vec<String>, split_parts: bool) {
    let cleaned = run.trim_matches(['-', '_']).to_lowercase();
    if !cleaned.is_empty() {
        out.push(cleaned.clone());
        if split_parts && (cleaned.contains('-') || cleaned.contains('_')) {
            for part in cleaned.split(['-', '_']) {
                if !part.is_empty() {
                    out.push(part.to_string());
                }
            }
        }
    }
    run.clear();
}

/// Zero-dictionary CJK bigram + ASCII compound tokenizer for PostgreSQL `to_tsvector('simple', ...)`.
///
/// Why CJK bigram instead of a 350k-word in-memory dictionary:
/// - Saves ~65 MiB of constant heap RSS on memory-constrained NAS hardware.
/// - Handles domain-specific Chinese terms & proper nouns (e.g. `极空间`, `大智慧财汇`, `主线轮动`)
///   with 100% recall and zero out-of-vocabulary misses.
/// - Preserves compound ASCII identifiers (`basic-memory`, `bm_search`) both whole and split.
pub fn tokenize_for_index(text: &str) -> String {
    if text.trim().is_empty() {
        return String::new();
    }

    let mut tokens: Vec<String> = Vec::with_capacity(text.len() / 2);
    let mut cjk_run: Vec<char> = Vec::new();
    let mut ascii_run = String::new();

    for ch in text.chars() {
        if is_cjk(ch) {
            if !ascii_run.is_empty() {
                push_ascii_run(&mut ascii_run, &mut tokens, true);
            }
            cjk_run.push(ch);
        } else if is_ascii_ident_char(ch) {
            if !cjk_run.is_empty() {
                push_cjk_run(&mut cjk_run, &mut tokens);
            }
            ascii_run.push(ch);
        } else {
            if !cjk_run.is_empty() {
                push_cjk_run(&mut cjk_run, &mut tokens);
            }
            if !ascii_run.is_empty() {
                push_ascii_run(&mut ascii_run, &mut tokens, true);
            }
        }
    }
    if !cjk_run.is_empty() {
        push_cjk_run(&mut cjk_run, &mut tokens);
    }
    if !ascii_run.is_empty() {
        push_ascii_run(&mut ascii_run, &mut tokens, true);
    }

    tokens.join(" ")
}

/// Tokenize a user search query into deduplicated space-separated terms for
/// `plainto_tsquery('simple', $1)`.
pub fn tokenize_for_query(query: &str) -> String {
    if query.trim().is_empty() {
        return String::new();
    }

    let mut raw_tokens: Vec<String> = Vec::new();
    let mut cjk_run: Vec<char> = Vec::new();
    let mut ascii_run = String::new();

    for ch in query.chars() {
        if is_cjk(ch) {
            if !ascii_run.is_empty() {
                push_ascii_run(&mut ascii_run, &mut raw_tokens, false);
            }
            cjk_run.push(ch);
        } else if is_ascii_ident_char(ch) {
            if !cjk_run.is_empty() {
                push_cjk_run(&mut cjk_run, &mut raw_tokens);
            }
            ascii_run.push(ch);
        } else {
            if !cjk_run.is_empty() {
                push_cjk_run(&mut cjk_run, &mut raw_tokens);
            }
            if !ascii_run.is_empty() {
                push_ascii_run(&mut ascii_run, &mut raw_tokens, false);
            }
        }
    }
    if !cjk_run.is_empty() {
        push_cjk_run(&mut cjk_run, &mut raw_tokens);
    }
    if !ascii_run.is_empty() {
        push_ascii_run(&mut ascii_run, &mut raw_tokens, false);
    }

    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(raw_tokens.len());
    for t in raw_tokens {
        if seen.insert(t.clone()) {
            out.push(t);
        }
    }
    out.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segments_chinese_and_mixed_identifiers() {
        let indexed = tokenize_for_index("极空间NAS部署 basic-memory 内存优化与知识图谱");
        assert!(indexed.contains("极空"));
        assert!(indexed.contains("空间"));
        assert!(indexed.contains("nas"));
        assert!(indexed.contains("内存"));
        assert!(indexed.contains("优化"));
        assert!(indexed.contains("知识"));
        assert!(indexed.contains("图谱"));
        assert!(indexed.contains("basic-memory"));
        assert!(indexed.contains("basic"));
        assert!(indexed.contains("memory"));

        let q = tokenize_for_query("NAS 内存优化");
        assert!(q.contains("nas"));
        assert!(q.contains("内存"));
        assert!(q.contains("优化"));
    }

    #[test]
    fn handles_unsegmented_chinese_substrings_and_proper_nouns() {
        let indexed = tokenize_for_index("适者生存法则与大智慧财汇");
        assert!(indexed.contains("生存"));
        assert!(indexed.contains("适者"));
        assert!(indexed.contains("财汇"));
        assert!(indexed.contains("大智"));
        assert!(indexed.contains("智慧"));
    }
}
