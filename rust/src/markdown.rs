use std::collections::HashSet;
use std::sync::OnceLock;

use anyhow::{Result, anyhow, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedObservation {
    pub category: String,
    pub content: String,
    pub tags: Vec<String>,
    pub context: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedRelation {
    pub relation_type: String,
    pub to_name: String,
}

#[derive(Debug, Clone)]
pub struct ParsedNote {
    pub title: String,
    pub note_type: String,
    pub permalink: String,
    pub frontmatter: Value,
    pub tags: Vec<String>,
    pub body: String,
    pub observations: Vec<ParsedObservation>,
    pub relations: Vec<ParsedRelation>,
    pub checksum: String,
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Split raw markdown into (optional YAML frontmatter string, body string).
pub fn split_frontmatter(raw: &str) -> (Option<&str>, &str) {
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let after_open = if let Some(rest) = text.strip_prefix("---\n") {
        rest
    } else if let Some(rest) = text.strip_prefix("---\r\n") {
        rest
    } else {
        return (None, text);
    };

    // Find closing --- on its own line
    let mut offset = 0usize;
    for line in after_open.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed == "---" {
            let fm = &after_open[..offset];
            let body = &after_open[offset + line.len()..];
            return (Some(fm), body);
        }
        offset += line.len();
    }
    // Check if the final line without trailing newline is ---
    if after_open[offset..].trim() == "---" {
        return (Some(&after_open[..offset]), "");
    }
    (None, text)
}

pub fn parse_frontmatter_json(raw_yaml: Option<&str>) -> Value {
    let Some(yaml_str) = raw_yaml else {
        return Value::Object(Map::new());
    };
    match serde_yaml::from_str::<Value>(yaml_str) {
        Ok(Value::Object(map)) => Value::Object(map),
        _ => Value::Object(Map::new()),
    }
}

pub fn render_with_frontmatter(frontmatter: &Value, body: &str) -> Result<String> {
    let map = match frontmatter {
        Value::Object(m) if !m.is_empty() => m,
        _ => return Ok(body.to_string()),
    };
    let yaml = serde_yaml::to_string(map)?;
    let yaml_body = yaml
        .strip_prefix("---\n")
        .unwrap_or(&yaml)
        .trim_end_matches('\n');
    if body.is_empty() {
        Ok(format!("---\n{yaml_body}\n---\n"))
    } else if body.starts_with('\n') {
        Ok(format!("---\n{yaml_body}\n---{body}"))
    } else {
        Ok(format!("---\n{yaml_body}\n---\n{body}"))
    }
}

pub fn extract_tags(frontmatter: &Value, body: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut push = |tag: &str| {
        let t = tag.trim().trim_start_matches('#').to_string();
        if !t.is_empty() && seen.insert(t.to_lowercase()) {
            out.push(t);
        }
    };

    if let Some(val) = frontmatter.get("tags") {
        match val {
            Value::Array(arr) => {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        push(s);
                    }
                }
            }
            Value::String(s) => {
                for part in s.split([',', ' ']) {
                    push(part);
                }
            }
            _ => {}
        }
    }

    static INLINE_TAG_RE: OnceLock<Regex> = OnceLock::new();
    let tag_re = INLINE_TAG_RE
        .get_or_init(|| Regex::new(r"(?:^|\s)#([\p{L}\p{N}_/-]{1,48})").unwrap());
    let mut in_fence = false;
    for line in body.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        for cap in tag_re.captures_iter(line) {
            if let Some(m) = cap.get(1) {
                push(m.as_str());
            }
        }
    }

    out
}

pub fn generate_permalink(file_path: &str, frontmatter: &Value) -> String {
    if let Some(p) = frontmatter.get("permalink").and_then(|v| v.as_str()) {
        let cleaned = p.trim().trim_matches('/');
        if !cleaned.is_empty() {
            return cleaned.to_string();
        }
    }
    let no_ext = file_path
        .trim_matches('/')
        .strip_suffix(".md")
        .or_else(|| file_path.trim_matches('/').strip_suffix(".MD"))
        .unwrap_or(file_path.trim_matches('/'));
    no_ext
        .split('/')
        .map(|seg| {
            seg.trim()
                .replace(' ', "-")
                .to_lowercase()
        })
        .collect::<Vec<_>>()
        .join("/")
}

