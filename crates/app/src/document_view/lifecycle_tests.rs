use super::tests::install_globals;
use super::{DocumentView, Mode};
use crate::actions::{Save, SaveAs, ScrollPageDown, ToggleMode};
use crate::session::{CHECKPOINT_DELAY, Conflict};
use gpui_kit::{Entity, TestAppContext, VisualTestContext, px};
use openit_core::document::load_text;
use openit_core::kind::DocumentKind;
use openit_core::recovery::Draft;
use openit_core::session::SessionId;
use std::fs;
use std::path::Path;
use std::time::Duration;

fn clipboard(cx: &mut TestAppContext) -> (Entity<DocumentView>, &mut VisualTestContext) {
  let draft = Draft {
    session: SessionId::new(),
    path: None,
    disk: None,
    text: "# Notes\n".into(),
    cursor: 0,
    image: None,
    schema: None,
  };
  cx.add_window_view(|window, cx| DocumentView::from_clipboard(draft, DocumentKind::Markdown, window, cx))
}

pub(super) fn open<'a>(
  cx: &'a mut TestAppContext,
  path: &Path,
  text: &str,
) -> (Entity<DocumentView>, &'a mut VisualTestContext) {
  fs::write(path, text).unwrap();
  let loaded = load_text(path).unwrap();
  cx.add_window_view(|window, cx| DocumentView::open(path.to_owned(), loaded, SessionId::new(), window, cx))
}

pub(super) fn changed(view: &Entity<DocumentView>, cx: &mut VisualTestContext) {
  cx.update(|window, cx| view.update(cx, |view, cx| view.on_disk_change(window, cx)));
  cx.run_until_parked();
}

#[gpui_kit::test]
fn clipboard_save_adopts_the_file_and_watches_it(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (dir, store) = install_globals(cx);
  let path = dir.path().join("new.txt");
  let (view, cx) = clipboard(cx);
  cx.executor().advance_clock(CHECKPOINT_DELAY);
  cx.run_until_parked();
  let draft = store.list().unwrap().pop().unwrap();
  assert!(draft.path.is_none());
  assert_eq!(draft.text, "# Notes\n");
  cx.dispatch_action(Save);
  cx.simulate_new_path_selection(|_| Some(path.clone()));
  cx.run_until_parked();
  assert_eq!(fs::read_to_string(&path).unwrap(), "# Notes\n");
  assert_eq!(cx.window_title().as_deref(), Some("new.txt"));
  view.read_with(cx, |view, cx| {
    assert_eq!(view.path(), path);
    assert_eq!(view.mode, Mode::Edit);
    assert_eq!(view.language(), "text");
    assert!(!view.is_dirty());
    assert_eq!(crate::app_state::recent(cx).first(), Some(&path));
  });
  assert_eq!(store.list().unwrap(), Vec::<Draft>::new());
  fs::write(&path, "written elsewhere").unwrap();
  view.read_with(cx, |view, _| view.watch_sender_for_test()).try_send(()).unwrap();
  cx.executor().advance_clock(Duration::from_millis(150));
  cx.run_until_parked();
  assert_eq!(
    view.read_with(cx, |view, cx| view.snapshot(cx).unwrap().text.to_string()),
    "written elsewhere"
  );
  cx.simulate_input("!");
  cx.executor().advance_clock(CHECKPOINT_DELAY);
  cx.run_until_parked();
  assert_eq!(store.list().unwrap()[0].path.as_ref(), Some(&path));
}

#[gpui_kit::test]
fn canceling_the_destination_stops_save_close_and_quit(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (_dir, _store) = install_globals(cx);
  cx.update(crate::bind_keys);
  let (view, cx) = clipboard(cx);
  cx.simulate_keystrokes("secondary-s secondary-s");
  assert!(view.read_with(cx, |view, _| view.notice() == Some(crate::window::SAVE_PANEL_OPEN)));
  cx.simulate_new_path_selection(|_| None);
  cx.run_until_parked();
  assert!(view.read_with(cx, |view, _| view.notice().is_none()));
  assert!(view.read_with(cx, |view, _| view.is_dirty()));
  assert!(!cx.simulate_close());
  cx.simulate_prompt_answer("Save");
  cx.run_until_parked();
  cx.simulate_new_path_selection(|_| None);
  cx.run_until_parked();
  assert_eq!(cx.windows().len(), 1);
  let quit = cx.cx.update(crate::request_quit);
  cx.run_until_parked();
  cx.simulate_prompt_answer("Save");
  cx.run_until_parked();
  cx.simulate_new_path_selection(|_| None);
  cx.run_until_parked();
  assert!(!cx.foreground_executor().block_test(quit));
  assert_eq!(cx.windows().len(), 1);
  view.read_with(cx, |view, cx| {
    assert!(view.is_dirty());
    assert!(!view.session.has_path());
    assert_eq!(view.snapshot(cx).unwrap().text.to_string(), "# Notes\n");
  });
}

