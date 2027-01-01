use super::lifecycle_tests::{open, paint, paragraphs, top_line};
use super::reading_tests::at;
use super::tests::{install_globals, open_from_repository};
use super::{DocumentView, Overlay, PermissionPrompt};
use crate::actions::{Find, NextMatch, PreviousMatch, ShowChanges};
use crate::find_bar::{DEBOUNCE_MS, FindBar};
use gpui_kit::component::diff::DiffSide;
use gpui_kit::component::input::Replace;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{Entity, Modifiers, MouseButton, TestAppContext, VisualTestContext, point, px, size};
use std::time::Duration;

fn setup(cx: &mut TestAppContext) -> tempfile::TempDir {
  cx.update(gpui_kit::init);
  let (dir, _store) = install_globals(cx);
  cx.update(crate::bind_keys);
  dir
}

fn activate_by_tab(id: &'static str, cx: &mut VisualTestContext) {
  activate_tab_target(cx, |window| {
    let button = window.find(id);
    if button.focused() != Some(true) {
      return false;
    }
    assert!(button.visible());
    assert!(button.bounds().right() <= window.viewport_size().width);
    assert!(button.bounds().left() >= px(0.));
    true
  });
}

fn activate_tab_target(cx: &mut VisualTestContext, reached: impl Fn(&gpui_kit::Window) -> bool) {
  let mut seen = Vec::new();
  loop {
    cx.simulate_keystrokes("tab");
    paint(cx);
    if cx.update(|window, _| reached(window)) {
      break;
    }
    let current = cx.update(|window, cx| window.focused(cx).unwrap());
    assert!(!seen.contains(&current), "Tab skipped the target");
    seen.push(current);
  }
  let keystroke = gpui_kit::Keystroke::parse("enter").unwrap();
  cx.simulate_event(gpui_kit::KeyDownEvent {
    keystroke: keystroke.clone(),
    is_held: false,
    prefer_character_input: false,
  });
  cx.simulate_event(gpui_kit::KeyUpEvent { keystroke });
  cx.run_until_parked();
}

fn bar(view: &Entity<DocumentView>, cx: &VisualTestContext) -> Entity<FindBar> {
  view.read_with(cx, |view, _| view.find.clone().unwrap())
}

fn query(view: &Entity<DocumentView>, cx: &VisualTestContext) -> String {
  bar(view, cx).read_with(cx, FindBar::query)
}

fn settle_query(cx: &mut VisualTestContext) {
  cx.executor().advance_clock(Duration::from_millis(DEBOUNCE_MS));
  paint(cx);
}

#[gpui_kit::test]
fn jump_and_cycle_through_problems_in_source_order(cx: &mut TestAppContext) {
  let dir = setup(cx);
  let (view, cx) = open(cx, &dir.path().join("notes.json"), "[\n  1,\n  2,\n  3\n]");
  let cursor =
    |cx: &mut VisualTestContext| view.read_with(cx, |view, cx| view.editor.as_ref().unwrap().read(cx).cursor());
  cx.simulate_keystrokes("f8");
  assert!(view.read_with(cx, |view, _| view.notice().is_some()));
  let issues = [14, 4, 9].map(|start| openit_core::schema::SchemaDiagnostic {
    range: openit_core::schema::SourceRange { start, end: start + 1 },
    message: format!("Problem at byte {start}"),
  });
  cx.update(|_, cx| {
    view.update(cx, |view, cx| {
      view.apply_schema_issues(view.session.revision, issues.into(), cx);
    });
  });
  for expected in [4, 9, 14, 4] {
    cx.simulate_keystrokes("f8");
    assert_eq!(cursor(cx), expected);
  }
  cx.simulate_keystrokes("shift-f8");
  assert_eq!(cursor(cx), 14);
  #[cfg(target_os = "macos")]
  cx.simulate_keystrokes("cmd-alt-g");
  #[cfg(not(target_os = "macos"))]
  cx.simulate_keystrokes("ctrl-alt-g");
  cx.simulate_input("3:2");
  cx.simulate_keystrokes("enter");
  assert_eq!(cursor(cx), 8);
}

