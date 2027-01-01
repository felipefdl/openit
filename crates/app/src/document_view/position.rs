//! Keep the passage at the top independent of the editor's selections. Both
//! surfaces expose UTF-8 source offsets, even for a soft-wrapped paragraph.
use super::{DocumentView, Mode, PREVIEW_SPACER};
use crate::session::SourceEdit;
use gpui_kit::component::input::EditorState;
use gpui_kit::component::text::{CaretAffinity, RenderedText, TextViewState};
use gpui_kit::{App, Context, Entity, ListOffset, WeakEntity, Window, point, px};
use ropey::Rope;

/// Frames to wait for a revealed passage to paint. A reload resets the list,
/// so the reveal takes a few frames; a passage that renders nothing never paints.
const SETTLE_FRAMES: u8 = 12;

fn preview_top(state: &TextViewState) -> Option<usize> {
  let viewport = state.list_state().viewport_bounds();
  let hit = state.source_offset_for_point(viewport.origin + point(px(1.), px(1.)))?;
  Some(hit.offset())
}

fn editor_top(state: &EditorState) -> Option<usize> {
  let bounds = state.text_bounds()?;
  let (offset, _) = state.index_for_mouse_position(bounds.origin + point(state.line_number_width(), px(0.)));
  Some(offset)
}

impl DocumentView {
  pub(super) fn reading_position(&self, cx: &App) -> Option<usize> {
    self.pending_top.or(self.settling_top).or_else(|| match self.mode {
      Mode::Preview => preview_top(self.preview.as_ref()?.read(cx)),
      Mode::Edit => editor_top(self.editor.as_ref()?.read(cx)),
    })
  }

  pub(crate) fn replace_at_position(
    &mut self,
    text: &str,
    edit: SourceEdit,
    window: &mut Window,
    cx: &mut Context<Self>,
  ) {
    let relocate = |offset| text.floor_char_boundary(edit.relocate(offset));
    self.pending_top = self.reading_position(cx).map(relocate);
    self.pending_cursor = self.pending_cursor.map(relocate);
    self.session.suppress_next_change = self.editor.is_some();
    if let Some(editor) = &self.editor {
      editor.update(cx, |state, cx| {
        let scroll = state.scroll_offset();
        let mut selections = state.selections();
        for (range, _) in &mut selections {
          *range = relocate(range.start)..relocate(range.end);
        }
        // Redo must restore the relocated selections, not replace_all's temporary caret at byte zero.
        state.begin_undo_group();
        state.replace_all(text, window, cx);
        state.set_tab_size(super::typography::indentation(self.language(), text), cx);
        state.set_selections(selections, cx);
        state.end_undo_group();
        state.set_scroll_offset(scroll, cx);
      });
    } else {
      self.initial_text = Some(Rope::from(text));
    }
    self.session.saved_text = self.buffer_text(cx);
    self.preview_revision = None;
  }

  /// Wait for the new width's wrap map and line height. Scrolling to an
  /// offset, rather than moving the cursor, keeps the undo and selection state.
  pub(super) fn restore_editor_top(&mut self, window: &Window, cx: &Context<Self>) {
    let Some(offset) = self.pending_top.take() else {
      return;
    };
    let revision = self.session.revision;
    let view = cx.weak_entity();
    window.on_next_frame(move |_, cx| {
      let _ = view.update(cx, |view, cx| {
        if !view.shows_editor() || view.session.revision != revision {
          return;
        }
        if let Some(editor) = &view.editor {
          editor.update(cx, |state, cx| {
            let Some(height) = state.line_height() else {
              return;
            };
            let row = state.display_map().offset_to_display_row(offset.min(state.text().len()), false);
            let y = f64::from(u32::try_from(row).unwrap_or(u32::MAX)) * f64::from(f32::from(height));
            state.set_scroll_y_f64(-y, cx);
          });
        }
      });
    });
  }

  /// A large preview parses asynchronously. Reveal only against the matching
  /// source, then align the painted row after the virtual list has laid it out.
  pub(super) fn restore_preview_top(
    &mut self,
    preview: &Entity<TextViewState>,
    window: &Window,
    cx: &mut Context<Self>,
  ) {
    let Some(offset) = self.pending_top else {
      return;
    };
    let rendered = preview.read(cx).rendered_text();
    let Some(source) = rendered.source().strip_suffix(PREVIEW_SPACER) else {
      return;
    };
    if self.preview_revision != Some(self.session.revision) || preview.read(cx).is_parsing() {
      return;
    }
    self.pending_top = None;
    let offset = source.floor_char_boundary(offset);
    let list = preview.read(cx).list_state().clone();
    if offset == 0 {
      list.scroll_to(ListOffset { item_ix: 0, offset_in_item: px(0.) });
      return;
    }
    let Some(range) = rendered.range_for_source(offset..source.len()) else {
      list.scroll_to_end();
      return;
    };
    preview.update(cx, |state, cx| {
      if let Err(error) = state.reveal_range(range.start..range.start, cx) {
        tracing::warn!(%error, "could not reveal the reading position");
      }
    });
    self.settling_top = Some(offset);
    settle_preview_top(cx.weak_entity(), rendered, offset, SETTLE_FRAMES, window);
  }

  /// Put the passage at the top once it has painted. Returns whether another
  /// frame is needed.
  fn align_preview_top(&self, rendered: &RenderedText, offset: usize, cx: &mut App) -> bool {
    let (Mode::Preview, Some(preview)) = (self.mode, &self.preview) else {
      return false;
    };
    preview.update(cx, |state, cx| {
      if state.rendered_text() != *rendered {
        return false;
      }
      cx.notify();
      let Some(passage) = state.bounds_for_source_offset(offset, CaretAffinity::Downstream) else {
        return true;
      };
      // Rows below the passage may not be measured, so a pixel distance
      // could overshoot. An offset in its own row cannot.
      let list = state.list_state();
      let row = (list.logical_scroll_top().item_ix..list.item_count())
        .map_while(|index| Some((index, list.bounds_for_item(index)?)))
        .find(|(_, bounds)| bounds.bottom() > passage.top());
      let Some((item_ix, bounds)) = row else {
        return true;
      };
      let offset_in_item = (passage.top() - bounds.top()).max(px(0.));
      list.scroll_to(ListOffset { item_ix, offset_in_item });
      false
    })
  }
}

fn settle_preview_top(
  view: WeakEntity<DocumentView>,
  rendered: RenderedText,
  offset: usize,
  frames: u8,
  window: &Window,
) {
  window.on_next_frame(move |window, cx| {
    let again = view.update(cx, |view, cx| {
      let again = frames > 1 && view.align_preview_top(&rendered, offset, cx);
      if !again {
        view.settling_top = None;
      }
      again
    });
    if again.unwrap_or(false) {
      settle_preview_top(view, rendered, offset, frames - 1, window);
    }
  });
}
