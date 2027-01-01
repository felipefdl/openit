# OpenIt application architecture

Status: Approved
Date: 2026-09-08

This spec defines how OpenIt is built: its modules, the seams between them, the document lifecycle, the reader and editor surfaces, resource permissions, and the verification bar. `VISION.md` owns what the product is; this document owns how the parts fit. It is not an implementation plan.

## Scope

In scope: the desktop application on macOS, Windows, and Linux, the shared document library, the `openit` command, and the macOS Quick Look extension's contract with the library.

Out of scope: exact UI styling, benchmark thresholds (measured, not invented; see Performance), and the internals of the gpui-base changes this design requires (each gets its own upstream change with its own review).

## Approach

OpenIt organizes the application around documents. It uses GPUI Kit 1.2.0 on official GPUI 0.3.0 (`EditorState`/`Editor` for text, `TextViewState`/`TextView` for Markdown) and focused helpers for bounded image decoding and local asset permissions. It does not import a repository model, mandatory autosave, another application's window shell, or another product's branding, and it does not introduce a library shared with another application.

Alternatives considered and rejected:

- Starting from a repository-session application and stripping it into a viewer: reuses more code up front, but every file-opening, persistence, and window path assumes a repository session and a single selected file, which contradicts one document per window and explicit saving.
- A shared viewer library with another application: centralizes fixes, but creates a coordination surface before OpenIt's needs are proven.

## Modules

| Module | Responsibility | Depends on |
| --- | --- | --- |
| Document library (Rust crate, no GPUI) | Loading and saving, draft recovery, format detection, schema validation, resource policy and resolver, settings model, PDF page rendering, text layer, and Markdown conversion | `ropey`, `jsonschema`, `jsonc-parser`, `psl`, `image`, `hayro`, `pdf-inspector` |
| Desktop application (GPUI) | Windows, document sessions, editor and reader surfaces, menus, shortcuts, clipboard, drag and drop, open-request routing, permission bar, update checks | Document library, gpui-kit |
| `openit` command | The app binary is the command: it turns arguments into open requests and hands them to the running instance or starts one | Desktop application |
| Quick Look extension (macOS) | Read-only static presentation of supported types inside Finder | Document library only |

The document library has no GPUI dependency and no window state. It is the test surface for most contracts.

### State ownership

- Each window owns exactly one document session: source identity, unsaved content, current mode, viewing and editing position, selected content type, and selected schema.
- Application-wide services own settings, permissions, recovery storage, background work, and open-request routing. There is no workspace model.
- While editing, gpui-kit's `EditorState` owns the live text buffer. Saving, recovery, validation, and preview consume revision-tagged snapshots; nothing maintains a second editable buffer.
- File operations and expensive processing run off the UI thread. Every result carries the document revision it was computed from; a result for an older revision is dropped, never applied.

## Toolchain and quality bar

OpenIt adopts the Rust quality bar from the That's Home project unchanged, with the MSRV raised to 1.101:

- Edition 2024, `rust-version = "1.101"`, virtual workspace root with resolver `"3"`, crates under `crates/`.
- Root `Cargo.toml` `[workspace.lints]`: `unsafe_code = "forbid"`, `missing_docs = "deny"`, clippy `all`, `pedantic`, `nursery`, and `cargo` at deny, the documented allow-list for known noise, and individually denied panic and silent-fail lints (`unwrap_used`, `expect_used`, `panic`, `todo`, `unimplemented`, `unreachable`, `indexing_slicing`, `string_slice`, `as_conversions`, `print_stdout`, `print_stderr`, `dbg_macro`, `await_holding_lock`, `await_holding_refcell_ref`, `allow_attributes_without_reason`). Every member crate sets `[lints] workspace = true`.
- `rustfmt.toml` (120 columns, 2 spaces), `clippy.toml` (thresholds, test allows, `msrv = "1.101"`), `deny.toml` (advisories, license allow-list, bans, crates.io only), `audit.toml`, `.cargo/config.toml` aliases, `.config/nextest.toml`.
- Dev profile with `line-tables-only` debug info and optimized dependencies; release profile with LTO, one codegen unit, strip, and overflow checks; `build-override` keeps build scripts unstripped.
- One gate, `just check`: format check, lint inheritance check, `cargo deny check`, `cargo audit`, `cargo machete`, clippy with `-D warnings` on all targets and features, and `cargo nextest run --workspace`. There is no `cargo test` fallback.
- `tracing` only for logging; typed errors with `?`; no `unwrap`, `expect`, or `panic!` outside tests; `#[expect(..., reason = "...")]` over bare `allow`.

GPUI contains unsafe code inside its own crates; `unsafe_code = "forbid"` applies to OpenIt's crates only. Both PDF crates forbid unsafe code themselves.

The human-readable contract lives in `docs/rust-quality.md`, copied from That's Home and edited for this workspace's gate list.

## Document lifecycle

### Identity

Each document has a stable session identity independent of its path. Clipboard text and images are untitled until saved. Copied file references open the original files.

### Snapshots and revisions

The session increments a revision on every `InputEvent::Change`. A snapshot is the O(1) shared `Rope` clone from `EditorState::text()` paired with that revision. The library receives snapshots at operation boundaries (save, checkpoint, validate, preview refresh) and materializes bytes only there.

### Saving

- `File > Save` (Cmd/Ctrl+S) writes to the current path. For untitled text it opens the native save panel with `Untitled.md`, `Untitled.json`, or `Untitled.txt`, according to the selected language. `File > Save As...` (Cmd/Ctrl+Shift+S in a text document) also works on an existing file, starting with its name and folder.
- Only a successful write changes the document's path. The window title, file watcher, recent files, language, schema, base for relative images, and recovery data follow the saved file. Canceling the panel or failing to write leaves the original document and edits in place and stops a pending close, replacement, or quit.
- A save captures one revision. Edits made during the write stay unsaved and mark the document dirty again. Returning the text buffer to its loaded or last-saved text, including through undo, clears the dirty marker and removes its stale draft; a recovered draft has no such baseline until saved or reloaded.
- Writes go to a temporary file in the target directory followed by an atomic rename. The original file is never truncated in place. On Unix, new documents and exports use `0666` minus the umask; existing files keep their permissions, and drafts, cache, and settings stay private.
- Writes to the same path are serialized across windows.
- `File > Autosave` is opt-in. It uses the same save path after a pause of 1 s for text or 5 s for images that can be saved in place. It never picks a destination for untitled content or resolves a conflict.
- Schema errors never block saving.

### Recovery

- Background checkpoints preserve unsaved content, source path, selected content type, selected schema, and position, keyed by session identity, in the platform data directory.
- Relaunch restores every document a crash or forced termination left unfinished, each in its own window.
- Recovery never writes to the original file.
- A failed checkpoint flush stops normal quit and reports the failure instead of silently losing work.

### Close and quit

- Quit asks each dirty document in turn: Save, Discard, or Cancel. Cancel stops the quit. Discard deletes that document's recovery data, so nothing returns on relaunch. A failed save keeps its window open and stops the quit. A PDF window checks its Markdown document even when the pages are in front.
- Explicitly closing a dirty document offers the same Save, Discard, and Cancel. Text and image prompts say "Discard removes the recovered draft as well." only for a recovered draft; other unsaved documents, including fresh clipboard content, say "Your changes will be lost if you don't save them."
- Closing the last window quits on Linux and Windows through the same quit path as Cmd/Ctrl+Q, unless an open is still in flight. On macOS the app stays resident with no windows so Dock reopen can show an empty one.

