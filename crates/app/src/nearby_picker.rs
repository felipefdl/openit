//! Nearby-files picker: a transient palette over one directory.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui_kit::base::actions::Cancel;
use gpui_kit::component::command::{CommandItem, CommandState};
use gpui_kit::component::{Disableable as _, Icon, IndexPath, Sizable as _};
use gpui_kit::prelude::*;
use gpui_kit::{
  AnyElement, AppContext, Context, Entity, EventEmitter, Hsla, IntoElement, Render, SharedString, Window, div, px,
};
use openit_core::browse::{self, Entry, Ranked};
use openit_core::git;
use openit_core::kind::DocumentKind;

use crate::status_pickers::{highlighted_label, overlay_frame, picker_command, picker_note, render_picker};
use crate::theme::{ActivePalette, hsla};
use crate::title_bar::tooltip;
use crate::window::replace_document;

const PLACEHOLDER: &str = "Go to a file...";
const DEBOUNCE_MS: u64 = 100;

/// What the nearby-files picker decided.
pub enum NearbyPickerEvent {
  /// Dismissed without opening a file, or after a file was chosen.
  Close,
}

enum Listing {
  Pending,
  Rows {
    dir: PathBuf,
    items: Vec<Ranked>,
    note: Option<SharedString>,
  },
  Failed {
    message: String,
  },
}

/// Files with uncommitted git changes in one directory, as git answered.
struct DirChanges {
  dir: PathBuf,
  names: HashSet<String>,
}

/// Fuzzy file palette rooted at one directory.
pub struct NearbyPicker {
  state: Entity<CommandState>,
  origin: PathBuf,
  prefix_dir: PathBuf,
  input: String,
  listing: Listing,
  generation: u64,
  /// File name of the open document, marked and preselected in its own directory.
  current_file: Option<String>,
  /// The query that produced the visible rows, distinct from an in-flight query.
  listed_generation: u64,
  preselected: bool,
  pending_selection: Option<usize>,
  /// Row of a Return that arrived before its listing did.
  pending_confirm: Option<usize>,
  /// The directory whose git changes were last asked for; one query per directory.
  changes_asked: Option<PathBuf>,
  /// Bumped per git request; only the latest request's answer is kept.
  changes_generation: u64,
  /// The answer for `changes_asked`, once git has given it.
  changes: Option<DirChanges>,
}

impl EventEmitter<NearbyPickerEvent> for NearbyPicker {}

impl NearbyPicker {
  /// Open the picker rooted at `document_path`'s directory, or the home directory when there is no path.
  ///
  /// Views create the entity with `cx.new(|cx| NearbyPicker::new(path, window, cx))` and subscribe
  /// to [`NearbyPickerEvent::Close`].
  pub fn new(document_path: Option<&Path>, window: &mut Window, cx: &mut Context<Self>) -> Self {
    let origin = listing_root(document_path);
    let state = cx.new(|cx| CommandState::new(window, cx));
    state.update(cx, |state, cx| state.focus(window, cx));
    let current_file = document_path
      .filter(|path| !path.as_os_str().is_empty())
      .and_then(Path::file_name)
      .map(|name| name.to_string_lossy().into_owned());
    let mut picker = Self {
      state,
      prefix_dir: origin.clone(),
      origin,
      input: String::new(),
      listed_generation: 0,
      listing: Listing::Pending,
      generation: 0,
      current_file,
      preselected: false,
      pending_selection: None,
      pending_confirm: None,
      changes_asked: None,
      changes_generation: 0,
      changes: None,
    };
    picker.schedule(String::new(), false, cx);
    picker
  }

