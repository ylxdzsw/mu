---
name: exa-search
description: Search the web by meaning with Exa, or extract relevant passages and Markdown from known URLs and PDFs.
requires_env: EXA_API_KEY
---

# Exa Search

`POST https://api.exa.ai/search` and `POST https://api.exa.ai/contents` accept
JSON with camelCase fields and the header `x-api-key: $EXA_API_KEY`.

## Search

- `query` (required): a question, keywords, or a description of the pages sought.
- `type` defaults to `auto` (semantic and keyword retrieval). `lite` is cheaper
  and faster, serves cached content only, and rejects `contents.maxAgeHours`.
  `deep-lite` and `deep` perform multi-step research with synthesis. `fast`
  and `instant` are legacy modes.
- `numResults` defaults to 10, with a public maximum of 100. Fewer results may
  be returned. There is no pagination.
- `includeDomains` and `excludeDomains` accept arrays of hostnames, path
  prefixes, or wildcard subdomains, e.g. `["example.org/docs", "*.example.net"]`.
- `startPublishedDate` and `endPublishedDate` filter by publication date
  (ISO 8601 timestamps), independently of when Exa fetched the page.
- `results[]` contains `title`, `url`, `publishedDate` when available, and
  any requested page content. Without `contents`, search returns metadata.

## Page content

`/search` nests these options under `contents`. `/contents` takes them at the
top level alongside `urls`, an array of known URLs including PDFs and
JavaScript-rendered pages.

- `highlights: true` returns query-relevant excerpts in `results[].highlights`,
  an array of strings. Exa varies the length by relevance. The object form
  accepts `query` to focus extraction and `maxCharacters` to cap the total
  excerpt length per URL.
- `text: true` returns the page body as Markdown in `results[].text`.
  `text: {"maxCharacters": 8000}` limits characters per URL, not across results.
- `maxAgeHours` controls cache age. `-1` means cache only; `0` requests content
  fetched within the last 60 seconds. A positive value triggers a fresh fetch
  for older pages, with the cached copy as fallback. By default `/search` uses
  cached content of any age; `/contents` also fetches pages missing from cache.
- Some domains are cache-only. `/contents` reports per-URL success or failure
  in `statuses[]`, with `source` distinguishing `cached` from `crawled`.
  `/search` does not report this distinction.

`livecrawl` and `highlights.numSentences` are deprecated.
`highlights.highlightsPerUrl` is ignored.

## Billing and limits

Search pricing includes the first 10 results with text and highlights. Extra
results cost more. `/contents` bills per page per content type. `costDollars.total`
reports request cost. Rate limits are shared across the team (HTTP 429);
exhausted credits or key budgets return HTTP 402.

## Examples

Domain-filtered search with excerpts:

```bash
set -o pipefail
curl --fail-with-body -sS https://api.exa.ai/search \
  -H "x-api-key: $EXA_API_KEY" \
  --json '{"query":"When is cancelling a Rust future safe?",
           "includeDomains":["tokio.rs","docs.rs/tokio"],
           "numResults":5,"contents":{"highlights":true}}' |
  jq -c '.error // (.results[] | {title,url,highlights})'
```

Text from a known URL:

```bash
curl --fail-with-body -sS https://api.exa.ai/contents \
  -H "x-api-key: $EXA_API_KEY" \
  --json '{"urls":["https://tokio.rs/tokio/tutorial/select"],
           "text":{"maxCharacters":4000}}'
```

## Reference

- https://exa.ai/docs/reference/search.md
- https://exa.ai/docs/contents/quickstart.md
- https://exa.ai/docs/admin/pricing.md
