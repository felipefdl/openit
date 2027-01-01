use super::lifecycle_tests::{changed, open, paint, paragraphs, top_line};
use super::tests::{install_globals, load_image, png};
use super::{DocumentView, Overlay};
use crate::actions::{ActualSize, GoToHeading, ToggleMode, ZoomIn, ZoomOut, ZoomToFit};
use crate::settings::SettingsStore;
use gpui_kit::VisualContext as _;
use gpui_kit::component::input::{Indent, Undo};
use gpui_kit::component::text::CaretAffinity;
use gpui_kit::{Entity, Modifiers, Pixels, Point, Resource, TestAppContext, VisualTestContext, point, px};
use std::fs;

pub(super) fn at(view: &Entity<DocumentView>, offset: usize, cx: &mut VisualTestContext) -> Point<Pixels> {
  paint(cx);
  view.read_with(cx, |view, cx| {
    view
      .preview
      .as_ref()
      .unwrap()
      .read(cx)
      .bounds_for_source_offset(offset, CaretAffinity::Downstream)
      .unwrap()
      .center()
  })
}

fn follow(view: &Entity<DocumentView>, target: &str, cx: &mut VisualTestContext) {
  cx.update(|window, cx| view.update(cx, |view, cx| view.follow_link(target, window, cx)));
  cx.run_until_parked();
}

#[gpui_kit::test]
fn clicking_a_fragment_finds_the_right_duplicate_and_decodes_unicode(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (dir, _store) = install_globals(cx);
  let text = format!(
    "[Go to the second](#caf%C3%A9-guide-2)\n\n# Café Guide\n\n# Café Guide-1\n\n{}\n# Café *Guide*!\n\n{}",
    paragraphs(),
    paragraphs()
  );
  let (view, cx) = open(cx, &dir.path().join("book.md"), &text);
  let link = at(&view, 4, cx);
  cx.simulate_click(link, Modifiers::default());
  assert_eq!(top_line(&view, cx), "# Café *Guide*!");
  assert!(!view.read_with(cx, |view, _| view.has_editor()));
  follow(&view, "#missing", cx);
  assert!(view.read_with(cx, |view, _| view.notice().unwrap().contains("missing")));
  follow(&view, "missing.md", cx);
  assert!(view.read_with(cx, |view, _| view.notice().unwrap().contains("missing.md")));
}

#[gpui_kit::test]
fn markdown_links_open_then_reuse_the_window_at_the_requested_fragment(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (dir, _store) = install_globals(cx);
  let target = dir.path().join("Other Book.md");
  fs::write(&target, paragraphs()).unwrap();
  let (view, cx) = open(cx, &dir.path().join("index.md"), "# Contents");
  follow(&view, "Other%20Book.md#section-40", cx);
  let window = cx
    .windows()
    .into_iter()
    .find(|handle| handle.window_id() != cx.window_handle().window_id())
    .unwrap();
  let heading = |cx: &mut VisualTestContext| {
    cx.cx.update(|cx| {
      window
        .update(cx, |_, window, cx| {
          window.draw(cx).clear(cx);
          window.simulate_next_frame(cx);
          window.draw(cx).clear(cx);
          let view = window.root::<DocumentView>().flatten().unwrap();
          let view = view.read(cx);
          let offset = view.reading_position(cx).unwrap();
          let text = view.snapshot(cx).unwrap().text.to_string();
          let start = text.get(..offset).unwrap().rfind('\n').map_or(0, |i| i + 1);
          text.get(start..).unwrap().lines().next().unwrap().to_owned()
        })
        .unwrap()
    })
  };
  assert_eq!(heading(cx), "## Section 40");
  let url = url::Url::from_file_path(target).unwrap();
  follow(&view, &format!("{url}#section-90"), cx);
  assert_eq!(cx.windows().len(), 2);
  assert_eq!(heading(cx), "## Section 90");
}