### External changes

- A clean text document reloads when its file changes on disk. The editor and preview keep the passage in view, including after an insertion above it. The editor keeps the caret and selection. A successful reload clears the previous read error and retries failed Markdown images.
- A dirty text document keeps its edits. The status bar distinguishes `File changed on disk`, `File changed while closed` (recovery), and `File was deleted` with a warning icon and text.
- Save offers Overwrite, Reload from Disk, Save As..., or Cancel. Overwrite replaces the observed version or recreates a deleted file. Reload from Disk discards local edits on a successful read. Save As... can keep both versions. A further change on disk requires another decision. Images have their own [save restrictions](#editing).

### Failures

A failed save or checkpoint keeps the buffer and shows an actionable error in the window it belongs to.

## Text and Markdown

### Modes

- Markdown opens in the last explicitly selected Preview/Edit mode, persisted app-wide; Preview is the initial default. Preview does not create an editor until needed. Once created, mode switches keep the same `EditorState`, so buffer, undo history, caret, and selection survive. Recovered Markdown drafts use the same opening preference and retain their saved text and cursor.
- Other supported text formats open directly in the editor.
- A title bar button and Cmd/Ctrl+Shift+E toggle modes and save the choice for subsequent Markdown windows and launches. Existing windows retain their own mode. The button shows the mode a click moves to: a pencil while previewing, an eye while editing.
- Preview refreshes only when the revision changes, not on hidden-preview keystrokes.
- Preview layout: `View > Markdown Preview Width` offers Readable (700 px, default), Wide (960 px), and Full Width. Fixed-width columns are centered and shrink to fit smaller windows; all presets retain at least 24 px side padding. Width changes apply to open previews and persist app-wide without changing editor wrapping. At 100%, body text is 16 px with 1.6 line height. Links, inline code, code blocks, and tables take their colors from the active theme. Tables wrap words and scroll sideways when wider than the column. `TextView` owns the scroll so it can lay out just the visible blocks.
- Front matter renders as metadata. GitHub Note, Tip, Important, Warning, and Caution alerts use themed blocks. Code blocks offer Copy Code. Toggling a task checkbox edits just its source marker, with the same undo and save behavior as an editor change.
- Hovering over a link shows its destination. Tab reaches text links and linked badges in centered image rows. Enter follows the focused link. HTTP, HTTPS, and `mailto:` links open through the system. Relative paths and `file:` links use normal file opening, including reuse of an open window. A `#fragment` jumps to a heading in this document or the linked Markdown file. Matching handles percent escapes, Unicode, and numbered duplicates. Missing files and headings produce a notice.
- The document view mounts gpui-base's window-level `TextSelectionLayer` without gpui-component's `Root`. Select All and Copy work on first opening the preview. A full-document copy excludes the layout-only spacer.
- `Edit > Find...` (Cmd/Ctrl+F) opens one floating find bar for preview, editor, and PDF pages. The 48 px row holds the query, previous and next buttons, count, and Done. It sits in the top-right corner over text (440 px wide, inset 8 px plus a 12 px scrollbar gutter) or centered over PDFs (up to 640 px wide). Opening and closing it does not reflow the document. The editor reserves a reveal margin while Find is open, and the preview adjusts its scroll after a reveal to keep matches clear of the bar.
- Enter, Down, and Cmd/Ctrl+G step forward; Shift+Enter, Up, and Cmd/Ctrl+Shift+G step back, wrapping at both ends. Escape from the field or document closes the bar and clears highlights, as does Done. Switching modes closes Find. In text and Markdown, a selection seeds the query; otherwise Find recalls the last query, even if closed before the search ran.
- Preview Find starts near the reading position. It matches rendered text, not Markdown source, folding case, ligatures, diacritics, and whitespace runs like PDF search (`openit_core::text_find`). All matches are highlighted, the current one more strongly. A reparse searches again.
- Editor Find uses gpui-kit's custom search API with its own panel hidden. Matching is literal and ignores case unless `Aa` is on. A new query reveals its current match. The replace toggle or `Edit > Find and Replace...` (Cmd+Shift+F on macOS, Ctrl+H elsewhere) opens the replacement row. Enter in that row or Replace changes the current match and advances. Cmd/Ctrl+Enter or Replace All changes every match, reports the count, and preserves the scroll position. Replacements are ordinary edits.

### Reading position

Switching modes follows the passage at the top of the viewport. Preview hit testing maps the visible text to a Markdown source offset; the editor maps source lines to wrapped display rows. After layout, the destination scrolls to the corresponding passage without moving the editor's caret or changing the selection or undo history.

`Edit > Go to Heading...` (Cmd/Ctrl+Shift+O) opens a transient picker with the prompt `Go to a heading...`. The list excludes front matter and fenced code. It starts at the section under the reading position in Preview or the caret in Edit. A pick reveals the heading and, in Edit, moves the caret there.

With the preview focused, Up/Down scroll 48 px; Page Up/Page Down and Shift+Space/Space scroll by a screen with 48 px overlap. Home/End, Ctrl+Home/End, and Cmd+Up/Down on macOS reach the start or end. These bindings do not apply while an input, find bar, or dialog has focus.

### Editing tools

GPUI Kit supplies syntax highlighting, undo/redo, multicursor editing, automatic bracket and quote closing, smart indentation, and the search and replace operations behind OpenIt's find bar. OpenIt adds a go-to-line prompt.

`Edit > Select Next Occurrence` (Cmd/Ctrl+D) uses the editor's `SelectNextOccurrence` action. It adds the next exact, case-sensitive match of the selection as another cursor, wraps at the end and stops once every occurrence is selected. From a bare caret it first selects the word under it, and that run matches whole words only. Pressed in the find bar, it first selects the current search match and returns focus to the text, so further presses and typing continue from there.

Language changes update the retained editor's highlighter and wrapping without replacing its buffer, selection, or undo history. No second editing engine, language server, or formatter. JSON-family schema completions are a `CompletionProvider` on `EditorState`. They open while typing and on demand with Ctrl+Space. Tab accepts the selected completion while the menu is open. Details in [Schema validation](schema-validation.md).

`Edit > Go to Line...` (Cmd/Ctrl+Alt+G, with Option for Alt on macOS) or the line/column readout opens a `line[:column]` prompt at the current position. Its hint shows `Current Line: X of N (column Y)`. Invalid input or a line past the end keeps the prompt open with an explanation instead of clamping. After a rejected Return the hint uses the foreground color until the next edit.

Markdown and plain text always wrap. `View > Wrap Lines in Code` changes wrapping in open code editors. OpenIt detects tabs and indentation width from the first 500 lines on load. Makefiles and Go use hard tabs with an eight-column tab stop.

Zoom In (Cmd/Ctrl+= or Cmd/Ctrl+Plus) and Zoom Out (Cmd/Ctrl+Minus) scale editor and preview text together across windows. Fit (Cmd/Ctrl+0) and Actual Size (Cmd/Ctrl+1) both reset text to 100%. A non-default percentage appears in the status bar.

### Diagnostics

Schema results are pushed through the public `DiagnosticSet` on `EditorState` as Error for JSON syntax, unknown properties, and type mismatches. Schema download failure is not a diagnostic. Edits reset the set, so OpenIt reissues diagnostics for the matching revision after validation completes.

`Edit > Next Problem` (F8) and `Previous Problem` (Shift+F8) move the caret through diagnostics in source order, wrap at either end, and show the message. An empty set gives `No problems found.`

## PDF and images

### PDF

#### Engine

- Rendering: `hayro`, a pure-Rust PDF interpreter and rasterizer (CPU only, `#![forbid(unsafe_code)]`), with its `embed-fonts` feature so the fourteen standard fonts render without system lookups. No PDFium, no native library, nothing bundled per platform: the same build renders on macOS, Windows, and Linux.
- Text: `pdf-inspector`, a pure-Rust extractor (default feature set, no OCR) that reports every text run with its box, font, size, style flags, and page, and converts documents to Markdown. Its text items are the text layer for search, selection, and copy; the same crate produces the Markdown conversion below.
- Both crates read the same bytes independently. A `Pdf` handle is `Send + Sync`; the document library exposes plain synchronous functions and the application chooses the executor, as for every other kind.
- Coverage: hayro renders the common feature set and skips knockout groups, some blend and isolation cases, and non-embedded CID fonts; a page with such content renders with those elements wrong or missing, never blank. Text without a `ToUnicode` map (some Type 3 and symbolic fonts) has no text layer on that run; the page still renders.

#### Opening

- `.pdf` opens in the PDF reader. A missing `%PDF-` header produces a file error. A PDF over 256 MiB goes to the [system handoff](system-handoff.md).
- Password-protected documents prompt in the window. The password stays in memory for that window only. A wrong password prompts again. Cancel leaves the pages locked with an Enter Password button to reopen the prompt.
- Page count and every page's size come from the document structure before any page renders, so the layout is stable from the first frame.
- While opening, the reader shows the file name and progress in place of the pages.

#### Viewing

- Pages scroll continuously with a 16 px gap. A first open fits the width. Reopening restores the page, fractional vertical position on that page, and zoom, including fit to width.
- Zoom In and Zoom Out use the same keys as text. Cmd/Ctrl+wheel and pinch keep the point under the pointer fixed on both axes. Zoom steps stop at 100% when crossing it. Cmd/Ctrl+0 fits the width; Cmd/Ctrl+1 selects 100% (one PDF point per logical pixel). The percentage menu offers Fit Width, 100%, and 200%.
- Wheel and trackpad scroll on both axes. Left/Right or Shift+wheel pan wide pages. Up/Down move 48 px. Space or Page Down advances a screen with 48 px overlap; Shift+Space or Page Up goes back. Home and End reach the document edges. The same start and end shortcuts as in Markdown preview apply.
- `Edit > Go to Page...` (Cmd/Ctrl+Alt+G) or the page readout opens a prompt prefilled with the current page and a `Page X of N` hint. Invalid input keeps it open with `Type a page between 1 and N` in the danger color.
- Rendering runs off the UI thread at the device scale factor times the zoom. Visible pages render first, then one page above and below. A page not yet rendered at the current scale shows its previous bitmap scaled while the new one is produced, or the page background when there is none. The bitmap cache is bounded to the visible pages plus prefetch and at most 256 MiB per window; older entries are evicted first. The longest rendered edge is capped at 4096 px, the same texture cap images use; beyond that the page is rendered at the cap and scaled up on screen.
- A stale scale or a replaced document invalidates a render result. Zoom does not cancel opening, indexing, searching, or conversion.
- The status bar shows `Page X of N` on the left (click for go-to-page) and the zoom percentage on the right; the file type shows `PDF`. Pages are painted on the theme background with a page shadow from the theme palette; the paper itself is the PDF's own white.
- Horizontal and vertical scrollbars show the position and support dragging. Their gutters never start a text selection.
- `Edit > Go to Heading...` (Cmd/Ctrl+Shift+O) opens a transient list from the PDF outline, like Go to File. The current section is selected. Choosing a heading jumps to its destination. A PDF without an outline shows `This PDF has no outline`. There are no thumbnails, sidebar, or outline panel.
- Links show a hand cursor and a destination tooltip. HTTP and HTTPS links open in the browser. Internal links, including contents entries, follow direct or named destinations in the PDF. Other link actions are ignored.

#### Text layer, search, selection

- The text layer is built in the background after opening. The status bar shows indexing progress. Find distinguishes `Indexing...`, `Searching...`, `This PDF has no text`, `Could not read PDF text`, and `No matches`.
- Boxes map to the rendered page through the page's visible box (`CropBox` intersected with `MediaBox`) and rotation, so highlights and selection sit on the glyphs they name.
- `Edit > Find...` (Cmd/Ctrl+F) searches as the query changes. Matching ignores case, folds ligatures and diacritics, collapses whitespace runs, and joins words split by a line-end hyphen, so `configuration` matches `configu-` + `ration`. The first result is on or after the current page, wrapping if necessary. Reloading refreshes results without jumping. Highlights use the theme's warning color at 0.22 opacity, the current one at 0.55.
- The bar shows `X of N`. A scrollable, virtualized list below it follows the current match and displays up to eight 28 px rows. Each row shows the page and a snippet centered on that occurrence, preserving case and emphasizing the match. Clicking a row or stepping with the shared Find shortcuts reveals it below the panel, even on the first line of page one. Escape from the pages or bar clears Find and keeps the scroll position.
- Selection: text shows an I-beam. Dragging selects in reading order across pages and scrolls past the viewport edge until release. Shift+click extends; double-click selects a word. `Edit > Select All` (Cmd/Ctrl+A) selects all available text. `Edit > Copy` (Cmd/Ctrl+C) copies the selection with a line break per line and a blank line at page boundaries. Selection uses the editor's selection color.
- Search and selection operate on the text layer only. Scanned pages stay viewable and have no text; OCR is out of scope.

#### PDF to Markdown

One PDF window holds three views of the same document: the pages, the generated Markdown as a preview, and that Markdown in the editor. Two title bar icons move between them:

- **PDF** returns to the pages, with the tooltip "PDF Pages".
- **Markdown** generates the Markdown the first time it is used ("Convert to Markdown"), then moves between preview and editor: a pencil ("Edit") while previewing, an eye ("Preview") while editing, and `book-open-text` ("Show the Markdown") from the pages once Markdown exists. `File > Convert to Markdown` (Cmd/Ctrl+Shift+M) does the same thing as the icon; `View > PDF Pages` (Cmd/Ctrl+Shift+P) returns to the pages; Cmd/Ctrl+Shift+E toggles preview and editor once the Markdown exists.

The Markdown icon is disabled until the document has loaded and shows a working state while a generation runs; a second click cancels.

#### Generating

- Generation runs off the UI thread through `pdf-inspector` with headings, lists, code blocks, bold, italic, links, tables, header and footer stripping, hyphenation repair, and page-number removal enabled. The status bar shows conversion progress by page. Cancellation drops the result.
- Conversion writes `paper.md` beside `paper.pdf`. If `paper.md` exists, the prompt offers Open paper.md, Convert Again, or Cancel. Open uses the existing file. Convert Again chooses a free numbered name such as `paper-2.md`, preserving both the previous file and its figure folder.
- Figures: every image placeholder the converter emits is replaced by a rendered crop of that region of the page (through hayro at twice the page's point size, capped at 2048 px on the longest edge, with 4 pt of slack so labels beside the artwork come along), so raster and vector figures both come through. The crops are written to a sibling folder named after the file (`paper-images/p003-01.png`: page, figure index) and linked relatively. When the output stem changes, only this conversion's own `![Figure](...)` links are retargeted; ordinary links and other image links stay unchanged.
- If the folder is not writable, OpenIt tries a temporary folder for the file and its figures. The Markdown status bar in Preview or Edit reports the saved name and any pages skipped for lack of text. Temporary output also offers Show File.

#### The Markdown views

- The generated file is an ordinary document from that moment on: the preview and the editor are the same surfaces every Markdown document uses, with syntax highlighting, find and replace, undo, and the go-to-line prompt, and Cmd/Ctrl+S saves it. Autosave, draft recovery, and external-change detection apply to it exactly as they do to a Markdown window.
- The title, represented file, dirty marker, file-manager command, and status bar follow the active view. The PDF itself is never modified.
- Closing, quitting, or replacing the document checks for unsaved Markdown edits even when the pages are showing. Save, Discard, and Cancel work as in a standalone text window. A failed save stops the operation.
- After a crash the Markdown draft recovers in its own window. The PDF's reading position is separate from the draft.

#### Failures

Failures stay in the PDF window's status bar and open no view. A document the classifier calls scanned or image-only: `This PDF has no text to convert.` An encrypted document reuses the password entered for viewing; when the converter still cannot decrypt, the status bar says so. A file that cannot be written anywhere, including the temporary folder, names the cause.

#### Quality contract

Faithful for text-heavy documents (papers, manuals, reports). Tables are best-effort: ruled tables are reconstructed, unruled ones become aligned lines. Slides come through readable, not faithful. Scanned pages produce nothing; there is no OCR. `pdf-inspector` embeds the predefined CJK CMaps, so CJK text encoded through a predefined CMap converts with nothing bundled or configured.

### Images

#### Formats

- Raster, decoded by the `image` crate: PNG (including APNG), JPEG, GIF, WebP, BMP, ICO and CUR, TIFF, TGA, PNM. GIF, WebP, and APNG animations play. EXIF orientation is applied on decode.
- Vector: SVG rasterized by `resvg`, static subset only (no scripts, events, or animation). Fonts come from the system font database. `href` references resolve through the document resource resolver against the document's own directory; `data:` URLs embedded in the file are allowed; remote references render a placeholder for that element and the rest of the document still renders. OpenIt owns this path and never uses GPUI's SVG renderer, whose default resolver reads any local file.
- Other image types, including HEIC, HEIF, AVIF, JPEG XL, JPEG 2000, PSD, OpenEXR, camera RAW, and GPU texture containers, go to the [system handoff](system-handoff.md).

#### Viewing

- Images open fitted to the window. Cmd/Ctrl+wheel and pinch zoom around the pointer. Keyboard zoom uses the center and stops at 100% when crossing it. Cmd/Ctrl+0 fits; Cmd/Ctrl+1 selects 100%. The percentage menu offers Fit, 100%, and 200%.
- At 100%, one source pixel maps to one physical display pixel. Percentages use the original dimensions from the first display, not the decoded texture. SVG uses the document's nominal dimensions. Decoding runs off the UI thread under byte and pixel limits. The display texture is capped at 4096 px on its longest edge, so a larger source can fill its actual size without showing all its detail.
- The status bar shows `W x H · FORMAT · size`, the frame count for animations, and the zoom percentage. Dimensions and export size account for EXIF orientation and edits. While decoding, the viewer shows the file name and opening progress.
- The background button cycles Checkerboard, White, Black, and Theme. Transparent images and SVG default to Checkerboard; opaque images default to Theme. The checkerboard stays sharp at every zoom and paints only behind the image. `View > Image Background` checks the front window's choice and offers Next Background. The choice is per window and not persisted.
- A fitting image stays centered. Left/Right then browse the previous or next image in [Go to File order](nearby-files.md), without the picker limit or wrapping at either end. A larger image pans with the arrow keys or by dragging, stopping at its edges. The pointer changes from a grab hand to a closed hand while dragging.
- Space or the Play/Pause button toggles animation. Reduced motion starts animations paused. Copy (Cmd/Ctrl+C) encodes the displayed frame as PNG off the UI thread, including edits and transparency.

#### Editing

- `Tools` offers Rotate Left (Cmd/Ctrl+L), Rotate Right (Cmd/Ctrl+R), Flip Horizontal, and Flip Vertical. Rotations are quarter turns. The title bar also offers Rotate Left. There is no crop, resize in place, or annotation.
- Turns and flips are unsaved edits. Cmd/Ctrl+S saves. Only opt-in autosave writes after a pause. Close, quit, and same-window navigation offer Save, Discard, and Cancel. A canceled or failed save leaves the image and its draft open.
- Undo (Cmd/Ctrl+Z) and Redo (Cmd/Ctrl+Shift+Z) step through orientations. Returning to the saved orientation clears the dirty marker. Each save encodes from the original bytes, not the previous write, so JPEG losses do not accumulate. Saving the original orientation restores the original file byte for byte.
- The atomic save path supports still PNG and WebP, JPEG, BMP, plain single-page TIFF, TGA, and GIF including animation. JPEG, PNG, and still WebP retain the ICC profile and EXIF data with orientation reset. APNG, animated WebP, TIFFs that would lose pages or metadata, ICO, CUR, PNM, and SVG require Export. The status explains why and Save opens Export without closing the document.
- Clipboard images start untitled. Save suggests `Untitled.png`. A recognized output extension chooses the format, which subsequent saves and recovery retain. A successful save adds the path to Open Recent.
- Recovery drafts preserve the original bytes and the saved and edited orientations within the draft size limit. If the image exceeds the limit the status bar says so.
- A clean image reloads external changes and clears its turn history. An unsaved edit stays in the window. If the file changed on disk, Save refuses to overwrite it and directs the user to Export.

#### Export

`File > Export...` (Cmd/Ctrl+Shift+S in an image window) writes a copy without changing the open document. The 560 px panel fits the window. The output dimensions or validation message, Cancel, and Export stay in the header while the options scroll.

- Format: PNG, JPEG, lossless WebP, BMP, TIFF, or GIF. Only JPEG shows Quality (1 to 100, default 85).
- Size: Original, 50%, 1080p (fit inside 1920 x 1080 without enlarging), or Custom. Custom shows pixel dimensions. Invalid dimensions prevent export. SVG rasterizes at the requested size; raster images resample with Lanczos3.
- Background appears for a source with alpha. White and Black are available for every format, Transparent only where the output supports alpha.
- Advanced appears when there are applicable options. Custom sizing offers Fit inside with optional Lock aspect, or Exact size. Keep the color profile is available when the source has an ICC profile and the encoder supports it.
- Tab and Shift+Tab move through the controls. Enter or Export opens the native save panel; canceling that panel preserves the choices. A recognized extension chooses its encoder. Otherwise the selected format's extension is appended. Export refuses to replace the open image.
- Encoding runs off the UI thread. The dialog shows progress and failures; success reports `Exported <name>`. Escape or Cancel dismisses the dialog and returns focus to the image. Confirmations fade; errors and instructions stay visible until the next action.

### Failure behavior

An unreadable header or a failed open names the file and cause in the requesting window or an empty one. A later decode or render failure stays in the viewer. A failed background job never replaces the current document with stale content.

## Configuration validation

JSON, JSONC, and JSON5 documents complete from a JSON Schema and show quiet schema errors. Details in [Schema validation](schema-validation.md).

- Coverage: `.json` (strict JSON), `.jsonc` and `.json5` (comments and trailing commas). Other formats are editable without schema validation.
- Parser: `jsonc-parser` supplies source ranges so diagnostics point into the original text. Validation never rewrites or reformats the document.
- Validator: `jsonschema` with default retrieval features disabled. All `$ref` resolution goes through the resource resolver with a depth cap of 8.
- Schema selection precedence: manual selection (local file or URL), then the document's `$schema`, then an unambiguous filename match from a bundled SchemaStore-derived catalog index. Ambiguous matches open the picker. Manual selection persists on the draft and in settings keyed by canonical path.
- Catalog: index only in the binary. Schema bodies come from cache, then the resolver.
- Scheduling: validation runs once on open, then 1 s after the last edit. Stale revisions are dropped. Compiled validators are reused until the schema identity changes.
- Completions: properties at the cursor, including nested object properties, and `enum` values from the loaded schema. No snippets. With no schema loaded, this provider contributes nothing.
- Feedback: `DiagnosticSet` Error for JSON syntax, unknown properties, and type mismatches. Next Problem and Previous Problem step through them. The status button shows the schema name or `No schema`, muted like the language, without a count or error color. It opens `Select a schema...` with a check beside the current choice.
- Download failure after allow: one log line. Not a diagnostic, not a status color, not a bar. Unknown domain still uses the permission bar.
- All results are advisory. Save stays available.

## Theme

One theme is in effect for the whole application: one theme for every window, applied from the OS appearance the application reports. It supplies every color: window chrome, editor, syntax highlighting, Markdown preview, status bar, prompts, and the permission bar. Two application-wide families persist across color-theme switches: UI Font for chrome and Code Font for monospace. Themes are Zed-format theme families: one JSON file holding one or more themes, each marked `dark` or `light`.

### Sources

- Bundled families ship with the application: One (One Dark, One Light), Ayu, Gruvbox, Warm Burnout. Ids are the lowercased theme name with spaces as hyphens (`one-dark`).
- User families are read from `<config_dir>/openit/themes/*.json` at startup, when the theme settings change, and when the settings file changes on disk. The rescan runs once for the application, not once per window. A bundled id wins over a user file with the same id. A file over 1 MiB or that fails to parse is skipped with a logged warning.

### Selection

- `mode = "system"` (default) follows the window appearance from the OS: dark appearances apply the `dark` theme id, light appearances the `light` id. The switch is live, without restart.
- `mode = "light"` or `"dark"` pins that kind regardless of the OS.
- Defaults: `light = "warm-burnout-light"`, `dark = "warm-burnout-dark"`. An unknown id falls back to the default of its kind; if no catalog theme resolves, a built-in palette and configuration of that kind still populate `ActivePalette`. The settings file is left as written.
- The OS accent color is not used. GPUI exposes no accent API, and a theme needs a whole palette to keep contrast, so one foreign color would not compose with it.
- Bundled and user themes use the same contrast correction. Links, muted text, warnings, errors, and button labels target at least 4.5:1 against their backgrounds. Focus rings and the 2 px file-drop ring target 3:1. A selected picker row is distinct from hover. Editor selection uses a translucent fill; search matches inherit a desaturated version of it.

### Menu

View > Appearance holds System, Light, Dark (radio). Choosing one writes `mode` to the settings file.

`View > Color Theme...` or Cmd/Ctrl+K Cmd/Ctrl+T opens `Select a color theme...`. Light Themes and Dark Themes are grouped by appearance, with the current choice checked. Typing, arrow keys, and hover preview a theme. Enter sets the corresponding `light` or `dark` id. In System mode the footer explains that picking the opposite appearance stops following the system. Escape closes even with a query typed and restores the configured theme. Switching to a font picker also ends the theme preview.

`View > Font > UI Font...` (Cmd/Ctrl+K Cmd/Ctrl+U) and `Code Font...` (Cmd/Ctrl+K Cmd/Ctrl+C) list installed fonts. Typing, arrow keys, and hover preview a family. Enter saves it; Escape restores the saved pair. System Default clears just that slot. An unavailable configured family stays checked and preselected. Details in [Font selector](font-selector.md).

## Resource permissions

One resolver in the document library decides every document resource: local paths, remote images, and schema references.

### Local resources

- A document may load files relative to its own location and absolute paths on the same machine. Symbolic links resolve before the check.
- Untitled documents have no local base; relative references are denied.

### Remote resources

- Only `https://` and `http://`. Other schemes, embedded credentials, and `data:` are denied.
- Redirects that leave the permitted domain family are denied.

### Domain families

- Matching uses the registrable domain from the Public Suffix List (`psl`), updated with the application. An allowlist entry covers its registrable domain and every subdomain.
- Starter entries include `github.com`, `githubusercontent.com`, and `schemastore.org` as separate entries; any of them can be removed in settings.
- The application-wide "always allow" setting bypasses the allowlist until disabled.

### Decision order

Local file, then cache, then allowlist. Otherwise the nonblocking bar offers Not now (set aside pending families for this document), Allow (save the named domain family, including its subdomains), or Always allow... (ask for confirmation). Allow everywhere sets `allow_remote`; Cancel or Escape goes back without granting access. The confirmation and notice explain how to turn it off in `OpenIt > Settings...`. The question truncates before the buttons, which remain keyboard accessible. Denied resources are never fetched or cached. Multiple resources from one family share a prompt.

### Markdown images

Every Markdown image goes through `DocumentImageCache`, including images in HTML and embedded `data:` URLs. The cache resolves the original URL against the document base and authorizes it before any fetch. Blocked or broken images show alt text and a reason. Reload retries failed images. Markdown source is never rewritten.

Image-only HTML blocks with `align="center"` center their images and linked badges, including Markdown images inside centered divs. The renderer respects image dimensions, alt names, and the same loading policy. Mixed text and image blocks stay with GPUI Kit so selection and Find still work.

### SVG

SVG images in documents rasterize through the same `resvg` path as standalone SVG documents, at their intrinsic size, so they lay out like a raster of that size. A local SVG may reference files in its own directory only. A remote or cached SVG may reference no local file. `data:` URLs are allowed, remote references are never fetched, and an SVG that fails to parse shows the failure placeholder.

### Schemas

`$ref` follows the same resolver with a depth cap of 8. Fetch failure after allow is a log line only: not a diagnostic, not a status color, not a bar. Unknown domain still uses the permission bar.

## Windows, opening, and the shell

### Open requests

Finder or Explorer, `openit <path>...`, drops, Open..., Open Recent, New from Clipboard, local Markdown links, and recovery share open routing. A path already open focuses its window. The first document fills an empty window if one exists; other documents open in their own windows. A file with no reader goes to the [system handoff](system-handoff.md). Failed opens name the file and cause in the requesting window or an empty one, including missing paths, folders, and errors from the file panel or clipboard decoder.

`File > Open Recent` lists up to 15 paths, most recent first, with Clear Menu. Successful opens, replacements, recovery, and saves to a new path update the list. Opening a missing recent file warns and removes it. OpenIt also reports recent files to the macOS Dock and the Windows jump list.

Clipboard text from Cmd/Ctrl+N or a paste into the empty window is detected as JSON when it is a valid object or array, otherwise as Markdown when its syntax score reaches two: a fence or table rule counts two; a heading, two or more list items, a quote, a link, and bold each count one. Everything else opens as plain text. The detected type uses the same opening mode as a file, and the language picker permits an override.

Document windows remember their size and fit within the display's visible bounds. They cascade 28 px right and down, wrapping near the top left when the next step would run off the display. Concurrent opens reserve distinct positions. Window titles and recent-file entries add distinguishing folders for matching file names.

### Command line

The app binary is the `openit` command: it hands requests to the running instance over a per-user local socket and starts one when none is running. A failed handoff starts a new instance rather than dropping the request. The command returns as soon as the request is handed over, the way `open` does on macOS: a new instance starts detached under the product name, with no terminal attached. Details in [Open requests](open-requests.md).

### Empty window

An empty window shows the app mark, Select a file, and `Drop a file here, or paste text, an image or a file.` A drop, Cmd/Ctrl+V, or Cmd/Ctrl+N fills it. An unusable clipboard briefly shows `Nothing to open on the clipboard`. Cmd/Ctrl+P opens Go to File at the home folder. Details in [Open requests](open-requests.md).

### Nearby files

The title bar file name and Cmd/Ctrl+P open `Go to a file...` in the document's directory. Choose `../` to move up. The picker counts hidden unsupported files and reports when it limits results to 100 matches, keeping the current file if it matches. A pick replaces the document in the same window after resolving unsaved changes. Details in [Nearby files](nearby-files.md).

### Git changes

A tracked text file that differs from `HEAD` shows a changes toggle. It, `View > Show Changes`, and Cmd/Ctrl+Shift+D switch between the previous mode and a read-only diff of the saved file. A dirty document says `Unsaved edits are not included`. Previous Change (Cmd/Ctrl+Shift+G) and Next Change (Cmd/Ctrl+G) appear beside the toggle while the diff is open.

`View > Diff Layout` offers Automatic (side by side at 1100 px or wider, inline below, switching on resize), Side by Side, and Inline. The choice applies to all open windows. Nearby files marks changes once git answers for the listed directory. Details in [Git diff](git-diff.md).

### Chrome

One application-drawn title row holds the file name, dirty marker, and content actions: changes and stepping for text, the Markdown mode toggle, Rotate Left and the background cycle for images, or the PDF and Markdown views. The file name is a keyboard-focusable Go to File button with a full-path tooltip. Long names truncate before the chevron and action buttons. The window reports its represented file and edited state to the system.

The flat title bar uses the theme's title color. Bare icons pick up a faint rounded fill on hover and a deeper fill on press. Clicks stop at the button rather than zooming the window on a double-click. Buttons have accessible names and tooltips with platform shortcuts. Tab and Shift+Tab move through controls and single-line fields; the editor keeps its indentation bindings. There is no second toolbar row.

Text status buttons show line and column in Edit, the schema for JSON-family documents, and the language. `Select a language...` lists compiled-in grammars except injection-only `markdown_inline` and `jsdoc`, with the current language checked and in view. A choice changes highlighting for the session and controls Markdown preview availability. Escape dismisses a picker even with a query typed. Image and PDF status bars show the metadata and zoom controls described above.

The editor reserves space for its translucent status strip so the caret and revealed matches stay clear. In other views the bar occupies its own opaque row. Preview and the diff hide it by default. `View > Always Show Status Bar` pins it. A non-default text scale, notice, image problem, source warning, save error, or unsaved edits excluded from the diff bring it back. Notices can offer Show File and Dismiss. Settings errors appear separately in every window.

Floating picker and shared dialog borders mix the theme border 30% toward the foreground in dark themes, keeping their edges visible without changing light-theme borders.

macOS uses the native menu bar. Windows and Linux expose the same menu model through Menu in the title row or F10. Arrow keys navigate, Enter chooses, and Escape dismisses. Checks, shortcuts, and unavailable commands reflect the active window. Cmd/Ctrl means Cmd on macOS and Ctrl elsewhere.

- **OpenIt:** About OpenIt, Check for Updates..., Settings... (Cmd/Ctrl+,), then on macOS Install Command Line Tools..., Services, Hide OpenIt (Cmd+H), Hide Others (Cmd+Option+H), and Show All. Quit OpenIt (Cmd/Ctrl+Q) is on every platform. About shows the version and license offline; opening the project link is optional.
- **File:** New from Clipboard (Cmd/Ctrl+N), Open... (Cmd/Ctrl+O), Open Recent (including Clear Menu), Go to File... (Cmd/Ctrl+P), Close Window (Cmd/Ctrl+W), Save (Cmd/Ctrl+S), Save As... (Cmd/Ctrl+Shift+S for text), Autosave, Export... (Cmd/Ctrl+Shift+S for images), Convert to Markdown (Cmd/Ctrl+Shift+M), and Reveal in Finder on macOS or Show in Folder elsewhere.
- **Edit:** Undo, Redo, Cut, Copy, Paste, Select All, Find..., Find and Replace..., Select Next Occurrence, Go to Heading..., Go to Line..., Go to Page..., Next Problem, and Previous Problem.
- **View:** Toggle Preview / Edit, Show Changes, Diff Layout (Automatic, Side by Side, Inline), Always Show Status Bar, Markdown Preview Width (Readable, Wide, Full Width), Wrap Lines in Code, Zoom In, Zoom Out, Fit, Actual Size, PDF Pages, Image Background (Theme, White, Black, Checkerboard, Next Background), Pause or Play Animation, Appearance (System, Light, Dark), Color Theme..., and Font (UI Font..., Code Font...). macOS adds Enter Full Screen.
- **Tools:** Rotate Left, Rotate Right, Flip Horizontal, and Flip Vertical.
- **Window:** Minimize (Cmd+M on macOS), Zoom, and on Windows and Linux Full Screen (F11).
- **Help:** OpenIt Help opens the project README. Report an Issue opens the project's issue form.

### Settings

`OpenIt > Settings...` (Cmd+, on macOS, Ctrl+, elsewhere) opens `<config_dir>/openit/settings.toml`. If missing, OpenIt creates it with the editable settings and their active values. Changes apply without restarting. The loader accepts up to 1 MiB.

- `autosave`, `auto_check_updates`, `always_show_status_bar`, `wrap_code`, and `allow_remote` default to `false`. `allowed_domains` starts with `github.com`, `githubusercontent.com`, and `schemastore.org`.
- `text_scale` is a percentage, default `100`, clamped for display to 50 through 300. `wrap_code` affects code only.
- `markdown_preview_width` (`readable`, `wide`, `full_width`; default `readable`) applies to open previews. `markdown_mode` (`preview`, `edit`; default `preview`) controls newly opened and restored Markdown documents only. Opening other text does not change it.
- `diff_layout` is `auto` (default), `side_by_side`, or `inline`. `[schemas]` stores manual picks by canonical path.
- `[theme]` stores `mode` (`system`, `light`, `dark`) and the `light` and `dark` theme ids. `[font]` stores `ui` and `code`; blank or absent values select toolkit defaults.

If `settings.toml` does not parse, OpenIt leaves it untouched and shows the error location and a warning that settings changes are not saved. In-app changes still apply in memory. When the file is repaired, OpenIt merges pending choices with the repaired settings and resumes saving.

`<data_local_dir>/openit/state.toml` separately remembers the window size, 15 recent files, and the last reading position and zoom for up to 200 PDFs. Recovery drafts are separate from both files.

### Updates

Packaged builds check GitHub Releases through cargo-packager-updater. The manifest is `https://github.com/felipefdl/openit/releases/latest/download/latest.json`. Bundles are minisign-verified with the packager public key. Debug builds never check on their own.

`OpenIt > Check for Updates...` opens Updates in the current window and checks immediately. It shows the running version, availability, progress, and Automatically check for updates. An up-to-date result offers Close, not Install Update. Install Update resolves unsaved work before downloading, verifies the package, and checks again for edits made during the download. Cancellation or a failed save prevents installation. The installer runs only after the quit and cleanup checks succeed.

`auto_check_updates` is the opt-in. When it is on, a packaged app checks once a few seconds after launch. An available update opens the same modal. Up to date and failed automatic checks stay silent aside from a log line. Checking never runs until the user asks or opts in.

Publish writes `latest.json` onto the GitHub release. Platform keys are `macos-aarch64`, `macos-x86_64`, `linux-x86_64`, and `windows-x86_64`. Each entry has `signature`, `url`, and `format` (`app` / `appimage` / `nsis`). dmg and deb signatures are release assets only.

### Quick Look

The extension links the document library only, renders Markdown to a static presentation, and reads relative local images only within the sandbox's granted scope. It never writes drafts or prompts for network access.

## Errors

Every failure surfaces in the window it belongs to: unreadable file, decode failure, blocked resource, failed save. The message names the file and the cause and offers the next action (retry, save as, allow domain). No pane is ever left blank. A file with no reader in OpenIt never reaches a window; it goes to the system's default application ([System handoff](system-handoff.md)). Background failures are logged and affect the view only when they belong to the current revision.

## Performance

Budgets are measured on each platform and recorded in a dedicated spec once a baseline exists. The workload set is fixed here:

- Cold open to first paint: 100 KB Markdown, 5 MB PDF.
- Mode toggle latency on the 100 KB Markdown document.
- Scroll frame time on a 500-page PDF and a 24-megapixel JPEG; zoom and pan latency on the same JPEG and on a 2 MB SVG.
- Memory after opening ten windows.

Thresholds come from the first measured baseline, not from assumptions about Rust or GPUI.

## Testing

- Document library: unit tests for save and recovery semantics, external-change conflicts, format detection, schema precedence, resolver domain-family and path rules, JSONC diagnostic positions, PDF page geometry and text-box mapping, search normalization, and Markdown figure substitution.
- Desktop application: a small integration harness for mode switching (position and editor state retained), open-request routing, the permission bar flow, the PDF reader (page layout, go-to-page, find stepping, selection copy, conversion in the same window), and update checks. No screenshot tests.

## Prototype gates

[Blocked features](../blocked-features.md) tracks upstream limitations and feasibility checks, including Markdown layout, editor search colors, PDF rendering gaps, image decoders, and Quick Look.

## Dependencies and licensing

OpenIt is Apache-2.0. GPUI Kit, gpui-component, gpui-base, and GPUI are Apache-2.0. `image` is MIT OR Apache-2.0. `resvg`, `usvg`, `tiny-skia`, and `fontdb` are MIT OR Apache-2.0. `jsonschema` and `jsonc-parser` are MIT. `psl` is MIT OR Apache-2.0. `hayro` and its crates are MIT OR Apache-2.0 (its embedded standard-font substitutes and CMaps carry their own permissive notices inside the crate). `pdf-inspector` is MIT and `lopdf` is MIT. `cargo-packager-updater` is Apache-2.0 OR MIT. Directly copied Apache-2.0 code carries its notice. Other products' names, logos, and bundled icon assets are excluded.

## References

- gpui-component `EditorState`: https://docs.rs/gpui-component/1.2.0/gpui_component/input/type.EditorState.html
- gpui-component `TextViewState`: https://docs.rs/gpui-component/1.2.0/gpui_component/text/struct.TextViewState.html
- hayro: https://docs.rs/hayro/latest/hayro/
- hayro-syntax `Page`: https://docs.rs/hayro-syntax/latest/hayro_syntax/page/struct.Page.html
- pdf-inspector Rust API: https://github.com/firecrawl/pdf-inspector/blob/main/docs/rust-api.md
- jsonschema: https://docs.rs/jsonschema/latest/jsonschema/
- jsonc-parser: https://docs.rs/jsonc-parser/latest/jsonc_parser/
- Public Suffix List: https://publicsuffix.org/learn/
- SchemaStore catalog: https://www.schemastore.org/
- resvg: https://docs.rs/resvg/0.48.1/resvg/
- image codecs: https://docs.rs/image/0.25.10/image/codecs/index.html

## History

- 2026-09-08: Draft written from the approved design discussion. Approved the same day; toolchain and quality bar recorded from the That's Home project with MSRV 1.98.1.
- 2026-09-08: Foundation implemented: workspace, quality gate, document kinds, loading, atomic save, one window per path, Markdown preview with lazy editor, explicit save.
- 2026-09-08: Persistence implemented: session identity, recovery drafts with restore on launch, close confirmation and quit flush, external-change detection with overwrite confirmation, opt-in autosave from settings.toml.
- 2026-09-08: Cross-mode reading position deferred to an upstream gpui-kit release; no fork or vendored copy.
- 2026-09-08: Resource permissions implemented: resolver and domain families in core, remote-access settings, per-document image cache with a permission bar, family-checked redirects, on-disk resource cache, SVG placeholder.
- 2026-09-08: Theme section added: bundled Zed-format families, system light/dark follow, no OS accent.
- 2026-09-08: Theme implemented: bundled and user Zed-format families, system light/dark follow per window, View > Appearance, settings hot reload.
- 2026-09-08: Status bar hidden in Markdown preview, with `View > Always Show Status Bar` to pin it and warnings or errors overriding both; the language pick now drives preview availability and rebuilds the editor so highlighting returns at once.
- 2026-09-08: Chrome tune-in: application-drawn title bar, native File/Edit/View menus with Open and New from Clipboard, theme picker, Warm Burnout defaults, status bar pickers (language, go-to-line), centered Markdown preview column with theme-driven styling and measured tables, preview text selection, quit no longer refused by a vanished window, application activated on launch.
- 2026-09-09: Approved gpui-kit 0.6.1's built-in multicursor editing, automatic bracket and quote closing, and smart indentation. Language changes retain editor state through the upstream highlighter refresh API.
- 2026-09-09: Recorded next-occurrence selection (Cmd/Ctrl+D) as blocked on upstream gpui-kit, alongside cross-mode reading position. Built-in cursor addition and rectangular selection remain supported.
- 2026-09-09: Added persistent Readable, Wide, and Full Width Markdown preview presets and remembered the last explicit Preview/Edit choice for subsequent Markdown windows and launches.
- 2026-09-09: Images section rewritten from the approved design: `image` raster set plus `resvg` SVG, everything else not supported; viewing with zoom, pan, backgrounds; rotate and flip with in-place save; export dialog with format, size, background, and advanced sizing and metadata options. The former "no permanent resolution cap" line replaced by the stated 4096 px display cap.
- 2026-09-09: Images implemented: the `image` raster set plus `resvg` SVG, a viewer with fit, zoom, pan, actual size and white/black/checkerboard backgrounds, rotate and flip with in-place save, clipboard images and copied files, drafts that keep an unsaved rotation, and an export dialog for format, size, background, and metadata.
- 2026-09-09: System handoff specified and implemented: a file the readers refuse goes to the operating system's default application, guarded against a shell that hands it straight back, and a handoff that leaves nothing on screen exits the process. Details in [System handoff](system-handoff.md).
- 2026-09-09: PDF section rewritten from the approved design: `hayro` renders, `pdf-inspector` supplies the text layer and the Markdown conversion; no PDFium and nothing bundled per platform. Continuous reader with fit-to-width, zoom, go-to-page; incremental normalized search with a results list; cross-page selection and copy; one-click PDF to Markdown with rendered figures. Thumbnails dropped.
- 2026-09-09: PDF to Markdown reshaped: one window holds the pages, the generated Markdown preview, and its editor, reached by two title bar icons. Generation writes the file and its figures beside the PDF at once (temporary folder when that fails), so the result is an ordinary document with the usual save, autosave, and recovery instead of an unsaved window.
- 2026-09-09: PDF implemented: hayro reader with fit-to-width, zoom, go-to-page, and a password prompt; pdf-inspector text layer with folded incremental search, a results list, cross-page selection and copy; Markdown generated into the document's own folder and shown in the same window as a preview or in the editor, reached by two title bar icons. Local images in the Markdown preview are blocked upstream (see Blocked features).
- 2026-09-11: Nearby files: a transient picker over the open document's directory replaces the document in the same window; the title bar file name, Cmd/Ctrl+P, and File > Go to File... open it. Details in [Nearby files](nearby-files.md).
- 2026-09-11: Open requests: the app binary is the `openit` command, one running instance owns every request, and an empty launch shows a window. Details in [Open requests](open-requests.md).
- 2026-09-11: Configuration validation points at [Schema validation](schema-validation.md): quiet status name, schema completions, and fetch failure as a log line only.
- 2026-09-12: Closing the last window quits on Linux and Windows through the existing quit path, unless an open is still in flight. macOS stays resident with no windows so Dock reopen can show an empty one.
- 2026-09-12: Font selector: UI Font and Code Font persist across color-theme switches; View > Font, Cmd/Ctrl+K Cmd/Ctrl+U, and Cmd/Ctrl+K Cmd/Ctrl+C open the pickers. Details in [Font selector](font-selector.md).
- 2026-09-14: Updates: `OpenIt > Check for Updates...` opens a modal that checks GitHub Releases; `auto_check_updates` is opt-in and does not run on launch until enabled. Publish writes `latest.json`.
- 2026-09-15: PDF Cmd/Ctrl+G advances to the next match (Shift for previous); Go to Page moves to Cmd/Ctrl+Alt+G. Cmd/Ctrl+V in an empty window opens the clipboard the same way as New from Clipboard.
- 2026-10-04: gpui-kit 0.7.0, hayro 0.8, and current dependencies. Find in the Markdown preview (folded, highlighted, revealed) and Edit > Find reaching the editor's search; permission bar adds Not now and confirms Always allow; PDF and image windows say `Opening <name>…` until content lands; Ctrl+Q quits; tooltips draw shortcuts the platform's way. Markdown heading colors and predefined CJK CMaps are no longer blocked upstream. Fixed: a settings change (a mode toggle, theme, or width) while a Markdown image was loading or waiting for permission aborted the app; the image cache now notifies the view that owns it instead of asking the window mid-event.
- 2026-10-22: gpui-kit 0.8.0 (gpui-pre 0.3.9), jsonschema 0.60, and current dependencies. Edit > Select Next Occurrence (Cmd/Ctrl+D) and Ctrl+Space schema completions are no longer blocked upstream. resvg stays at 0.46 and ropey at 2.0.0-beta.1 because gpui still pins both.
- 2026-10-22: UI/UX pass covers editor and preview find, keyboard reading, saved-state tracking, picker selection and dismissal, schema diagnostics and completions, image viewing and export, PDF prompts and conversion, permission controls, clipboard detection, window cascade, and shell dialogs.
- 2026-10-28: One find bar everywhere: the editor drops gpui-kit's search panel for the same centered card as the preview and PDFs, with a case toggle and a replace row driven through gpui-kit's custom-search API. Local schemas in folders with spaces validate.
- 2026-10-28: gpui-kit 0.8.1 (gpui-pre 0.3.10), jsonschema 0.60.2, uuid 1.29, interprocess 2.4.7, notify 8.2.1, and current dependencies; the duplicate wgpu 29, naga 29, taffy, and cocoa copies leave the tree. Scroll handling follows gpui's rename to `ScrollEvent`/`on_scroll`. resvg stays at 0.46 and ropey at 2.0.0-beta.1 because gpui still pins both.
- 2026-10-28: Git changes: a text document that differs from `HEAD` shows a changes toggle (also View > Show Changes and Cmd/Ctrl+Shift+D) that covers the body with gpui-kit's read-only diff, side by side on windows at least 1100 px wide and one column below, and the nearby-files picker marks changed files. Git runs as the `git` binary off the UI thread; no git, no repository, or a failure means no toggle and no markers. Details in [Git diff](git-diff.md).
- 2026-10-28: View > Diff Layout: Automatic, Side by Side, or Inline, persisted as `diff_layout`.
- 2026-11-01: SVG images in Markdown documents render through OpenIt's bounded `resvg` path instead of a placeholder: a local SVG reads only its own directory, a remote one reads no local file.
- 2026-12-12: MSRV 1.100. gpui-kit 0.13.0 (gpui-pre 0.3.16), resvg 0.49, hayro 0.10, jsonschema 0.66, notify 9, toml 1.2, and current dependencies; the duplicate resvg 0.45 and notify 8 copies leave the tree, and the lockfile clears the heapless, serde_json, and url advisories and the yanked serde, async-executor, and pin-project-lite releases. Windows open asynchronously (gpui's `open_window` returns a task). `.svgz` decoding sits behind resvg's `svgz` feature. resvg stays at 0.49 and ropey at 2.0.0-beta.1 because gpui still pins both.
- 2027-01-01: Text Save As, conflict choices, reading position across Markdown modes and reloads, heading and problem navigation, interactive Markdown, Find and diff stepping, text scale, and code wrapping.
- 2027-01-01: PDF reading position, scrolling, links, search results, outline navigation, and conversion choices. Image edits use explicit save with opt-in autosave, recovery, and format-aware export.
- 2027-01-01: Shared menus on all platforms, recent files, opening errors, window state, settings repair, theme contrast, keyboard controls, and update installation checks.
- 2027-01-01: Updated to Rust 1.101, GPUI Kit 1.2.0 on official GPUI 0.3.0, jsonschema 0.68, and jsonc-parser 0.35. `reqwest` 0.12 replaces the GPUI client crate. The lockfile clears the zbus and zvariant advisories.
