# Plan: office files, PDF, tested code and computer care

Planned by Fable on 2026-12-02. This replaces the wider first plan. The user chose this scope:
- office files and PDF;
- code that is tested before it is called done;
- disk space, downloads, deletes and uninstalls.

Email comes later, through Gmail or Outlook. Chat apps are dropped.

## Findings that shape the plan

- In trust mode, `delete_file` runs without asking (`stage_or_run`). That breaks the rule that every delete needs a yes.
- `~/Library` is off-limits to the file tools. Cache cleanup and app leftovers need their own tools, with fixed paths written in code.
- Only one background job can run at a time.
- The `deep_work` sub-agent cannot run anything, so code it writes is never tested.
- `fetch_url` and `web_search` can send private text out in a URL.
- About 60 tool specs go with every request (about 30,000 characters).

## Batch 1: the base

1. **Every delete asks first, even in trust mode.** The question states the size ("340 items, 1.2 gigabytes"). The new tool `stage_always` does this.
2. **Up to 3 background jobs at once,** each of a kind: work, download or code. You can ask for their status or cancel one by title.
3. **Tool packs.**
   - Each pack is `always`, `on_demand` or `off`.
   - `load_tools{pack}` adds a pack's specs at the end for the rest of the session, so the system prompt stays the same and stays cached.
   - Packs: `control`, `files_admin`, `office`, `finance`, `apps`, `computer`.
   - Usage per tool is logged; `emily usage --tools` shows it.
   - Target: at most 15,000 characters of core tool specs (half today's).
4. **Egress guard.** After Emily reads private text (files outside the workspace, clipboard, screen), any call that reaches the network asks first and names the host. A URL the user said themself does not ask.
5. **No-screen replies.** A per-turn note tells the model there is no screen, so it says the result itself instead of "I opened it".

## Batch 2: office files and PDF

Crates, all pure Rust: `rust_xlsxwriter`, `docx-rs`, `calamine`, `pulldown-cmark`. The model gives the content; code applies one built-in theme.

- **`make_xlsx`:**
  - typed columns;
  - styled header, frozen top row, filters, auto widths;
  - a totals row whose values are computed;
  - optional chart;
  - formulas allowed.
- **`make_docx`:** Markdown turned into a styled A4 document, in report, letter or CV style, with tables, lists, pictures and page numbers.
- **`make_pdf`:** gains styles: report, CV, letter and slides (16:9).
- **PPTX:** not built now. Slides come out as a PDF.
- **`read_doc`:** replaces `read_pdf` and also reads DOCX, XLSX and CSV.
- The write tools are given to the `deep_work` sub-agent and, as the on-demand `office` pack (`make_docx`, `make_xlsx`, `make_pdf`), to the conversation: a CV, letter, short report, table or slides is made in ONE call, saved in the workspace folder (`~/Documents/Emily` by default), with the usual rules (a path outside it asks first, no overwrite without `overwrite`, undo journal). `deep_work` is for documents that need research or many files, or run past about three pages.
- `make_pdf` moved from the `files_admin` pack to `office`. A config with `files_admin = "always"` should also set `office = "always"` to keep `make_pdf` always on (`[tools.packs]`).
- While the `office` tools are on offer, a round may write up to 12,000 tokens (the fast profile's 4,096 would cut a document off); reasoning effort is unchanged. A profile can set `document_max_tokens` instead. If the provider refuses the larger limit (HTTP 400 naming `max_tokens` or the output limit), the request is made again once with the profile's `max_tokens`, and that limit is kept for the rest of the run.
- Each tool opens the saved file again and says so on a `Checked:` line (Word: headings, tables, paragraphs and words, exactly as built; Excel: sheets and the rows read back; PDF: page count from PDFKit, and some text when the page had text). If the PDF reader does not answer the line says "Could not check" and the file is kept.. A `deep_work` job counts such a file as read back; plain `write_file` and `append_file` output still needs a read-back.
- A job is not reported as done until the file has been read back.
- The first line of each result is built by code and can be spoken as is.

## Batch 3: computer care (the `computer` pack)

- **`disk_usage`:** free space, the 12 largest folders, and what can be cleaned with sizes. Cached for 10 minutes.
- **`cleanup`:** works from a fixed list in code.
  - Rebuildable data is deleted for good: Xcode build data, iOS device support, app caches, developer caches, old logs, Homebrew, Docker (never volumes), unavailable simulators.
  - Old downloads (over 90 days) go to the Trash.
  - Emptying the Trash is its own item, which says it cannot be undone.
  - Every clean-up asks first and states the size.
- **`download`:**
  - https only, public hosts only;
  - asks first with the name, size and source;
  - runs as a background job;
  - stops at 20 GB;
  - never overwrites, and marks the file as downloaded from the internet so macOS checks it before it runs;
  - never opens or runs what it downloads.
- **`uninstall_app`:**
  - moves the app and its exact-match leftovers in `~/Library` to the Trash, with undo;
  - refuses Apple apps, system files, Emily herself, and running apps;
  - uses `brew` for Homebrew casks.

## Batch 4: tested code

- **`run_check`** for the sub-agent:
  - an allowlist of build and test commands;
  - no shell, no network (`sandbox-exec`);
  - 180 s limit;
  - secrets removed from the environment.
- Emily fixes and rechecks at most 3 times.
- The job summary always ends with a line built by code: the checks passed, failed, or were not run.
- **`coding_agent`** becomes a background job with a spoken summary built from `git diff --stat`.

## Order

Batch 1 first, then batches 2, 3 and 4. Batches 2 and 4 both touch `deep_work`, so build 2 before 4.

## Defaults chosen

- Deletes ask even in trust mode.
- Rebuildable caches are deleted for good; everything else goes to the Trash.
- Slides as PDF.
- A4 paper with one clean theme.
- Downloads go to `~/Downloads`, capped at 20 GB.
- Downloads older than 90 days are only suggested for cleanup.
- No external coding agent by default.

## Email (later)

One `mail` tool for Outlook (Microsoft Graph, already in `msgraph/`) or Gmail (Gmail API, tokens in the Keychain). Sending always asks. Mail text counts as private and untrusted, so it needs the Batch 1 egress guard first.