#[gpui_kit::test]
fn heading_picker_uses_the_reading_position_or_caret_and_ignores_fences(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (dir, _store) = install_globals(cx);
  let text = format!("---\ntitle: Contents\n---\n\n```md\n# Section 42\n```\n\n{}", paragraphs());
  let (view, cx) = open(cx, &dir.path().join("book.md"), &text);
  paint(cx);
  cx.dispatch_action(GoToHeading);
  cx.run_until_parked();
  assert!(view.read_with(cx, |view, _| matches!(view.overlay, Some(Overlay::Heading(_)))));
  cx.simulate_input("Section 42");
  cx.simulate_keystrokes("enter");
  assert_eq!(top_line(&view, cx), "## Section 42");
  cx.dispatch_action(GoToHeading);
  cx.run_until_parked();
  cx.simulate_keystrokes("down enter");
  assert_eq!(top_line(&view, cx), "## Section 43");
  cx.dispatch_action(ToggleMode);
  let editor = view.read_with(cx, |view, _| view.editor.clone().unwrap());
  let start = text.find("Text of section 21.").unwrap();
  cx.update(|_, cx| editor.update(cx, |editor, cx| editor.set_selected_range(start..start, cx)));
  cx.dispatch_action(GoToHeading);
  cx.run_until_parked();
  cx.simulate_keystrokes("down enter");
  assert_eq!(top_line(&view, cx), "## Section 22");
  assert_eq!(
    editor.read_with(cx, |editor, _| editor.cursor()),
    text.find("## Section 22").unwrap()
  );
}

#[gpui_kit::test]
fn frontmatter_and_alert_markers_are_not_document_headings_or_quote_text(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (dir, _store) = install_globals(cx);
  let mut text = String::from("---\ntitle: Notes\n---\n\n# Reading\n\n");
  for kind in ["NOTE", "TIP", "IMPORTANT", "WARNING", "CAUTION"] {
    use std::fmt::Write as _;
    writeln!(text, "> [!{kind}]\n> Message {kind}\n").unwrap();
  }
  let (view, cx) = open(cx, &dir.path().join("alerts.md"), &text);
  paint(cx);
  let rendered = view.read_with(cx, |view, cx| view.preview.as_ref().unwrap().read(cx).rendered_text());
  assert!(!rendered.as_str().contains("---"));
  assert!(!rendered.as_str().contains("[!"));
  assert_eq!(rendered.as_str().matches("Message").count(), 5);
  assert!(rendered.as_str().contains("Notes"));
}

#[gpui_kit::test]
fn task_click_changes_one_marker_and_undo_restores_it(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (dir, _store) = install_globals(cx);
  let text = "# Café\n\n- [ ] Bring milk\n- [x] Order coffee\n";
  let path = dir.path().join("list.md");
  let (view, cx) = open(cx, &path, text);
  cx.dispatch_action(ToggleMode);
  let editor = view.read_with(cx, |view, _| view.editor.clone().unwrap());
  let selections = vec![(2..7, true), (text.len()..text.len(), false)];
  cx.update(|_, cx| editor.update(cx, |editor, cx| editor.set_selections(selections.clone(), cx)));
  cx.dispatch_action(ToggleMode);
  let checkbox = at(&view, text.find("Bring").unwrap(), cx) - point(px(15.), px(0.));
  cx.simulate_click(checkbox, Modifiers::default());
  cx.run_until_parked();
  assert_eq!(
    view.read_with(cx, |view, cx| view.snapshot(cx).unwrap().text.to_string()),
    text.replace("[ ]", "[x]")
  );
  assert!(view.read_with(cx, |view, _| view.is_dirty()));
  assert_eq!(fs::read_to_string(path).unwrap(), text);
  cx.dispatch_action(ToggleMode);
  cx.dispatch_action(Undo);
  assert_eq!(view.read_with(cx, |view, cx| view.snapshot(cx).unwrap().text.to_string()), text);
  assert!(!view.read_with(cx, |view, _| view.is_dirty()));
  assert_eq!(editor.read_with(cx, |editor, _| editor.selections()), selections);
  cx.simulate_keystrokes("secondary-shift-z");
  assert_eq!(editor.read_with(cx, |editor, _| editor.selections()), selections);
  assert_eq!(
    editor.read_with(cx, |editor, _| editor.text().to_string()),
    text.replace("[ ]", "[x]")
  );
}

#[gpui_kit::test]
fn failed_image_load_retries_when_the_document_reloads(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (dir, _store) = install_globals(cx);
  let path = dir.path().join("readme.md");
  let (view, cx) = open(cx, &path, "![Mug](cup.png)");
  let image = Resource::Uri("cup.png".into());
  paint(cx);
  assert!(matches!(load_image(&view, image.clone(), cx), Some(Err(_))));
  assert!(view.read_with(cx, |view, cx| view.image_cache.read(cx).problem().is_some()));
  fs::write(dir.path().join("cup.png"), png(20, 10)).unwrap();
  fs::write(&path, "# A photo\n\n![Mug](cup.png)").unwrap();
  changed(&view, cx);
  paint(cx);
  assert!(matches!(load_image(&view, image, cx), Some(Ok(_))));
  assert!(view.read_with(cx, |view, cx| view.image_cache.read(cx).problem().is_none()));
}

