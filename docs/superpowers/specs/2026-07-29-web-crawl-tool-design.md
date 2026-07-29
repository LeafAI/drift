# `web_crawl` Tool — Design

**Date:** 2026-07-29
**Status:** Draft (pending subagent implementation)

## Goal

Extend drift's web tooling with a crawler that fetches a website starting from a given URL,
follows same-host links up to a configurable depth, optionally converts each page's HTML to
Markdown, and mirrors the site's URL path structure onto a local destination directory — so a
page at `https://host/guide/intro` lands at `<destination>/guide/intro.md` (or `.html` when not
converting).

This is implemented as a new, independent tool (`web_crawl`) rather than an extension of the
existing `web_fetch` tool. `web_fetch` is a single synchronous GET with no filesystem side
effects and a minimal permission footprint (`HttpFetch` only); crawling is a fundamentally
different operation — recursive multi-request, writes to disk, runs for potentially tens of
seconds — and deserves its own tool identity, schema, and permission pair
(`HttpFetch` + `FsWrite`), rather than growing `web_fetch`'s schema with a large set of
crawl-only, mostly-irrelevant-to-single-fetch parameters.

## Locked decisions (from user review)

1. **Tool name:** `web_crawl`.
2. **"Position" = local destination directory**, not a URL path filter. The requirement is that
   the local file tree mirrors the website's URL path structure under that destination directory
   — there is no separate "only crawl this URL subtree" constraint in scope for this iteration.
3. **`same_host_only` (default `true`)** is the only crawl-scope guard — no `path_prefix` filter.
4. **HTML → Markdown conversion is optional**, selected via `to_markdown` (default `false`,
   preserving original HTML on disk when unset).

## Non-goals (explicitly out of scope for this iteration)

- No `robots.txt` compliance checking. The tool description will instruct the calling model that
  `web_crawl` must only be pointed at content the user has the right to fetch, but no automated
  robots.txt fetch/parse is implemented.
- No concurrent/async fetching. Pages are crawled sequentially, synchronous `ureq` calls (matching
  the existing `web_fetch`/`web_download` style), separated by a configurable rate-limit delay.
  This keeps the implementation simple and avoids bursting requests against the target site.
- No JavaScript rendering — the tool fetches raw HTML only, same as `web_fetch`. Sites that
  render content client-side will not be captured correctly; this is a known and accepted
  limitation.
- No CSS-selector-scoped extraction ("crawl until this DOM position") — "position" here means the
  local destination path only, per decision #2 above.

## Parameters

```json
{
  "url": "https://docs.example.com/guide/",
  "destination": "./scraped-docs",
  "max_depth": 2,
  "max_pages": 50,
  "same_host_only": true,
  "to_markdown": false,
  "rate_limit_ms": 300
}
```

| Field | Required | Default | Notes |
|---|---|---|---|
| `url` | yes | — | Starting URL to crawl from. |
| `destination` | yes | — | Local directory the file tree is written under. Created if absent. |
| `max_depth` | no | `2` | Link-hop limit from the start page (0 = only the start page itself). |
| `max_pages` | no | `50` | Hard cap on total pages fetched, regardless of depth — safety valve against accidentally crawling a large site. |
| `same_host_only` | no | `true` | When true, only follow links whose host matches the start URL's host. |
| `to_markdown` | no | `false` | Convert each fetched page's HTML body to Markdown before writing. When false, raw HTML is written as-is. |
| `rate_limit_ms` | no | `300` | Delay between successive page fetches, in milliseconds. |

## Path mapping ("position" + structure mirroring)

Given `destination = "./scraped-docs"`:

| URL | `to_markdown` | Local path |
|---|---|---|
| `https://host/guide/intro` | `true` | `scraped-docs/guide/intro.md` |
| `https://host/guide/intro` | `false` | `scraped-docs/guide/intro.html` (or original extension if present) |
| `https://host/guide/intro?x=1#y` | any | same as above — query string and fragment are dropped |
| `https://host/` | any | `scraped-docs/index.md` / `index.html` |
| `https://host/guide/` | any | `scraped-docs/guide/index.md` / `index.html` |
| `https://host/assets/style.css` | `false` | `scraped-docs/assets/style.css` (original extension preserved verbatim) |

Rule of thumb: the URL path is used as-is (percent-decoded, with `..`/`.` segments rejected —
reusing `normalize_path_lexically`-style handling — to prevent a malicious page linking outside
`destination`); a path ending in `/` or with no final segment gets an `index` filename; the
extension is rewritten to `.md` only when `to_markdown` is true and the fetched content is HTML.

