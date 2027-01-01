<br/>
<p align="center">
  <img src="assets/brand/openit-mark.png" width="200px" alt="OpenIt"></img>
</p>

# OpenIt

A half-bounce app: the window is up before the Dock icon finishes its first bounce. Open a file, change one line, save, close.

You want to flip a value in a config file or read a README. The choices are a Preview that cannot edit, or an IDE that loads a workspace, a file tree, and an extensions marketplace before it shows you the file. OpenIt is the native app for the in-between: a viewer first, an editor one keystroke away, and no wait either way.

One file per window. No project, no sidebar, no language server booting in the background.

![A Markdown README open in preview, with headings, a code block, and a table](assets/screenshots/markdown-preview.png)

## Fast where it counts

Cold start opens straight to the document. Scrolling and mode switches do not stutter. Pick a sibling file from the same folder (click the file name, or Cmd/Ctrl+P) and the window stays put while the document changes.

![Go to File listing the sibling files of the open document](assets/screenshots/go-to-file.png)

The `openit` command hands paths to the running app, or starts one, and returns at once. `oi` is the short name.

Rust on GPUI. Native on macOS, Windows, and Linux.

## Config files

Text and code open in the editor: syntax highlighting, find and replace, go to line, multicursor. JSON, JSONC, and JSON5 get schema completions and inline errors without a language server. F8 jumps to the next problem. Errors do not block save.

![A JSON config in the editor, dark theme, with a schema error shown inline](assets/screenshots/json-schema-errors.png)

Save is explicit. Autosave is opt-in. Quit asks Save, Discard, or Cancel. A crash returns the draft on relaunch and never writes over the original file.

## Markdown

Markdown starts in preview. Cmd/Ctrl+Shift+E switches between reading and editing without losing your place or undo history. OpenIt remembers which mode you chose. Jump to a heading with Cmd/Ctrl+Shift+O, follow a local link, or check off a task right in preview.

Remote images and schemas need permission unless they're cached or their domain is on the editable allowlist.

## Also opens

Search a PDF, jump through its outline, select and copy text. Reopen it at the same page and zoom. Convert to Markdown writes a file next to the PDF, figures included, without replacing an existing copy.

Use Left and Right to browse images that fit the window. Rotate or flip, then save with Cmd/Ctrl+S. Export a copy in another size or format with Cmd/Ctrl+Shift+S, even from SVG.

<p>
  <img src="assets/screenshots/pdf.png" width="49%" alt="A PDF open in the viewer, dark theme">
  <img src="assets/screenshots/image.png" width="49%" alt="The Apollo 8 Earthrise photo open in the image viewer, dark theme">
</p>

A type OpenIt cannot read still opens: the path goes to the system default instead of a window that only knows how to refuse.

## Install

Installers are on [GitHub Releases](https://github.com/felipefdl/openit/releases):

- macOS: `.dmg` (Apple Silicon and Intel), signed and notarized
- Linux x86_64: `.deb` and AppImage
- Windows x86_64: NSIS installer (`-setup.exe`)

The AppImage does not ship `openit` or `oi`. Symlink those by hand.

`OpenIt > Check for Updates...` checks GitHub Releases. Checking on launch is opt-in.

## Build

Requires Rust 1.101 or newer and [`just`](https://github.com/casey/just).

```sh
just check
cargo run -p openit -- path/to/file.md
just package
```

The binary is named `OpenIt`. `just package` builds a release installer; pass `--formats` to pick `dmg`, `deb`, `appimage`, or `nsis`.

## License

Apache-2.0. See [LICENSE](LICENSE). The OpenIt name and logo are not covered; see [NOTICE](NOTICE).