#[gpui_kit::test]
fn save_in_the_quit_prompt_writes_before_closing(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (dir, store) = install_globals(cx);
  let path = dir.path().join("notes.md");
  let (_view, cx) = clipboard(cx);
  let quit = cx.cx.update(crate::request_quit);
  cx.run_until_parked();
  cx.simulate_prompt_answer("Save");
  cx.run_until_parked();
  cx.simulate_new_path_selection(|_| Some(path.clone()));
  cx.run_until_parked();
  assert!(cx.foreground_executor().block_test(quit));
  assert_eq!(fs::read_to_string(path).unwrap(), "# Notes\n");
  assert_eq!(store.list().unwrap(), Vec::<Draft>::new());
}

#[gpui_kit::test]
fn failed_save_as_keeps_the_original_destination_and_edits(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (dir, _store) = install_globals(cx);
  let path = dir.path().join("original.txt");
  let (view, cx) = open(cx, &path, "original");
  cx.simulate_input("my ");
  cx.dispatch_action(SaveAs);
  cx.simulate_new_path_selection(|_| Some(dir.path().join("missing/copy.md")));
  cx.run_until_parked();
  view.read_with(cx, |view, _| {
    assert!(view.last_error().is_some());
    assert_eq!(view.path(), path);
    assert!(view.is_dirty());
  });
  cx.dispatch_action(Save);
  assert_eq!(fs::read_to_string(path).unwrap(), "my original");
}

#[gpui_kit::test]
fn conflict_save_as_keeps_both_files_and_follows_the_copy(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (dir, _store) = install_globals(cx);
  let path = dir.path().join("original.txt");
  let copy = dir.path().join("copy.rs");
  let (view, cx) = open(cx, &path, "old");
  cx.simulate_input("my ");
  fs::write(&path, "external").unwrap();
  changed(&view, cx);
  assert_eq!(view.read_with(cx, |view, _| view.session.conflict), Some(Conflict::Changed));
  cx.dispatch_action(Save);
  cx.simulate_prompt_answer("Save As...");
  cx.run_until_parked();
  cx.simulate_new_path_selection(|_| Some(copy.clone()));
  cx.run_until_parked();
  assert_eq!(fs::read_to_string(path).unwrap(), "external");
  assert_eq!(fs::read_to_string(&copy).unwrap(), "my old");
  view.read_with(cx, |view, _| {
    assert_eq!(view.path(), copy);
    assert_eq!(view.language(), "rust");
    assert!(!view.external_change());
  });
}

#[gpui_kit::test]
fn reload_choice_replaces_unsaved_edits_and_removes_the_draft(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (dir, store) = install_globals(cx);
  let path = dir.path().join("file.txt");
  let (view, cx) = open(cx, &path, "old");
  cx.simulate_input("my ");
  cx.executor().advance_clock(CHECKPOINT_DELAY);
  cx.run_until_parked();
  assert_eq!(store.list().unwrap().len(), 1);
  fs::write(&path, "external").unwrap();
  changed(&view, cx);
  cx.dispatch_action(Save);
  cx.simulate_prompt_answer("Reload from Disk");
  cx.run_until_parked();
  view.read_with(cx, |view, cx| {
    assert_eq!(view.snapshot(cx).unwrap().text.to_string(), "external");
    assert!(!view.external_change());
    assert!(!view.is_dirty());
  });
  assert_eq!(store.list().unwrap(), Vec::<Draft>::new());
}