## Permission model

Reuses existing `Permission` variants — no new variant needed:

```rust
fn required_permissions(&self, input: &Value) -> Vec<Permission> {
    let mut perms = match input.get("url").and_then(|v| v.as_str()) {
        Some(url) => vec![Permission::HttpFetch(url.to_string())],
        None => Vec::new(),
    };
    perms.extend(fs_write_perm(input, "destination"));
    perms
}
```

## Output shape

```json
{
  "url": "https://docs.example.com/guide/",
  "destination": "/abs/path/scraped-docs",
  "pages_fetched": 23,
  "pages_skipped": 5,
  "pages_failed": 2,
  "files": [
    { "url": "https://docs.example.com/guide/intro", "path": "guide/intro.md", "status": 200 }
  ]
}
```

`pages_skipped` counts links discovered but not fetched (different host when `same_host_only`,
already visited, or `max_pages` reached). `pages_failed` counts fetch attempts that errored
(non-2xx, timeout, blocked private address); these do not abort the whole crawl — a single dead
link should not fail the entire operation. Both categories are itemized enough in `files` (or a
parallel `errors` array — implementer's choice, see open question below) for the calling model to
inspect what was actually captured.

## Implementation sketch

New code in `crates/drift-tools/src/tools/web.rs`, alongside `WebFetchTool`/`WebDownloadTool`,
reusing:
- `http_agent()` / `enforce_no_private_address()` — the latter applied to **every** discovered
  link before fetching it, not just the start URL, since a fetched page's content is untrusted
  and must not be able to redirect the crawler into a private/internal address.
- `MAX_BODY_BYTES` per-page cap (already defined) plus the new `max_pages` total-page cap.
- `expand_tilde()` / parent-directory creation pattern from `WebDownloadTool::execute`.

```rust
pub struct WebCrawlTool {
    block_private_network: bool,
}

impl WebCrawlTool {
    pub fn new(block_private_network: bool) -> Self { Self { block_private_network } }
}

impl Tool for WebCrawlTool {
    fn name(&self) -> &str { "web_crawl" }
    fn description(&self) -> &str {
        "Crawls a website starting from a URL, following same-host links up to a depth limit, \
         optionally converting each page to Markdown, and mirroring the site's URL path \
         structure onto a local destination directory. Only use on content you have the right \
         to fetch."
    }
    fn required_permissions(&self, input: &Value) -> Vec<Permission> { /* see above */ }
    fn parameters_schema(&self) -> schemars::Schema { /* see Parameters table */ }

    fn execute(&self, input: &Value, _ctx: &SessionContext) -> Result<Value, ...> {
        let mut visited: HashSet<String> = HashSet::new();
        let mut queue: VecDeque<(String, u32)> = VecDeque::from([(start_url.clone(), 0)]);
        let mut files = Vec::new();
        let (mut fetched, mut skipped, mut failed) = (0u32, 0u32, 0u32);

        while let Some((url, depth)) = queue.pop_front() {
            if visited.contains(&url) { continue; }
            if fetched >= max_pages { skipped += 1; continue; }
            visited.insert(url.clone());

            if self.block_private_network {
                if enforce_no_private_address(&url).is_err() { failed += 1; continue; }
            }

            let body = match fetch_body(&url) { Ok(b) => b, Err(_) => { failed += 1; continue; } };
            fetched += 1;

            let rel_path = url_to_relative_path(&url, to_markdown);
            let out_path = dest_dir.join(&rel_path);
            std::fs::create_dir_all(out_path.parent().unwrap())?;
            let content = if to_markdown { html_to_markdown(&body) } else { body.clone() };
            std::fs::write(&out_path, &content)?;
            files.push(json!({ "url": url, "path": rel_path, "status": 200 }));

            if depth < max_depth {
                for link in extract_links(&body, &url) {
                    if same_host_only && !same_host(&link, &start_url) { skipped += 1; continue; }
                    if !visited.contains(&link) { queue.push_back((link, depth + 1)); }
                }
            }
            std::thread::sleep(Duration::from_millis(rate_limit_ms));
        }

        Ok(json!({ "url": start_url, "destination": dest_dir, "pages_fetched": fetched,
                    "pages_skipped": skipped, "pages_failed": failed, "files": files }))
    }
}
```

Helper functions to add:
- `url_to_relative_path(url: &str, to_markdown: bool) -> PathBuf` — implements the path mapping
  table above; must reject/normalize `..` segments in the URL path so a malicious page cannot
  write outside `destination`.
- `extract_links(html: &str, base_url: &str) -> Vec<String>` — parse `<a href>` (and optionally
  `<link>`) via `scraper`, resolve relative URLs against `base_url` via the `url` crate, drop
  fragments/non-http(s) schemes (`mailto:`, `javascript:`, etc.).
- `same_host(a: &str, b: &str) -> bool` — host comparison via the `url` crate (case-insensitive,
  ignoring port by default — open question below).
- `html_to_markdown(html: &str) -> String` — strip `<script>`/`<style>`/`<nav>`/`<footer>`/`<header>`
  noise via `scraper`, then convert the remaining body via the chosen HTML→Markdown crate. Not a
  full Readability-grade extraction — a basic denoise pass only.

## New dependencies

```toml
# workspace Cargo.toml [workspace.dependencies]
url = "2"          # robust URL parsing/resolution — needed for relative link resolution,
                    # host comparison, and safer path extraction than the existing hand-rolled
                    # host_and_port() (which only supports the narrow SSRF-check use case)
scraper = "0.20"    # HTML parsing + CSS-selector-based link/noise-tag extraction
htmd = "0.1"        # HTML -> Markdown conversion (final crate choice can be swapped for
                    # html2md/similar if htmd proves unsuitable during implementation —
                    # not a locked decision, just the initial pick)
```

All three are pure-Rust, MIT/Apache-licensed, no C dependencies — consistent with the rest of the
dependency tree (`scraper`/`ego-tree`-based, no `openssl`-style native deps introduced).

`drift-tools/Cargo.toml` adds `url`, `scraper`, `htmd` as direct dependencies (referencing the
workspace-level `url` entry; `scraper`/`htmd` can be workspace or crate-local — implementer's
choice, prefer workspace-level for consistency with existing deps like `grep-regex`).

## Integration points

1. `crates/drift-tools/src/tools/web.rs` — new `WebCrawlTool` struct + helpers + tests.
2. `crates/drift-tools/src/lib.rs` — `pub use tools::web::{WebCrawlTool, WebDownloadTool, WebFetchTool};`
3. `crates/drift/src/main.rs::build_tool_registry` — register:
   ```rust
   tool_registry.register("web_crawl", WebCrawlTool::new(block_private));
   ```
4. `USAGE.md` — add a `web_crawl` row to the built-in tools table plus a parameters subsection,
   matching the existing `web_fetch`/`web_download` documentation style.
5. Tests — follow the existing pattern in `web.rs`'s `#[cfg(test)] mod tests`: unit tests for the
   pure helpers (`url_to_relative_path`, `extract_links`, `same_host`) that don't need network
   access, plus network-dependent integration tests that gracefully skip on failure (matching
   `test_web_fetch_https_url`'s `Err(_e) => { /* Network not available in CI / offline — skip */ }`
   pattern) rather than asserting success unconditionally.

## Open questions for the implementer to resolve inline (non-blocking, use best judgment)

- Whether `same_host` should treat `www.example.com` and `example.com` as the same host (likely
  yes, to match common crawler expectations) — pick a reasonable default and document it in the
  function's doc comment.
- Whether `pages_failed` entries should be listed in a separate `errors: [{url, reason}]` array in
  the output JSON, or folded into `files` with a `status`/`error` field — either is acceptable, but
  the chosen shape must be covered by a test.
- Exact HTML→Markdown crate (`htmd` vs `html2md` vs `mdka` etc.) — pick whichever compiles cleanly
  and produces reasonable output for a couple of manually-checked real pages; this is not a
  contract any other part of the codebase depends on.

## Verification checklist for the implementer

- `cargo check -p drift-tools` and `cargo check -p drift` — both clean.
- `cargo clippy -p drift-tools --all-targets -- -D warnings` — clean (workspace lint-clean policy).
- `cargo test -p drift-tools` — all passing, including new tests for `WebCrawlTool` and its
  helpers.
- Manual smoke test against a real small site (e.g. a few-page docs site) verifying: (a) the local
  file tree mirrors the URL structure, (b) `to_markdown: true` produces readable Markdown without
  nav/footer noise, (c) `same_host_only: true` does not follow external links, (d) a page linking
  to a private/internal address is skipped rather than fetched.
- Update `USAGE.md`.
- Do NOT commit — leave changes staged/unstaged for the parent session to review.