  /// Move focus to the search field.
  pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
    self.state.update(cx, |state, cx| state.focus(window, cx));
  }

  fn on_query_change(&mut self, input: &str, cx: &mut Context<Self>) {
    input.clone_into(&mut self.input);
    self.pending_confirm = None;
    let (dir, needle) = browse::parse(input, &self.origin);
    self.prefix_dir = dir;
    self.schedule(needle, true, cx);
    cx.notify();
  }

  fn schedule(&mut self, needle: String, debounce: bool, cx: &Context<Self>) {
    self.generation = self.generation.saturating_add(1);
    let generation = self.generation;
    cx.spawn(async move |this, cx| {
      if debounce {
        cx.background_executor().timer(Duration::from_millis(DEBOUNCE_MS)).await;
      }
      let Some((dir, current)) = this
        .update(cx, |this, _| {
          (this.generation == generation).then(|| {
            let current = if this.prefix_dir == this.origin {
              this.current_file.clone()
            } else {
              None
            };
            (this.prefix_dir.clone(), current)
          })
        })
        .ok()
        .flatten()
      else {
        return;
      };
      let (dir, outcome) = cx
        .background_spawn(async move {
          let result = browse::list(&dir, &needle, current.as_deref());
          (dir, result)
        })
        .await;
      let _ = this.update(cx, |this, cx| this.apply_outcome(generation, dir, outcome, cx));
    })
    .detach();
  }

  fn apply_outcome(
    &mut self,
    generation: u64,
    dir: PathBuf,
    outcome: Result<browse::Listing, openit_core::Error>,
    cx: &mut Context<Self>,
  ) {
    if self.generation != generation {
      return;
    }
    self.listed_generation = generation;
    let input = &self.input;
    self.listing = match outcome {
      Ok(listing) => {
        let note = listing_note(&listing);
        let mut items = listing.items;
        if (input.is_empty() || input.ends_with(['/', '\\'])) && dir.parent().is_some() {
          items.insert(
            0,
            Ranked {
              entry: Entry {
                name: "..".to_owned(),
                is_dir: true,
                kind: DocumentKind::Unsupported,
              },
              positions: Vec::new(),
            },
          );
        }
        if !self.preselected && input.is_empty() {
          self.preselected = true;
          self.pending_selection = self.current_file.as_deref().and_then(|current| {
            items
              .iter()
              .position(|ranked| !ranked.entry.is_dir && ranked.entry.name == current)
          });
        }
        self.ask_changes(&dir, cx);
        Listing::Rows { dir, items, note }
      },
      Err(error) => Listing::Failed { message: error.to_string() },
    };
    cx.notify();
  }

  /// Ask git which files in `dir` have uncommitted changes, off the UI thread.
  /// Rows show at once; their markers arrive with the answer.
  fn ask_changes(&mut self, dir: &Path, cx: &Context<Self>) {
    if self.changes_asked.as_deref() == Some(dir) {
      return;
    }
    self.changes_asked = Some(dir.to_path_buf());
    self.changes_generation = self.changes_generation.saturating_add(1);
    let generation = self.changes_generation;
    let dir = dir.to_path_buf();
    cx.spawn(async move |this, cx| {
      let names = cx
        .background_spawn({
          let dir = dir.clone();
          async move { git::changed_files(&dir) }
        })
        .await;
      let _ = this.update(cx, |this, cx| {
        // A later request supersedes this one, even for the same directory.
        if this.changes_generation == generation {
          this.changes = Some(DirChanges { dir, names });
          cx.notify();
        }
      });
    })
    .detach();
  }

  /// Names of the changed files in the listed directory, once git answered for it.
  fn listed_changes(&self) -> Option<&HashSet<String>> {
    let Listing::Rows { dir, .. } = &self.listing else {
      return None;
    };
    self
      .changes
      .as_ref()
      .filter(|changes| changes.dir == *dir)
      .map(|changes| &changes.names)
  }

  /// Return pressed on `index`. While the listing still belongs to an earlier query (the search
  /// is debounced and runs off the main thread), the row index would point at the wrong file, so
  /// the pick waits for the listing that matches the typed query.
  fn request_confirm(&mut self, index: IndexPath, window: &mut Window, cx: &mut Context<Self>) {
    if self.listed_generation == self.generation && matches!(self.listing, Listing::Rows { .. }) {
      self.confirm(index, window, cx);
    } else {
      self.pending_confirm = Some(index.row);
      cx.notify();
    }
  }

  fn confirm(&self, index: IndexPath, window: &mut Window, cx: &mut Context<Self>) {
    let Listing::Rows { dir, items, .. } = &self.listing else {
      return;
    };
    let Some(ranked) = items.get(index.row) else {
      return;
    };
    if ranked.entry.is_dir {
      let next = input_for_entered_dir(&self.input, &ranked.entry.name);
      self.state.update(cx, |state, cx| state.set_query(next, window, cx));
      return;
    }
    let path = dir.join(&ranked.entry.name);
    replace_document(path, window, cx);
    Self::close(cx);
  }

  fn close(cx: &mut Context<Self>) {
    cx.emit(NearbyPickerEvent::Close);
  }
}