#[gpui_kit::test]
fn a_recreated_file_clears_the_read_error_and_warning(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (dir, _store) = install_globals(cx);
  let path = dir.path().join("file.txt");
  let (view, cx) = open(cx, &path, "old");
  fs::remove_file(&path).unwrap();
  changed(&view, cx);
  view.read_with(cx, |view, _| {
    assert_eq!(view.session.conflict, Some(Conflict::Deleted));
    assert!(view.last_error().is_some());
  });
  fs::write(&path, "recreated").unwrap();
  changed(&view, cx);
  view.read_with(cx, |view, cx| {
    assert_eq!(view.snapshot(cx).unwrap().text.to_string(), "recreated");
    assert!(!view.external_change());
    assert!(view.last_error().is_none());
  });
}

#[gpui_kit::test]
fn a_notice_survives_a_mode_change_but_not_an_edit(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (_dir, _store) = install_globals(cx);
  let (view, cx) = clipboard(cx);
  cx.update(|_, cx| view.update(cx, |view, cx| view.show_notice("Saved copy".into(), None, cx)));
  assert!(view.read_with(cx, DocumentView::shows_status_bar));
  cx.dispatch_action(ToggleMode);
  assert!(view.read_with(cx, |view, _| view.notice().is_some()));
  cx.simulate_input("A");
  assert!(view.read_with(cx, |view, _| view.notice().is_none()));
}

pub(super) fn paragraphs() -> String {
  use std::fmt::Write as _;
  let mut text = String::new();
  for section in 1..=120 {
    writeln!(text, "## Section {section}\n\nText of section {section}.\n").unwrap();
  }
  text
}

pub(super) fn paint(cx: &mut VisualTestContext) {
  cx.run_until_parked();
  cx.update(|window, cx| {
    window.draw(cx).clear(cx);
    window.simulate_next_frame(cx);
    window.draw(cx).clear(cx);
  });
  cx.run_until_parked();
}

pub(super) fn top_line(view: &Entity<DocumentView>, cx: &mut VisualTestContext) -> String {
  paint(cx);
  view.read_with(cx, |view, cx| {
    let text = view.snapshot(cx).unwrap().text.to_string();
    assert!(view.pending_top.is_none(), "the new content must have landed");
    let pos = match view.mode {
      Mode::Edit => {
        let editor = view.editor.as_ref().unwrap().read(cx);
        let row = editor.visible_row_range().unwrap().start;
        editor.text().line_to_byte_idx(row, ropey::LineType::LF)
      },
      Mode::Preview => {
        let state = view.preview.as_ref().unwrap().read(cx);
        let point = state.list_state().viewport_bounds().origin + gpui_kit::point(px(1.), px(1.));
        state.source_offset_for_point(point).unwrap().offset()
      },
    };
    let start = text.get(..pos).unwrap().rfind('\n').map_or(0, |i| i + 1);
    text.get(start..).unwrap().lines().next().unwrap().to_owned()
  })
}

#[gpui_kit::test]
fn a_later_section_follows_the_reader_in_both_directions(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (dir, _store) = install_globals(cx);
  let (view, cx) = open(cx, &dir.path().join("book.md"), &paragraphs());
  paint(cx);
  cx.dispatch_action(ScrollPageDown);
  cx.dispatch_action(ScrollPageDown);
  let passage = top_line(&view, cx);
  assert!(!passage.is_empty() && passage != "## Section 1");
  cx.dispatch_action(ToggleMode);
  assert_eq!(top_line(&view, cx), passage);
  let editor = view.read_with(cx, |view, _| view.editor.clone().unwrap());
  cx.update(|_, cx| {
    editor.update(cx, |state, cx| {
      state.set_scroll_offset(gpui_kit::point(px(0.), px(-3000.)), cx);
    });
  });
  let next = top_line(&view, cx);
  assert_ne!(next, passage);
  cx.dispatch_action(ToggleMode);
  assert_eq!(top_line(&view, cx), next);
}

#[gpui_kit::test]
fn a_clean_preview_tracks_its_section_through_an_append_and_an_insert_above(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (dir, _store) = install_globals(cx);
  let path = dir.path().join("book.md");
  let text = paragraphs();
  let (view, cx) = open(cx, &path, &text);
  paint(cx);
  cx.dispatch_action(ScrollPageDown);
  cx.dispatch_action(ScrollPageDown);
  let passage = top_line(&view, cx);
  assert!(!passage.is_empty() && passage != "## Section 1");
  fs::write(&path, format!("{text}## End\n")).unwrap();
  changed(&view, cx);
  assert_eq!(top_line(&view, cx), passage);
  let intro = "## Introduction\n\nBefore the first part.\n\n".repeat(50);
  fs::write(&path, format!("{intro}{text}## End\n")).unwrap();
  changed(&view, cx);
  assert_eq!(top_line(&view, cx), passage);
  assert!(!view.read_with(cx, |view, _| view.has_editor()));
}

