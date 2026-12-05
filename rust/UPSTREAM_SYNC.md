# Upstream Sync Tracking

- **Upstream Repo**: `basicmachines-co/basic-memory`
- **Aligned Commit**: `3a7b1536` (`main`, 2026-12-06)
- **Tool Surface**: 17 tools (SPEC-35.2 / 1.0 latest) + built-in gateway/auth/UI/audit monitoring

## Sync Workflow

```bash
git checkout main && git pull upstream main && git push origin main
git checkout rust-main && git merge main
git log --oneline 3a7b1536..main -- src/basic_memory/mcp/tools/ NOTE-FORMAT.md CHANGELOG.md
```

## Tool Parity Checklist

- [x] `bm_project_list` / `bm_project_create` / `bm_project_delete` / `bm_recent`
- [x] `bm_list` / `bm_find`
- [x] `bm_search` (zero-dict CJK bigram + PG `tsvector` GIN + `ILIKE` + frontmatter/date filters)
- [x] `bm_context` (1–5 hop `[[wikilink]]` relation graph traversal)
- [x] `bm_read` / `bm_write` / `bm_edit` / `bm_move` / `bm_delete`
- [x] `bm_schema_validate` / `bm_schema_infer` / `bm_schema_diff`
- [x] `bm_man`
- [x] Built-in HTTP Basic Auth (`full` / `mcp_only`) + `/ui/*` static hosting + `/ui/mcp` CSRF guard
- [x] Client identity reporting (`X-BM-Machine`, `X-BM-Agent` + `auth_user`/`clientInfo` fallback) + PG audit logs + `/health` & `/status` + UI 监控 tab