pub fn parse_note(file_path: &str, raw_bytes: &[u8]) -> ParsedNote {
    let checksum = sha256_hex(raw_bytes);
    let raw_text = String::from_utf8_lossy(raw_bytes);
    let (fm_str, body) = split_frontmatter(&raw_text);
    let frontmatter = parse_frontmatter_json(fm_str);

    let title = frontmatter
        .get("title")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            body.lines().find_map(|line| {
                line.trim_start()
                    .strip_prefix("# ")
                    .map(|h| h.trim().to_string())
                    .filter(|h| !h.is_empty())
            })
        })
        .unwrap_or_else(|| {
            file_path
                .rsplit('/')
                .next()
                .unwrap_or(file_path)
                .trim_end_matches(".md")
                .trim_end_matches(".MD")
                .to_string()
        });

    let note_type = frontmatter
        .get("type")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "note".to_string());

    let permalink = generate_permalink(file_path, &frontmatter);
    let tags = extract_tags(&frontmatter, body);
    let (observations, relations) = extract_observations_and_relations(body);

    ParsedNote {
        title,
        note_type,
        permalink,
        frontmatter,
        tags,
        body: body.to_string(),
        observations,
        relations,
        checksum,
    }
}

fn extract_observations_and_relations(body: &str) -> (Vec<ParsedObservation>, Vec<ParsedRelation>) {
    static OBS_RE: OnceLock<Regex> = OnceLock::new();
    static REL_LINE_RE: OnceLock<Regex> = OnceLock::new();
    static WIKILINK_RE: OnceLock<Regex> = OnceLock::new();
    static TAG_RE: OnceLock<Regex> = OnceLock::new();
    static CTX_RE: OnceLock<Regex> = OnceLock::new();

    let obs_re = OBS_RE.get_or_init(|| {
        Regex::new(r"^\s*[-*]\s+\[([^\]]+)\]\s+(.+)$").unwrap()
    });
    let rel_line_re = REL_LINE_RE.get_or_init(|| {
        Regex::new(r"^\s*[-*]\s+([A-Za-z0-9_\-\u4e00-\u9fff]+)\s+\[\[([^\]]+)\]\]").unwrap()
    });
    let wikilink_re = WIKILINK_RE.get_or_init(|| {
        Regex::new(r"\[\[([^\[\]]+)\]\]").unwrap()
    });
    let tag_re = TAG_RE.get_or_init(|| {
        Regex::new(r"(?:^|\s)#([\p{L}\p{N}_/-]{1,48})").unwrap()
    });
    let ctx_re = CTX_RE.get_or_init(|| {
        Regex::new(r"\(([^()]{1,200})\)\s*$").unwrap()
    });

    let mut observations = Vec::new();
    let mut relations = Vec::new();
    let mut seen_rel: HashSet<(String, String)> = HashSet::new();
    let mut in_fence = false;

    for line in body.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }

        if let Some(cap) = obs_re.captures(line) {
            let category = cap[1].trim().to_string();
            let raw_content = cap[2].trim();
            // Skip markdown checkboxes `[ ]` / `[x]`
            if !matches!(category.as_str(), " " | "x" | "X" | "") {
                let tags = tag_re
                    .captures_iter(raw_content)
                    .filter_map(|c| c.get(1).map(|m| m.as_str().to_string()))
                    .collect();
                let context = ctx_re
                    .captures(raw_content)
                    .and_then(|c| c.get(1).map(|m| m.as_str().trim().to_string()));
                observations.push(ParsedObservation {
                    category,
                    content: raw_content.to_string(),
                    tags,
                    context,
                });
            }
        }

        let mut handled_explicit = false;
        if let Some(cap) = rel_line_re.captures(line) {
            let rtype = cap[1].trim().to_string();
            let target = clean_wikilink_target(&cap[2]);
            if !target.is_empty() && seen_rel.insert((rtype.clone(), target.to_lowercase())) {
                relations.push(ParsedRelation {
                    relation_type: rtype,
                    to_name: target,
                });
                handled_explicit = true;
            }
        }

        if !handled_explicit {
            for cap in wikilink_re.captures_iter(line) {
                let target = clean_wikilink_target(&cap[1]);
                if !target.is_empty() && seen_rel.insert(("links_to".to_string(), target.to_lowercase())) {
                    relations.push(ParsedRelation {
                        relation_type: "links_to".to_string(),
                        to_name: target,
                    });
                }
            }
        }
    }

    (observations, relations)
}

fn clean_wikilink_target(raw: &str) -> String {
    // Handle [[Target|Alias]] and [[Target#Heading]]
    let without_alias = raw.split('|').next().unwrap_or(raw);
    let without_heading = without_alias.split('#').next().unwrap_or(without_alias);
    without_heading.trim().to_string()
}

/// Merge new metadata object into existing frontmatter JSON object.
pub fn merge_frontmatter(existing: &Value, updates: &Map<String, Value>) -> Value {
    let mut map = match existing {
        Value::Object(m) => m.clone(),
        _ => Map::new(),
    };
    for (k, v) in updates {
        if v.is_null() {
            map.remove(k);
        } else {
            map.insert(k.clone(), v.clone());
        }
    }
    Value::Object(map)
}