fn listing_root(document_path: Option<&Path>) -> PathBuf {
  document_path
    .filter(|path| !path.as_os_str().is_empty())
    .and_then(Path::parent)
    .filter(|parent| !parent.as_os_str().is_empty())
    .map(Path::to_path_buf)
    .or_else(dirs::home_dir)
    .unwrap_or_else(|| PathBuf::from("."))
}

fn format_prefix(dir: &Path) -> String {
  let mut text = dir.display().to_string();
  if text.is_empty() {
    text.push('.');
  }
  if !text.ends_with(std::path::MAIN_SEPARATOR) {
    text.push(std::path::MAIN_SEPARATOR);
  }
  text
}

fn input_for_entered_dir(input: &str, name: &str) -> String {
  match input.rsplit_once(['/', '\\']) {
    Some(("", _)) => format!("/{name}/"),
    Some((left, _)) => format!("{left}/{name}/"),
    None => format!("{name}/"),
  }
}

fn listing_note(listing: &browse::Listing) -> Option<SharedString> {
  let shown = listing.items.len();
  let total = listing.total;
  let hidden = listing.unsupported;
  let noun = if hidden == 1 { "file" } else { "files" };
  match (shown < total, hidden > 0) {
    (true, true) => {
      Some(format!("Showing {shown} of {total}. Type to narrow the list. {hidden} unsupported {noun} hidden.").into())
    },
    (true, false) => Some(format!("Showing {shown} of {total}. Type to narrow the list.").into()),
    (false, true) => Some(format!("{hidden} unsupported {noun} hidden.").into()),
    (false, false) => None,
  }
}

fn command_items(listing: &Listing, current_file: Option<&str>, changed: Option<&HashSet<String>>) -> Vec<CommandItem> {
  match listing {
    Listing::Pending => Vec::new(),
    Listing::Rows { items, .. } => items
      .iter()
      .map(|ranked| command_item(ranked, current_file, row_has_changes(ranked, changed)))
      .collect(),
    Listing::Failed { message } => vec![CommandItem::new().label(message.clone()).disabled(true)],
  }
}

/// Whether a row carries the uncommitted-changes marker: a file git named as changed.
fn row_has_changes(ranked: &Ranked, changed: Option<&HashSet<String>>) -> bool {
  !ranked.entry.is_dir && changed.is_some_and(|names| names.contains(&ranked.entry.name))
}

fn command_item(ranked: &Ranked, current_file: Option<&str>, has_changes: bool) -> CommandItem {
  let ranked = ranked.clone();
  let current = !ranked.entry.is_dir && current_file == Some(ranked.entry.name.as_str());
  let mut name = if ranked.entry.name == ".." {
    "Parent folder".to_owned()
  } else {
    ranked.display_name()
  };
  if current {
    name.push_str(" (current)");
  }
  if has_changes {
    name.push_str(", uncommitted changes");
  }
  CommandItem::new().label(name).checked(current).child(move |_, cx| {
    let palette = cx.global::<ActivePalette>().0;
    let muted = hsla(palette.muted_foreground);
    let changes = has_changes.then(|| hsla(palette.git_modified));
    highlighted_row(&ranked, changes, muted)
  })
}

/// The Lucide icon for a row, by what a pick would open.
const fn row_icon(entry: &Entry) -> &'static str {
  if entry.is_dir {
    return "icons/folder.svg";
  }
  match entry.kind {
    DocumentKind::Markdown => "icons/file-text.svg",
    DocumentKind::Text { language: Some(_) } => "icons/file-code.svg",
    DocumentKind::Text { language: None } | DocumentKind::Unsupported => "icons/file.svg",
    DocumentKind::Image | DocumentKind::Svg => "icons/image.svg",
    DocumentKind::Pdf => "icons/book-text.svg",
  }
}