/// A reload resets the preview's list, so the passage paints a few frames
/// later. `changed` redraws between frames and hides that.
#[gpui_kit::test]
fn a_preview_passage_holds_while_reloads_take_frames_to_paint(cx: &mut TestAppContext) {
  use crate::session::SourceEdit;

  cx.update(gpui_kit::init);
  let (dir, _store) = install_globals(cx);
  let sections = (1..=16)
    .map(|n| {
      format!("### option_{n}\n\nOption {n} is read once per run.\n\n```json\n{{ \"option_{n}\": true }}\n```\n\n")
    })
    .collect::<Vec<_>>()
    .concat();
  let text = format!("# Guide\n\nAn introduction.\n\n## Reference\n\n{sections}");
  let (view, cx) = open(cx, &dir.path().join("book.md"), &text);
  cx.simulate_resize(gpui_kit::size(px(960.), px(720.)));
  paint(cx);
  cx.dispatch_action(ScrollPageDown);
  cx.dispatch_action(ScrollPageDown);
  let passage = top_line(&view, cx);
  assert!(passage.to_lowercase().contains("option"), "{passage}");
  let inserted = |count| text.replacen("## Reference", &format!("{}## Reference", "Added above.\n\n".repeat(count)), 1);
  // The second pair writes again after one frame, before the first has settled.
  for (texts, frames) in [(vec![inserted(12)], 16), (vec![inserted(20), inserted(30)], 1)] {
    cx.update(|window, cx| {
      for text in &texts {
        view.update(cx, |view, cx| {
          let edit = SourceEdit::between(&view.snapshot(cx).unwrap().text, text);
          view.replace_at_position(text, edit, window, cx);
          cx.notify();
        });
        for _ in 0..frames {
          window.draw(cx).clear(cx);
          window.simulate_next_frame(cx);
        }
      }
    });
    assert_eq!(top_line(&view, cx), passage);
  }
}

#[gpui_kit::test]
fn a_clean_editor_tracks_its_selection_and_top_line_through_external_changes(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (dir, _store) = install_globals(cx);
  let path = dir.path().join("book.txt");
  let text = paragraphs();
  let (view, cx) = open(cx, &path, &text);
  paint(cx);
  let editor = view.read_with(cx, |view, _| view.editor.clone().unwrap());
  let cursor = text.find("Section 20").unwrap();
  cx.update(|_, cx| {
    editor.update(cx, |state, cx| {
      state.set_selected_range_with_direction(cursor..cursor + 10, true, cx);
      state.set_scroll_offset(gpui_kit::point(px(0.), px(-1500.)), cx);
    });
  });
  let passage = top_line(&view, cx);
  assert_ne!(passage, "## Section 1");
  for prefix in ["", "A new section above.\n\n"] {
    fs::write(&path, format!("{prefix}{text}## End\n")).unwrap();
    changed(&view, cx);
    assert_eq!(top_line(&view, cx), passage);
    editor.read_with(cx, |editor, _| {
      assert_eq!(editor.cursor(), cursor + prefix.len());
      assert_eq!(editor.selected_text().to_string(), "Section 20");
    });
  }
  cx.simulate_keystrokes("secondary-z");
  editor.read_with(cx, |editor, _| {
    assert_eq!(editor.text().to_string(), format!("{text}## End\n"));
    assert_eq!(editor.cursor(), cursor);
    assert_eq!(editor.selected_text().to_string(), "Section 20");
  });
  cx.simulate_keystrokes("secondary-shift-z");
  editor.read_with(cx, |editor, _| {
    assert_eq!(editor.cursor(), cursor + "A new section above.\n\n".len());
    assert_eq!(editor.selected_text().to_string(), "Section 20");
  });
}