#[gpui_kit::test]
fn centered_image_rows_honor_dimensions_and_link_targets(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (dir, _store) = install_globals(cx);
  fs::write(dir.path().join("cup.png"), png(20, 10)).unwrap();
  let path = dir.path().join("readme.md");
  let text =
    "<p align=\"center\"><a href=\"#nowhere\"><img src=\"cup.png\" alt=\"Cup\" width=\"80\" height=\"40\"></a></p>";
  let (view, cx) = open(cx, &path, text);
  paint(cx);
  let center = cx.update(|window, _| window.viewport_size().width / 2.);
  let bounds = cx.debug_bounds("centered-image").unwrap();
  assert!((bounds.center().x - center).abs() < px(1.));
  assert_eq!(bounds.size, gpui_kit::size(px(80.), px(40.)));
  cx.simulate_click(bounds.center(), Modifiers::default());
  cx.run_until_parked();
  assert!(view.read_with(cx, |view, _| view.notice().unwrap().contains("nowhere")));
  fs::write(&path, "<p align=\"center\"><img src=\"cup.png\" alt=\"Cup\"></p>").unwrap();
  changed(&view, cx);
  paint(cx);
  let bounds = cx.debug_bounds("centered-image").unwrap();
  assert!((bounds.center().x - center).abs() < px(1.));
  assert_eq!(bounds.size, gpui_kit::size(px(20.), px(10.)));
  fs::write(&path, "<div align=\"center\">\n\n![Cup](cup.png)\n\n</div>").unwrap();
  changed(&view, cx);
  paint(cx);
  let bounds = cx.debug_bounds("centered-image").unwrap();
  assert!((bounds.center().x - center).abs() < px(1.));
  assert_eq!(bounds.size.width, px(20.));
}

#[gpui_kit::test]
fn text_zoom_changes_both_surfaces_across_windows_and_resets(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (dir, _store) = install_globals(cx);
  let mut other = cx.clone();
  let (editor_view, editor_cx) = open(cx, &dir.path().join("edit.txt"), "text");
  let (preview, preview_cx) = open(&mut other, &dir.path().join("read.md"), "# Notes\n\nSecond paragraph");
  let height = |cx: &mut VisualTestContext| {
    paint(cx);
    editor_view.read_with(cx, |view, cx| view.editor.as_ref().unwrap().read(cx).line_height().unwrap())
  };
  let original = height(editor_cx);
  let body = at(&preview, 11, preview_cx).y;
  preview_cx.dispatch_action(ZoomIn);
  assert!(height(editor_cx) > original);
  assert!(at(&preview, 11, preview_cx).y > body);
  assert!(preview.read_with(preview_cx, DocumentView::shows_status_bar));
  editor_cx.dispatch_action(ActualSize);
  assert_eq!(height(editor_cx), original);
  editor_cx.dispatch_action(ZoomOut);
  assert!(height(editor_cx) < original);
  preview_cx.dispatch_action(ZoomToFit);
  assert_eq!(height(editor_cx), original);
  assert!(!preview.read_with(preview_cx, DocumentView::shows_status_bar));
}

#[gpui_kit::test]
fn prose_wraps_while_code_follows_live_settings(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (dir, _store) = install_globals(cx);
  let text = "read a long line ".repeat(100);
  let mut other = cx.clone();
  let (code, code_cx) = open(cx, &dir.path().join("code.rs"), &text);
  let (prose, prose_cx) = open(&mut other, &dir.path().join("read.txt"), &text);
  let rows = |view: &Entity<DocumentView>, cx: &mut VisualTestContext| {
    paint(cx);
    view.read_with(cx, |view, cx| {
      view.editor.as_ref().unwrap().read(cx).display_map().wrap_row_count()
    })
  };
  assert!(rows(&prose, prose_cx) > 1);
  assert_eq!(rows(&code, code_cx), 1);
  prose_cx.update(|_, cx| SettingsStore::update(cx, |s| s.wrap_code = true));
  assert!(rows(&code, code_cx) > 1);
  prose_cx.update(|_, cx| SettingsStore::update(cx, |s| s.wrap_code = false));
  assert_eq!(rows(&code, code_cx), 1);
  assert!(rows(&prose, prose_cx) > 1);
}