/// One picker row. `changes` carries the marker color when the file has uncommitted git changes.
fn highlighted_row(ranked: &Ranked, changes: Option<Hsla>, muted: Hsla) -> AnyElement {
  let mut positions = ranked.positions.iter().copied().peekable();
  let hits = ranked.entry.name.char_indices().enumerate().filter_map(|(index, (start, ch))| {
    let index = u32::try_from(index).ok()?;
    positions.next_if_eq(&index).map(|_| start..start + ch.len_utf8())
  });
  div()
    .flex_1()
    .min_w_0()
    .flex()
    .items_center()
    .gap_2()
    .text_size(px(13.))
    .child(Icon::empty().path(row_icon(&ranked.entry)).small().text_color(muted))
    .child(highlighted_label(ranked.display_name().into(), hits))
    .when_some(changes, |row, color| {
      row.child(
        div()
          .id(SharedString::new(format!("changes-{}", ranked.entry.name)))
          .flex()
          .flex_shrink_0()
          .tooltip(|window, cx| tooltip("Uncommitted changes".into(), None, window, cx))
          .child(Icon::empty().path("icons/file-diff.svg").small().text_color(color)),
      )
    })
    .into_any_element()
}

impl Render for NearbyPicker {
  fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
    let fresh = self.listed_generation == self.generation && matches!(self.listing, Listing::Rows { .. });
    if let Some(row) = self.pending_confirm.filter(|_| fresh) {
      self.pending_confirm = None;
      let this = cx.entity();
      window.defer(cx, move |window, cx| {
        this.update(cx, |this, cx| this.confirm(IndexPath::new(row), window, cx));
      });
    }
    let palette = cx.global::<ActivePalette>().0;
    let this = cx.entity().downgrade();
    let prefix = format_prefix(&self.prefix_dir);
    let muted = hsla(palette.muted_foreground);
    let (current, note) = match &self.listing {
      Listing::Rows { dir, note, .. } => (self.current_file.as_deref().filter(|_| dir == &self.origin), note.clone()),
      _ => (None, None),
    };
    let items = command_items(&self.listing, current, self.listed_changes());
    let on_query = this.clone();
    let on_confirm = this.clone();
    let on_cancel = this;
    let command = picker_command(&self.state, PLACEHOLDER, &palette)
      .filterable(false)
      .header(move |_, _, _| {
        div()
          .px_3()
          .py_1()
          .truncate()
          .text_size(px(12.))
          .text_color(muted)
          .child(prefix.clone())
      })
      .when_some(note, |command, note| {
        command.footer(move |_, _, cx| picker_note(note.clone(), cx))
      })
      .on_query(move |query, _, cx| {
        let query = query.to_string();
        let _ = on_query.update(cx, |this, cx| this.on_query_change(&query, cx));
      })
      .on_confirm(move |index, window, cx| {
        let _ = on_confirm.update(cx, |this, cx| this.request_confirm(index, window, cx));
      })
      .on_cancel(move |_, cx| {
        let _ = on_cancel.update(cx, |_, cx| Self::close(cx));
      })
      .items(items);
    let command = render_picker(
      command,
      &self.state,
      self.pending_selection.take().map(IndexPath::new),
      window,
      cx,
    );
    overlay_frame(
      "nearby-picker-backdrop",
      &palette,
      cx.listener(|_, _, _, cx| Self::close(cx)),
      move |panel| panel.child(command),
    )
    .capture_action(cx.listener(|_, _: &Cancel, _, cx| Self::close(cx)))
  }
}

#[cfg(test)]
impl NearbyPicker {
  fn prefix_text(&self) -> String {
    format_prefix(&self.prefix_dir)
  }
  fn query_text(&self, cx: &gpui_kit::App) -> String {
    self.state.read(cx).query(cx).to_string()
  }

  fn row_names(&self) -> Vec<String> {
    match &self.listing {
      Listing::Pending => Vec::new(),
      Listing::Rows { items, .. } => items.iter().map(Ranked::display_name).collect(),
      Listing::Failed { message } => vec![message.clone()],
    }
  }

  /// Rows that carry the uncommitted-changes marker, by display name.
  fn marked_rows(&self) -> Vec<String> {
    let Listing::Rows { items, .. } = &self.listing else {
      return Vec::new();
    };
    let changed = self.listed_changes();
    items
      .iter()
      .filter(|ranked| row_has_changes(ranked, changed))
      .map(Ranked::display_name)
      .collect()
  }