#[gpui_kit::test]
fn edits_during_save_as_checkpoint_against_the_new_file(cx: &mut TestAppContext) {
  use crate::session::{DocumentSession, SaveTarget};

  cx.update(gpui_kit::init);
  let (dir, store) = install_globals(cx);
  let original = dir.path().join("first.txt");
  let copy = dir.path().join("next.txt");
  let (view, cx) = open(cx, &original, "start");
  cx.simulate_input("before ");
  cx.update(|_, cx| {
    view.update(cx, |view, cx| {
      DocumentSession::write_view(view, SaveTarget::SaveAs(copy.clone()), cx);
    });
  });
  cx.simulate_input("after ");
  cx.run_until_parked();
  assert_eq!(fs::read_to_string(original).unwrap(), "start");
  assert_eq!(fs::read_to_string(&copy).unwrap(), "before start");
  let draft = store.list().unwrap().pop().unwrap();
  assert_eq!(draft.path.as_ref(), Some(&copy));
  assert_eq!(draft.text, "before after start");
  assert_eq!(draft.disk, Some(openit_core::watch::Fingerprint::of(&copy).unwrap()));
}

#[gpui_kit::test]
fn escape_closes_find_after_focus_returns_to_the_preview(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (_dir, _store) = install_globals(cx);
  cx.update(|cx| crate::bind_scroll_keys(crate::PREVIEW_KEYS, cx));
  let (view, cx) = clipboard(cx);
  cx.dispatch_action(crate::actions::Find);
  cx.simulate_input("Notes");
  cx.update(|window, cx| view.update(cx, |view, cx| view.focus_surface(window, cx)));
  assert!(view.read_with(cx, |view, _| view.find.is_some()));
  cx.simulate_keystrokes("escape");
  assert!(view.read_with(cx, |view, _| view.find.is_none()));
}

fn save_during_write(cx: &mut TestAppContext, quit: bool) {
  cx.update(gpui_kit::init);
  let (dir, store) = install_globals(cx);
  let path = dir.path().join("note.txt");
  let (view, cx) = open(cx, &path, "original");
  // Hold the operation queue so the first Save takes its snapshot but
  // cannot complete until the close/quit prompt has been answered.
  let (release, held) = async_channel::bounded(1);
  cx.update(|_, cx| {
    view.update(cx, |view, cx| {
      view.session.enqueue_op(
        cx,
        Box::pin(async move {
          held.recv().await.unwrap();
        }),
      );
    });
  });
  cx.simulate_input("first ");
  cx.dispatch_action(Save);
  cx.simulate_input("second ");
  let quit_task = if quit {
    Some(cx.cx.update(crate::request_quit))
  } else {
    assert!(!cx.simulate_close());
    None
  };
  cx.run_until_parked();
  cx.simulate_prompt_answer("Save");
  cx.run_until_parked();
  release.try_send(()).unwrap();
  cx.run_until_parked();
  if let Some(task) = quit_task {
    assert!(cx.foreground_executor().block_test(task));
  }
  assert_eq!(fs::read_to_string(path).unwrap(), "first second original");
  assert_eq!(store.list().unwrap(), Vec::<Draft>::new());
  assert_eq!(cx.windows().len(), 0);
}

#[gpui_kit::test]
fn save_at_close_waits_for_the_newer_snapshot(cx: &mut TestAppContext) {
  save_during_write(cx, false);
}

#[gpui_kit::test]
fn save_at_quit_waits_for_the_newer_snapshot(cx: &mut TestAppContext) {
  save_during_write(cx, true);
}

#[gpui_kit::test]
fn removing_a_repeated_tail_preserves_the_surviving_selection_and_passage(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (dir, _store) = install_globals(cx);
  let path = dir.path().join("repeated.txt");
  let block = paragraphs();
  let (view, cx) = open(cx, &path, &block.repeat(2));
  paint(cx);
  let editor = view.read_with(cx, |view, _| view.editor.clone().unwrap());
  let caret = block.find("Section 20").unwrap();
  cx.update(|_, cx| {
    editor.update(cx, |state, cx| {
      state.set_selected_range_with_direction(caret..caret + 10, true, cx);
      state.set_scroll_offset(gpui_kit::point(px(0.), px(-1500.)), cx);
    });
  });
  let passage = top_line(&view, cx);
  assert_ne!(passage, "## Section 1");
  fs::write(path, block).unwrap();
  changed(&view, cx);
  assert_eq!(top_line(&view, cx), passage);
  editor.read_with(cx, |editor, _| {
    assert_eq!(editor.cursor(), caret);
    assert_eq!(editor.selected_text().to_string(), "Section 20");
  });
}
