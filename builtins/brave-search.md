---
name: brave-search
description: Search the web with Brave by keyword, exact phrase, site, language, or page age.
requires_env: BRAVE_API_KEY
---

# Brave Search

`GET https://api.search.brave.com/res/v1/web/search` accepts URL-encoded query
parameters and the header `X-Subscription-Token: $BRAVE_API_KEY`.

## Query parameters

- `q` (required): up to 600 characters and 75 words. Operators inside `q`
  include `"exact phrase"`, `site:example.org`, `filetype:pdf`, `intitle:`,
  `OR`, and `NOT`. `operators=false` disables operator parsing.
- `spellcheck` defaults to `true`. If Brave corrects the query, it searches
  for the corrected text and reports it in `query.altered`. `false` preserves
  unusual spellings such as code identifiers.
- `country` selects the market (default `US`, `ALL` for worldwide).
  `search_lang` selects the result language (default `en`, e.g. `ja`,
  `zh-hans`, `zh-hant`). `ui_lang` controls the interface language instead.
- `freshness` accepts `pd` (24 hours), `pw` (7 days), `pm` (31 days), `py`
  (365 days), or `YYYY-MM-DDtoYYYY-MM-DD`. Age is based on the page's
  reported publication or modification date, not the date of the event.

## Results

- `result_filter` restricts result types, e.g. `web` or `web,news`. By default
  the response includes all available types and can be a large single JSON line.
- `web.results[]` contains `title`, `url`, and `description`.
  `text_decorations=false` removes highlighting markers.
- `extra_snippets=true` adds up to five excerpts per page in each hit's
  `extra_snippets` array. This is the default on plans that include them.
- `count` applies only to web hits (1–20, default 20). `offset` is a zero-based
  page number (0–9), not a result index. Pages may overlap or be shorter than
  `count`. `query.more_results_available` indicates whether another page exists.

## Rate limits

Limits are shared across keys on the same subscription. `X-RateLimit-Limit`,
`X-RateLimit-Remaining`, and `X-RateLimit-Reset` contain comma-separated values
for the per-second and monthly windows, then any organization limit. Reset
values are seconds from now. A monthly limit of `0` means no monthly quota.

HTTP 429 `error.code` distinguishes `RATE_LIMITED` (per-second window) from
`QUOTA_LIMITED` (monthly quota). HTTP 402 indicates exhausted credits or a
spending limit.

## Example

```bash
set -o pipefail
curl --fail-with-body -sSG https://api.search.brave.com/res/v1/web/search \
  -H "X-Subscription-Token: $BRAVE_API_KEY" \
  --data-urlencode 'q=site:doc.rust-lang.org "E0382"' \
  -d spellcheck=false -d result_filter=web -d count=5 -d text_decorations=false |
  jq -c '.error // (.web.results[]? | {title,url,description})'
```

## Reference

- https://api-dashboard.search.brave.com/api-reference/web/search/get/index.html.md
- https://api-dashboard.search.brave.com/documentation/resources/search-operators/index.html.md
- https://api-dashboard.search.brave.com/documentation/guides/rate-limiting/index.html.md