  fn type_query(&mut self, input: &str, window: &mut Window, cx: &mut Context<Self>) {
    self.state.update(cx, |state, cx| state.set_query(input, window, cx));
    self.on_query_change(input, cx);
  }
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::time::Duration;

  use gpui_kit::{TestAppContext, VisualTestContext};
  use openit_core::browse::list;

  use super::*;

  fn open_picker<'a>(
    cx: &'a mut TestAppContext,
    document_path: &Path,
  ) -> (gpui_kit::Entity<NearbyPicker>, &'a mut VisualTestContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = crate::document_view::tests::install_globals(cx);
    let (picker, cx) = cx.add_window_view(|window, cx| NearbyPicker::new(Some(document_path), window, cx));
    cx.run_until_parked();
    (picker, cx)
  }

  fn wait_for_listing(cx: &VisualTestContext) {
    cx.executor().advance_clock(Duration::from_millis(DEBOUNCE_MS));
    cx.run_until_parked();
  }

  fn markdown_tree() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("folder");
    fs::create_dir(&folder).unwrap();
    fs::create_dir(folder.join("sub")).unwrap();
    fs::write(folder.join("sub").join("inner.md"), "inner\n").unwrap();
    fs::write(folder.join("notes.md"), "# Hi\n").unwrap();
    fs::write(dir.path().join("sibling.md"), "sib\n").unwrap();
    let notes = folder.join("notes.md");
    (dir, folder, notes)
  }

  #[gpui_kit::test]
  fn a_large_folder_selects_the_open_file_and_reports_omissions_until_filtered(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    for n in 0..110 {
      fs::write(dir.path().join(format!("file-{n:03}.md")), "").unwrap();
    }
    fs::write(dir.path().join("hidden.docx"), "").unwrap();
    let (picker, cx) = open_picker(cx, &dir.path().join("file-109.md"));
    picker.read_with(cx, |picker, cx| {
      let row = picker.state.read(cx).selected_index().unwrap().row;
      assert_eq!(picker.row_names()[row], "file-109.md");
      let Listing::Rows { note: Some(note), .. } = &picker.listing else {
        panic!("the counts are missing")
      };
      assert!(note.contains("100 of 110") && note.contains("1 unsupported"));
    });
    cx.simulate_input("109");
    wait_for_listing(cx);
    picker.read_with(cx, |picker, _| {
      assert_eq!(picker.row_names(), ["file-109.md"]);
      let Listing::Rows { note: Some(note), .. } = &picker.listing else {
        panic!("the hidden count is missing")
      };
      assert!(!note.contains("100 of 110") && note.contains("1 unsupported"));
    });
  }

  #[gpui_kit::test]
  fn the_parent_row_opens_the_parent_folder(cx: &mut TestAppContext) {
    let (_keep, _, notes) = markdown_tree();
    let (picker, cx) = open_picker(cx, &notes);
    cx.simulate_keystrokes("up up enter");
    wait_for_listing(cx);
    assert_eq!(picker.read_with(cx, NearbyPicker::query_text), "../");
    assert!(
      picker
        .read_with(cx, |picker, _| picker.row_names())
        .iter()
        .any(|row| row == "sibling.md")
    );
  }

  #[gpui_kit::test]
  fn typing_dotdot_on_a_markdown_window_changes_the_prefix_and_rows(cx: &mut TestAppContext) {
    let (_keep, folder, notes) = markdown_tree();
    let (picker, cx) = open_picker(cx, &notes);

    let before_prefix = picker.read_with(cx, |picker, _| picker.prefix_text());
    let before_rows = picker.read_with(cx, |picker, _| picker.row_names());
    assert!(before_prefix.contains(folder.file_name().unwrap().to_str().unwrap()));
    assert_eq!(before_rows, ["../", "sub/", "notes.md"]);

    picker.update_in(cx, |picker, window, cx| picker.type_query("../", window, cx));
    wait_for_listing(cx);

    let after_prefix = picker.read_with(cx, |picker, _| picker.prefix_text());
    let after_rows = picker.read_with(cx, |picker, _| picker.row_names());
    assert_ne!(after_prefix, before_prefix);
    assert_ne!(after_rows, before_rows);
    assert!(after_rows.iter().any(|name| name == "folder/" || name == "sibling.md"));
  }
  #[gpui_kit::test]
  fn enter_on_a_directory_row_lists_that_directory(cx: &mut TestAppContext) {
    let (_keep, _folder, notes) = markdown_tree();
    let (picker, cx) = open_picker(cx, &notes);
    assert_eq!(
      picker.read_with(cx, |picker, _| picker.row_names()),
      ["../", "sub/", "notes.md"]
    );

    picker.update_in(cx, |picker, window, cx| picker.confirm(IndexPath::new(1), window, cx));
    cx.run_until_parked();
    wait_for_listing(cx);

    assert_eq!(picker.read_with(cx, NearbyPicker::query_text), "sub/");
    assert_eq!(picker.read_with(cx, |picker, _| picker.row_names()), ["../", "inner.md"]);
  }

  #[gpui_kit::test]
  fn a_stale_listing_is_dropped_when_a_newer_query_is_showing(cx: &mut TestAppContext) {
    let (_keep, folder, notes) = markdown_tree();
    let (picker, cx) = open_picker(cx, &notes);

    picker.update_in(cx, |picker, window, cx| picker.type_query("notes", window, cx));
    let first_query = picker.read_with(cx, |picker, _| picker.generation);
    picker.update_in(cx, |picker, window, cx| picker.type_query("sub", window, cx));

    let first = list(&folder, "notes", None);
    picker.update(cx, |picker, cx| {
      picker.apply_outcome(first_query, folder.clone(), first, cx);
    });
    assert_ne!(picker.read_with(cx, |picker, _| picker.row_names()), ["notes.md"]);

    let second = list(&folder, "sub", None);
    picker.update(cx, |picker, cx| {
      picker.apply_outcome(picker.generation, folder, second, cx);
    });
    assert_eq!(picker.read_with(cx, |picker, _| picker.row_names()), ["sub/"]);
  }

  #[cfg(unix)]
  #[gpui_kit::test]
  fn an_unreadable_directory_shows_an_error_row_and_dotdot_restores_a_listing(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;

    let (_keep, folder, notes) = markdown_tree();
    let locked = folder.join("locked");
    fs::create_dir(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

    let (picker, cx) = open_picker(cx, &notes);
    picker.update_in(cx, |picker, window, cx| picker.type_query("locked/", window, cx));
    wait_for_listing(cx);

    let error_rows = picker.read_with(cx, |picker, _| picker.row_names());
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(error_rows.len(), 1, "the unreadable directory is one error row");
    assert!(
      error_rows[0].contains("locked"),
      "the error names the directory: {}",
      error_rows[0]
    );

    picker.update_in(cx, |picker, window, cx| picker.type_query("../", window, cx));
    wait_for_listing(cx);
    let restored = picker.read_with(cx, |picker, _| picker.row_names());
    assert!(
      restored.iter().any(|name| name == "folder/" || name == "sibling.md"),
      "typing ../ restores a listing, got {restored:?}"
    );
  }

  #[gpui_kit::test]
  fn a_changed_file_row_carries_the_marker(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("docs")).unwrap();
    openit_core::git::test_support::commit(
      dir.path(),
      &[("changed.md", "one\n"), ("clean.md", "one\n"), ("docs/inner.md", "one\n")],
    )
    .unwrap();
    fs::write(dir.path().join("changed.md"), "two\n").unwrap();
    fs::write(dir.path().join("docs/inner.md"), "two\n").unwrap();

    let (picker, cx) = open_picker(cx, &dir.path().join("clean.md"));

    assert_eq!(
      picker.read_with(cx, |picker, _| picker.row_names()),
      ["../", "docs/", "changed.md", "clean.md"]
    );
    assert_eq!(picker.read_with(cx, |picker, _| picker.marked_rows()), ["changed.md"]);
  }

  #[gpui_kit::test]
  fn a_directory_outside_any_repository_marks_nothing(cx: &mut TestAppContext) {
    let (_keep, _folder, notes) = markdown_tree();
    let (picker, cx) = open_picker(cx, &notes);

    assert_eq!(
      picker.read_with(cx, |picker, _| picker.row_names()),
      ["../", "sub/", "notes.md"]
    );
    assert_eq!(picker.read_with(cx, |picker, _| picker.marked_rows()), Vec::<String>::new());
  }
}