#[derive(Debug, Clone)]
pub struct SectionSpan {
    #[allow(dead_code)]
    pub level: usize,
    #[allow(dead_code)]
    pub heading: String,
    pub start_line: usize,
    /// Exclusive end line including subsections
    pub end_line_with_sub: usize,
    /// Exclusive end line stopping before first subsection
    pub end_line_no_sub: usize,
}

/// Parse markdown headings in `body` (ignoring fenced code blocks) and find a section
/// matching selectors like `"Decisions"`, `"Auth/Decisions"`, or `"Decisions[1]"`.
pub fn find_section(body: &str, selector: &str) -> Result<SectionSpan> {
    let lines: Vec<&str> = body.lines().collect();
    let mut headings: Vec<(usize, usize, String, Vec<String>)> = Vec::new();
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut in_fence = false;

    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let hashes = trimmed.chars().take_while(|&c| c == '#').count();
        if (1..=6).contains(&hashes) {
            let rest = &trimmed[hashes..];
            if rest.starts_with(' ') || rest.starts_with('\t') {
                let title = rest.trim().trim_end_matches('#').trim().to_string();
                while let Some((lvl, _)) = stack.last() {
                    if *lvl >= hashes {
                        stack.pop();
                    } else {
                        break;
                    }
                }
                let mut path: Vec<String> = stack.iter().map(|(_, s)| s.clone()).collect();
                path.push(title.clone());
                stack.push((hashes, title.clone()));
                headings.push((idx, hashes, title, path));
            }
        }
    }

    // Parse optional `[N]` index suffix (0-based like Basic Memory: Decisions[1] = 2nd match)
    let (raw_sel, wanted_idx) = if let Some(open) = selector.rfind('[') {
        if selector.ends_with(']') {
            let num_str = &selector[open + 1..selector.len() - 1];
            if let Ok(n) = num_str.parse::<usize>() {
                (&selector[..open], Some(n))
            } else {
                (selector, None)
            }
        } else {
            (selector, None)
        }
    } else {
        (selector, None)
    };

    let sel_parts: Vec<String> = raw_sel
        .split('/')
        .map(|s| s.trim().trim_start_matches('#').trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if sel_parts.is_empty() {
        bail!("Empty section selector");
    }

    let mut matches: Vec<usize> = Vec::new();
    for (i, (_, _, title, path)) in headings.iter().enumerate() {
        if sel_parts.len() == 1 {
            if title.to_lowercase() == sel_parts[0] {
                matches.push(i);
            }
        } else {
            let lower_path: Vec<String> = path.iter().map(|s| s.to_lowercase()).collect();
            if lower_path.len() >= sel_parts.len()
                && lower_path[lower_path.len() - sel_parts.len()..] == sel_parts[..]
            {
                matches.push(i);
            }
        }
    }

    let picked_heading_idx = match wanted_idx {
        Some(n) => *matches
            .get(n)
            .ok_or_else(|| anyhow!("Section '{selector}' not found (matched {} headings)", matches.len()))?,
        None => {
            if matches.is_empty() {
                bail!("Section '{selector}' not found");
            }
            matches[0]
        }
    };

    let (start_line, level, heading, _) = &headings[picked_heading_idx];
    let mut end_with_sub = lines.len();
    let mut end_no_sub = lines.len();
    let mut found_no_sub = false;

    for (next_line, next_lvl, _, _) in &headings[picked_heading_idx + 1..] {
        if !found_no_sub {
            end_no_sub = *next_line;
            found_no_sub = true;
        }
        if *next_lvl <= *level {
            end_with_sub = *next_line;
            break;
        }
    }

    Ok(SectionSpan {
        level: *level,
        heading: heading.clone(),
        start_line: *start_line,
        end_line_with_sub: end_with_sub,
        end_line_no_sub: end_no_sub,
    })
}

pub fn extract_section_text(raw: &str, selector: &str) -> Result<String> {
    let (_, body) = split_frontmatter(raw);
    let span = find_section(body, selector)?;
    let lines: Vec<&str> = body.lines().collect();
    Ok(lines[span.start_line..span.end_line_with_sub].join("\n"))
}

