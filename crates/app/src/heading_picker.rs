//! Jump to a heading: a transient list over a Markdown document or a PDF,
//! opened and dismissed like Go to File.

use gpui_kit::base::actions::Cancel;
use gpui_kit::component::IndexPath;
use gpui_kit::component::command::{CommandItem, CommandState};
use gpui_kit::prelude::*;
use gpui_kit::{Context, Entity, EventEmitter, IntoElement, Render, SharedString, Window, div, px};

use crate::status_pickers::{overlay_frame, picker_command, render_picker};
use crate::theme::ActivePalette;

/// One heading, in document order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Heading {
  /// Nesting depth, 0 for the outermost.
  pub(crate) depth: usize,
  pub(crate) title: SharedString,
}

/// What the picker asks its window to do.
pub(crate) enum HeadingPickerEvent {
  /// Go to the heading at this position in the list the picker was given.
  Pick(usize),
  Close,
}

/// The list of headings.
pub(crate) struct HeadingPicker {
  state: Entity<CommandState>,
  headings: Vec<Heading>,
  current: Option<usize>,
}

impl EventEmitter<HeadingPickerEvent> for HeadingPicker {}

impl HeadingPicker {
  /// List `headings` with `current`, the one being read, selected.
  pub(crate) fn new(
    headings: Vec<Heading>,
    current: Option<usize>,
    window: &mut Window,
    cx: &mut Context<Self>,
  ) -> Self {
    let state = cx.new(|cx| CommandState::new(window, cx));
    state.update(cx, |state, cx| state.focus(window, cx));
    Self { state, headings, current }
  }

  /// Move focus to the search field.
  pub(crate) fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
    self.state.update(cx, |state, cx| state.focus(window, cx));
  }
}

impl Render for HeadingPicker {
  fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
    let palette = cx.global::<ActivePalette>().0;
    let on_confirm = cx.entity().downgrade();
    let items = self.headings.iter().enumerate().map(|(index, heading)| {
      let indent = f32::from(u8::try_from(heading.depth.min(6)).unwrap_or(6)) * 14.0;
      let title = heading.title.clone();
      CommandItem::new()
        .label(title.clone())
        .checked(self.current == Some(index))
        .child(move |_, _| div().flex_1().pl(px(indent)).min_w_0().truncate().child(title.clone()))
    });
    let command = picker_command(&self.state, "Go to a heading...", &palette)
      .items(items)
      .on_confirm(move |index, _, cx| {
        let _ = on_confirm.update(cx, |_, cx| cx.emit(HeadingPickerEvent::Pick(index.row)));
      });
    let command = render_picker(command, &self.state, self.current.map(IndexPath::new), window, cx);
    overlay_frame(
      "heading-picker-backdrop",
      &palette,
      cx.listener(|_, _, _, cx| cx.emit(HeadingPickerEvent::Close)),
      move |panel| panel.child(command),
    )
    .capture_action(cx.listener(|_, _: &Cancel, _, cx| cx.emit(HeadingPickerEvent::Close)))
  }
}

#[cfg(test)]
mod tests {
  use super::{Heading, HeadingPicker, HeadingPickerEvent};
  use gpui_kit::TestAppContext;
  use std::{cell::Cell, rc::Rc};

  #[gpui_kit::test]
  fn a_query_keeps_the_positions_of_the_full_list(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = crate::document_view::tests::install_globals(cx);
    let heading = |depth, title: &'static str| Heading { depth, title: title.into() };
    let headings = vec![heading(0, "Install"), heading(1, "Linux"), heading(0, "Uninstall")];
    let (picker, cx) = cx.add_window_view(|window, cx| HeadingPicker::new(headings, Some(1), window, cx));
    let destination = Rc::new(Cell::new(None));
    let result = Rc::clone(&destination);
    let _subscription = cx.update(|_, cx| {
      cx.subscribe(&picker, move |_, event, _| {
        if let HeadingPickerEvent::Pick(index) = event {
          result.set(Some(*index));
        }
      })
    });
    cx.simulate_input(" INSTALL ");
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    assert_eq!(destination.get(), Some(2));
  }
}