#[gpui_kit::test]
fn match_commands_move_the_diff_and_explain_why_local_edits_are_missing(cx: &mut TestAppContext) {
  use std::fmt::Write as _;
  let _dir = setup(cx);
  let repo = tempfile::tempdir().unwrap();
  let mut before = String::new();
  let mut after = String::new();
  for i in 1..=500 {
    writeln!(before, "Line {i}").unwrap();
    if i % 10 == 0 {
      after.push_str("Changed ");
    }
    writeln!(after, "Line {i}").unwrap();
  }
  let (view, cx) = open_from_repository(cx, repo.path(), "log.txt", &before, &after);
  cx.simulate_input("unsaved");
  cx.dispatch_action(ShowChanges);
  let first = |cx: &mut VisualTestContext| {
    paint(cx);
    view.read_with(cx, |view, cx| {
      assert!(view.showing_changes() && view.shows_status_bar(cx));
      assert!(view.find.is_none());
      view
        .changes
        .as_ref()
        .unwrap()
        .state
        .read(cx)
        .top_visible_line(DiffSide::Modified)
        .unwrap()
        .line()
    })
  };
  let start = first(cx);
  cx.dispatch_action(NextMatch);
  let next = first(cx);
  assert!(next > start);
  cx.dispatch_action(NextMatch);
  let second = first(cx);
  assert!(second > next);
  cx.dispatch_action(PreviousMatch);
  assert_eq!(first(cx), next);
}

#[gpui_kit::test]
fn preview_select_all_and_copy_need_no_click_and_omit_the_end_spacer(cx: &mut TestAppContext) {
  let dir = setup(cx);
  let source = "# Heading\n\nSome **bold** text.\n";
  let (_view, cx) = open(cx, &dir.path().join("page.md"), source);
  #[cfg(target_os = "macos")]
  cx.simulate_keystrokes("cmd-a cmd-c");
  #[cfg(not(target_os = "macos"))]
  cx.simulate_keystrokes("ctrl-a ctrl-c");
  assert_eq!(cx.read_from_clipboard().unwrap().text().unwrap(), source);
}

#[gpui_kit::test]
fn preview_selection_seeds_find_with_the_rendered_word(cx: &mut TestAppContext) {
  let dir = setup(cx);
  let source = "Read **here** today.";
  let (view, cx) = open(cx, &dir.path().join("page.md"), source);
  let start = at(&view, source.find("here").unwrap(), cx);
  let end = at(&view, source.find("** today").unwrap(), cx);
  cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
  cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::default());
  cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
  cx.dispatch_action(Find);
  assert_eq!(query(&view, cx), "here");
}

#[gpui_kit::test]
fn preview_search_starts_near_the_reader_and_remembers_unsettled_input(cx: &mut TestAppContext) {
  let dir = setup(cx);
  let (view, cx) = open(cx, &dir.path().join("book.md"), &paragraphs());
  cx.update(|window, cx| view.update(cx, |view, cx| view.go_to_fragment("section-74".into(), window, cx)));
  assert_eq!(top_line(&view, cx), "## Section 74");
  cx.dispatch_action(Find);
  cx.simulate_input("Text of section");
  settle_query(cx);
  let current = view.read_with(cx, |view, _| view.find_current.unwrap());
  assert!((72..=73).contains(&current));
  cx.simulate_input(" 89");
  cx.simulate_keystrokes("escape");
  cx.dispatch_action(NextMatch);
  assert_eq!(query(&view, cx), "Text of section 89");
  assert_eq!(view.read_with(cx, |view, _| view.find_matches.len()), 1);
}

#[gpui_kit::test]
fn select_next_occurrence_in_find_transfers_the_current_match_then_matches_its_case(cx: &mut TestAppContext) {
  let dir = setup(cx);
  let (view, cx) = open(cx, &dir.path().join("book.txt"), "fox Fox fox Fox");
  cx.simulate_keystrokes("secondary-f");
  cx.simulate_input("fox");
  settle_query(cx);
  cx.simulate_keystrokes("secondary-g secondary-d");
  let editor = view.read_with(cx, |view, _| view.editor.clone().unwrap());
  assert_eq!(editor.read_with(cx, |state, _| state.selected_range()), 4..7);
  cx.simulate_keystrokes("secondary-d");
  cx.simulate_input("X");
  assert_eq!(editor.read_with(cx, |state, _| state.text().to_string()), "fox X fox X");
}