pub fn apply_edit(
    raw: &str,
    command: &str,
    content: Option<&str>,
    section: Option<&str>,
    find_text: Option<&str>,
    expected_replacements: usize,
    replace_subsections: bool,
    metadata: Option<&Map<String, Value>>,
) -> Result<String> {
    let (fm_str, body_str) = split_frontmatter(raw);
    let mut fm = parse_frontmatter_json(fm_str);
    let mut body = body_str.to_string();

    if let Some(meta) = metadata {
        fm = merge_frontmatter(&fm, meta);
    }

    match command {
        "set_metadata" => {
            if metadata.is_none() {
                bail!("set_metadata requires `metadata`");
            }
        }
        "append" => {
            let add = content.ok_or_else(|| anyhow!("append requires `content`"))?;
            if !body.is_empty() && !body.ends_with('\n') {
                body.push('\n');
            }
            body.push_str(add);
            if !body.ends_with('\n') {
                body.push('\n');
            }
        }
        "prepend" => {
            let add = content.ok_or_else(|| anyhow!("prepend requires `content`"))?;
            let mut next = String::with_capacity(add.len() + body.len() + 2);
            next.push_str(add);
            if !add.ends_with('\n') {
                next.push('\n');
            }
            next.push_str(&body);
            body = next;
        }
        "find_replace" => {
            let needle = find_text.ok_or_else(|| anyhow!("find_replace requires `find_text`"))?;
            let replacement = content.unwrap_or("");
            let count = raw.matches(needle).count();
            if count != expected_replacements {
                bail!(
                    "find_replace expected {expected_replacements} occurrence(s) of find_text, found {count}"
                );
            }
            // If match is in body, edit body; if it spans/lives in raw, edit raw directly when no metadata update
            if body.matches(needle).count() == expected_replacements {
                body = body.replace(needle, replacement);
            } else {
                let replaced_raw = raw.replace(needle, replacement);
                if let Some(meta) = metadata {
                    let (nfm, nbody) = split_frontmatter(&replaced_raw);
                    let merged = merge_frontmatter(&parse_frontmatter_json(nfm), meta);
                    return render_with_frontmatter(&merged, nbody);
                }
                return Ok(replaced_raw);
            }
        }
        "replace_section" | "insert_before_section" | "insert_after_section" => {
            let sel = section.ok_or_else(|| anyhow!("{command} requires `section`"))?;
            let add = content.ok_or_else(|| anyhow!("{command} requires `content`"))?;
            let span = find_section(&body, sel)?;
            let mut lines: Vec<String> = body.lines().map(|l| l.to_string()).collect();
            let add_lines: Vec<String> = add.lines().map(|l| l.to_string()).collect();

            match command {
                "replace_section" => {
                    let end = if replace_subsections {
                        span.end_line_with_sub
                    } else {
                        span.end_line_no_sub
                    };
                    // Keep heading if replacement doesn't start with a heading
                    let starts_with_heading = add.trim_start().starts_with('#');
                    let replace_start = if starts_with_heading {
                        span.start_line
                    } else {
                        span.start_line + 1
                    };
                    lines.splice(replace_start..end, add_lines);
                }
                "insert_before_section" => {
                    lines.splice(span.start_line..span.start_line, add_lines);
                }
                "insert_after_section" => {
                    lines.splice(span.end_line_with_sub..span.end_line_with_sub, add_lines);
                }
                _ => unreachable!(),
            }
            body = lines.join("\n");
            if !body.ends_with('\n') {
                body.push('\n');
            }
        }
        other => bail!("Unsupported edit command: {other}"),
    }

    render_with_frontmatter(&fm, &body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_frontmatter_observations_and_wikilinks() {
        let raw = r#"---
title: NAS 内存优化
type: fact
status: active
tags:
  - nas
  - rust
---
# NAS 内存优化

- [fact] Basic Memory Python 版占用 1.4GB #memory (实测)
- relates_to [[极空间 NAS]]
参考 [[AgentHub|工作流中枢]]
"#;
        let parsed = parse_note("notes/AgentHub/nas-mem.md", raw.as_bytes());
        assert_eq!(parsed.title, "NAS 内存优化");
        assert_eq!(parsed.note_type, "fact");
        assert!(parsed.tags.contains(&"nas".to_string()));
        assert!(parsed.tags.contains(&"memory".to_string()));
        assert_eq!(parsed.observations.len(), 1);
        assert_eq!(parsed.observations[0].category, "fact");
        assert_eq!(parsed.relations.len(), 2);
        assert_eq!(parsed.relations[0].relation_type, "relates_to");
        assert_eq!(parsed.relations[0].to_name, "极空间 NAS");
        assert_eq!(parsed.relations[1].to_name, "AgentHub");
    }

    #[test]
    fn edits_section_and_metadata() {
        let raw = "---\ntitle: Demo\nstatus: draft\n---\n# Title\n## Decisions\nOld line\n## Next\nKeep\n";
        let mut meta = Map::new();
        meta.insert("status".into(), Value::String("active".into()));
        let edited = apply_edit(
            raw,
            "replace_section",
            Some("New decision"),
            Some("Decisions"),
            None,
            1,
            true,
            Some(&meta),
        )
        .unwrap();
        assert!(edited.contains("status: active"));
        assert!(edited.contains("## Decisions\nNew decision\n## Next"));
    }
}