#[gpui_kit::test]
fn tab_uses_detected_indent_and_literal_tabs_for_make_and_go(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (dir, _store) = install_globals(cx);
  for (name, expected) in [("Makefile", "\t"), ("run.go", "\t"), ("file.rs", "    ")] {
    let (view, cx) = open(cx, &dir.path().join(name), "outer\n    inner\n        nested\n    again");
    cx.dispatch_action(Indent);
    let result = view.read_with(cx, |view, cx| view.snapshot(cx).unwrap().text.to_string());
    assert!(result.starts_with(&format!("{expected}outer")), "{name}: {result:?}");
  }
}

#[gpui_kit::test]
fn copying_a_code_block_does_not_copy_the_fences_or_language(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (dir, _store) = install_globals(cx);
  let (_view, cx) = open(cx, &dir.path().join("sample.md"), "```rust\nfn sample() {}\n```\n");
  paint(cx);
  let copy = cx.debug_bounds("copy-code").unwrap();
  cx.simulate_click(copy.center(), Modifiers::default());
  let text = cx.read_from_clipboard().unwrap().text().unwrap();
  assert_eq!(text, "fn sample() {}");
}

#[gpui_kit::test]
fn local_links_never_hand_unreadable_targets_to_another_app(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (dir, _store) = install_globals(cx);
  let openings = cx.update(crate::handoff::record_openings);
  let (view, cx) = open(cx, &dir.path().join("readme.md"), "[Read](tool.exe)");
  let files: &[(&str, &[u8])] = &[
    ("tool.exe", b"MZ\0\xff"),
    ("app", b"\x7fELF\0\xff"),
    ("broken.txt", b"notes\xff"),
  ];
  for (name, data) in files {
    fs::write(dir.path().join(name), data).unwrap();
  }
  for (name, limit) in [
    ("large.png", openit_core::document::MAX_IMAGE_BYTES),
    ("large.pdf", openit_core::document::MAX_PDF_BYTES),
  ] {
    fs::File::create(dir.path().join(name)).unwrap().set_len(limit + 1).unwrap();
  }
  for reuse_empty in [false, true] {
    if reuse_empty {
      cx.cx.update(|cx| crate::window::open_empty_window(cx).detach());
      cx.run_until_parked();
    }
    for name in ["tool.exe", "app", "broken.txt", "large.png", "large.pdf"] {
      let path = dir.path().join(name);
      if reuse_empty {
        follow(&view, url::Url::from_file_path(&path).unwrap().as_str(), cx);
      } else if name == "tool.exe" {
        let label = at(&view, 2, cx);
        cx.simulate_click(label, Modifiers::default());
        cx.run_until_parked();
      } else {
        follow(&view, name, cx);
      }
      assert!(openings.lock().unwrap().is_empty(), "{name} was handed off");
      assert_eq!(
        view.read_with(cx, |view, _| view.notice.as_ref().and_then(|notice| notice.path.clone())),
        Some(path.canonicalize().unwrap())
      );
    }
  }
}

#[gpui_kit::test]
fn folder_link_offers_to_reveal_the_folder(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (dir, _store) = install_globals(cx);
  let folder = dir.path().join("src");
  fs::create_dir(&folder).unwrap();
  let (view, cx) = open(cx, &dir.path().join("readme.md"), "[Sources](./src/)");
  follow(&view, "./src/", cx);
  view.read_with(cx, |view, _| {
    let notice = view.notice.as_ref().unwrap();
    assert!(notice.message.contains("folder"));
    assert_eq!(
      notice.path.as_deref().unwrap().canonicalize().unwrap(),
      folder.canonicalize().unwrap()
    );
  });
}

#[gpui_kit::test]
fn deleting_a_broken_image_removes_the_failure_from_preview(cx: &mut TestAppContext) {
  cx.update(gpui_kit::init);
  let (dir, _store) = install_globals(cx);
  let (view, cx) = open(cx, &dir.path().join("readme.md"), "![Missing](absent.png)");
  paint(cx);
  assert!(view.read_with(cx, |view, cx| view.image_cache.read(cx).problem().is_some()));
  cx.dispatch_action(ToggleMode);
  cx.dispatch_action(gpui_kit::component::input::SelectAll);
  cx.simulate_input("# No picture");
  cx.dispatch_action(ToggleMode);
  paint(cx);
  assert!(view.read_with(cx, |view, cx| view.image_cache.read(cx).problem().is_none()));
  assert!(!view.read_with(cx, DocumentView::shows_status_bar));
}