#[gpui_kit::test]
fn preview_text_and_badge_links_open_from_the_keyboard(cx: &mut TestAppContext) {
  let dir = setup(cx);
  let text = "[Read](#text)\n\n<p align=\"center\"><a href=\"#badge\"><img alt=\"Badge\" src=\"badge.png\"></a></p>";
  let (view, cx) = open(cx, &dir.path().join("book.md"), text);
  paint(cx);
  for destination in ["text", "badge"] {
    activate_tab_target(cx, |window| {
      window.context_stack().iter().any(|context| context.contains("MarkdownPreview"))
    });
    assert!(view.read_with(cx, |view, _| view.notice().is_some_and(|message| message.contains(destination))));
  }
}

#[gpui_kit::test]
fn editor_replacement_counts_edits_keeps_the_viewport_and_closes_from_the_document(cx: &mut TestAppContext) {
  let dir = setup(cx);
  let (view, cx) = open(cx, &dir.path().join("book.txt"), &paragraphs());
  let editor = view.read_with(cx, |view, _| view.editor.clone().unwrap());
  paint(cx);
  cx.update(|_, cx| {
    editor.update(cx, |editor, cx| {
      editor.set_selected_range(3..10, cx);
      editor.set_scroll_offset(point(px(0.), px(-3000.)), cx);
    });
  });
  cx.dispatch_action(Replace);
  assert_eq!(query(&view, cx), "Section");
  cx.simulate_input("Chapter");
  settle_query(cx);
  let y = editor.read_with(cx, |editor, _| editor.scroll_offset().y);
  assert!(y < px(-1000.));
  cx.simulate_keystrokes("secondary-enter");
  paint(cx);
  let count = bar(&view, cx).read_with(cx, FindBar::summary);
  assert_eq!(count.as_ref(), "Replaced 240");
  assert_eq!(
    editor.read_with(cx, |editor, _| editor.text().to_string().matches("Chapter").count()),
    240
  );
  assert_eq!(editor.read_with(cx, |editor, _| editor.scroll_offset().y), y);
  cx.update(|window, cx| view.update(cx, |view, cx| view.focus_surface(window, cx)));
  cx.simulate_keystrokes("escape");
  assert!(view.read_with(cx, |view, _| view.find.is_none()));
  cx.simulate_keystrokes("secondary-z");
  assert_eq!(editor.read_with(cx, |editor, _| editor.text().to_string()), paragraphs());
  cx.simulate_keystrokes("secondary-shift-z");
  assert_eq!(
    editor.read_with(cx, |editor, _| editor.text().to_string().matches("Chapter").count()),
    240
  );
  cx.dispatch_action(Find);
  assert_eq!(query(&view, cx), "Section");
}

#[gpui_kit::test]
fn tab_can_reach_the_language_control_in_preview(cx: &mut TestAppContext) {
  let dir = setup(cx);
  let (view, cx) = open(cx, &dir.path().join("book.md"), "# Read");
  cx.update(|_, cx| crate::settings::SettingsStore::update(cx, |s| s.always_show_status_bar = true));
  paint(cx);
  activate_by_tab("status-language", cx);
  assert!(view.read_with(cx, |view, _| matches!(view.overlay, Some(Overlay::Language(_)))));
}

#[gpui_kit::test]
fn permission_controls_stay_accessible_at_minimum_width(cx: &mut TestAppContext) {
  let dir = setup(cx);
  let source = "![Chart](https://a-really-long-site-name-that-will-not-fit.example.org/test.png)";
  let (view, cx) = open(cx, &dir.path().join("book.md"), source);
  cx.simulate_resize(size(px(480.), px(320.)));
  paint(cx);
  assert!(view.read_with(cx, |view, cx| !view.requests.read(cx).is_empty()));
  activate_by_tab("allow-always", cx);
  assert!(view.read_with(cx, |view, _| view.permission_prompt == PermissionPrompt::ConfirmAlways));
  cx.simulate_keystrokes("escape");
  assert!(view.read_with(cx, |view, _| view.permission_prompt == PermissionPrompt::Families));
}
