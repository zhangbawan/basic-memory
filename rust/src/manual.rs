use serde_json::{Value, json};

pub struct ManualPage {
    pub name: &'static str,
    pub summary: &'static str,
    pub body: &'static str,
}

pub const MANUAL_PAGES: &[ManualPage] = &[
    ManualPage {
        name: "overview",
        summary: "Basic Memory Rust MCP server overview, note format, and workflow",
        body: "# Basic Memory (Rust Edition)\n\nLocal-first Markdown knowledge graph backed by PostgreSQL FTS (CJK bigram + ASCII compound tokenizer) + relation graph.\n\n## Note Format\n- YAML frontmatter (`title`, `type`, `status`, `tags`, `aliases`, `verified_at`, `review_on`)\n- Observations: `- [category] fact content #tag (optional context)`\n- Relations: `- relation_type [[Target Note]]` or inline `[[Target Note]]`\n\n## Client Identity Headers\nSend `X-BM-Machine` and `X-BM-Agent` HTTP headers so audit logs & `/status` attribute every tool call accurately.",
    },
    ManualPage {
        name: "bm_search",
        summary: "Full-text Chinese/English search with frontmatter & date filters",
        body: "# bm_search\n\nSearches notes and observations using zero-dict CJK bigram + ASCII compound tokenization with PostgreSQL `tsvector` GIN index.\n\nParameters:\n- `query`: keywords (Chinese & English supported)\n- `project` / `projects` / `all_projects`: project scope\n- `path`: folder prefix filter\n- `note_types`, `filters` (frontmatter JSON matching), `categories` (observation categories), `since` (`7d`, `24h`, ISO date)\n- `compact`: true omits excerpts; `lines`: return matching line windows.",
    },
    ManualPage {
        name: "bm_read",
        summary: "Read full note, specific section, or line range with checksum",
        body: "# bm_read\n\nReads a note by file path, permalink, `memory://` URI, or exact title.\nReturns `checksum` (SHA-256) to pass as `expected_checksum` on subsequent `bm_edit` or `bm_write` calls for optimistic concurrency safety.\nSupports `section` (`Decisions`, `Auth/Decisions`, `Decisions[1]`), `start_line`, `end_line`, `max_tokens`, `include_frontmatter`, `include_content`.",
    },
    ManualPage {
        name: "bm_write",
        summary: "Create or overwrite a Markdown note",
        body: "# bm_write\n\nCreates a new Markdown note or replaces an existing note (requires `overwrite: true` or `expected_checksum`).\nAddress by `identifier` (`notes/topic/name.md`) or `title` + `directory`. Merges `tags`, `note_type`, and `metadata` into frontmatter.",
    },
    ManualPage {
        name: "bm_edit",
        summary: "Targeted edits on an existing note with optimistic locking",
        body: "# bm_edit\n\nCommands:\n- `append` / `prepend`\n- `find_replace` (`find_text`, `content`, `expected_replacements`)\n- `replace_section` / `insert_before_section` / `insert_after_section` (`section`, `content`, `replace_subsections`)\n- `set_metadata` (`metadata`)\nAlways pass `expected_checksum` from `bm_read` when updating shared notes.",
    },
    ManualPage {
        name: "bm_context",
        summary: "Traverse [[wikilink]] relation graph around a note",
        body: "# bm_context\n\nBuilds 1–5 hop incoming and outgoing relation graph context starting from a note path, permalink, `memory://` URL, or glob pattern.",
    },
    ManualPage {
        name: "bm_list",
        summary: "List one directory level inside a project",
        body: "# bm_list\n\nLists folders first, then notes in a single directory level (`path`, `glob`, `sort`, `page`, `page_size`).",
    },
    ManualPage {
        name: "bm_find",
        summary: "Recursively find files by glob or frontmatter metadata filters",
        body: "# bm_find\n\nWalks up to `depth` folder levels to match filenames (`name`) or frontmatter `filters` and return requested `fields`.",
    },
    ManualPage {
        name: "bm_move",
        summary: "Move or rename a note or directory",
        body: "# bm_move\n\nMoves a note (`identifier`) or directory (`path`) to `destination` (trailing `/` moves inside folder) and re-indexes PostgreSQL immediately.",
    },
    ManualPage {
        name: "bm_delete",
        summary: "Delete a note or directory",
        body: "# bm_delete\n\nDeletes a note (`identifier`, optional `expected_checksum`) or directory (`path` with `recursive: true`).",
    },
    ManualPage {
        name: "bm_project",
        summary: "Manage projects (`bm_project_list`, `bm_project_create`, `bm_project_delete`, `bm_recent`)",
        body: "# Project Tools\n- `bm_project_list`: list available projects\n- `bm_project_create`: create and register a project folder\n- `bm_project_delete`: remove a project (when enabled)\n- `bm_recent`: list recently updated notes in a project (`since`, default `7d`).",
    },
    ManualPage {
        name: "bm_schema",
        summary: "Picoschema tools (`bm_schema_validate`, `bm_schema_infer`, `bm_schema_diff`)",
        body: "# Schema Tools\nValidate note frontmatter against `type: schema` notes, infer candidate schemas from existing notes, or inspect schema drift.",
    },
];

pub fn lookup_manual(page: Option<&str>, query: Option<&str>) -> Value {
    if let Some(p) = page.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let norm = p
            .to_lowercase()
            .replace('-', "_")
            .split('(')
            .next()
            .unwrap_or("")
            .to_string();
        if let Some(found) = MANUAL_PAGES.iter().find(|m| {
            m.name == norm
                || norm.starts_with(m.name)
                || m.name.replace("bm_", "") == norm.replace("bm_", "")
        }) {
            return json!({
                "page": found.name,
                "summary": found.summary,
                "content": found.body
            });
        }
        return json!({
            "error": "NOT_FOUND",
            "message": format!("Manual page '{p}' not found"),
            "available_pages": MANUAL_PAGES.iter().map(|m| m.name).collect::<Vec<_>>()
        });
    }

    if let Some(q) = query.map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()) {
        let words: Vec<&str> = q.split_whitespace().collect();
        let hits: Vec<Value> = MANUAL_PAGES
            .iter()
            .filter(|m| {
                let hay = format!("{} {} {}", m.name, m.summary, m.body).to_lowercase();
                words.iter().all(|w| hay.contains(w))
            })
            .map(|m| json!({"page": m.name, "summary": m.summary}))
            .collect();
        return json!({"query": q, "pages": hits});
    }

    json!({
        "pages": MANUAL_PAGES.iter().map(|m| json!({"page": m.name, "summary": m.summary})).collect::<Vec<_>>()
    })
}
