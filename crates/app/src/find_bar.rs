//! The find bar: a query field, a match count, for PDFs the results list, and
//! for the editor a case toggle and a replace row.

use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState, MoveDown, MoveUp};
use gpui_kit::prelude::{FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _};
use gpui_kit::{
  AppContext as _, Context, Entity, EventEmitter, FontWeight, HighlightStyle, IntoElement, ParentElement, Pixels,
  Render, ScrollStrategy, SharedString, Styled, StyledText, Subscription, Task, UniformListScrollHandle, Window, div,
  px, uniform_list,
};
use openit_core::pdf_text::Match;

use crate::actions::{NextMatch, PreviousMatch, ReplaceAllMatches, ReplaceMatch};
use crate::theme::{ActivePalette, hsla, overlay_border};
use crate::title_bar::toolbar_button;
use gpui_kit::component::{Icon, IconName};

/// Rows of the results list shown at once before it scrolls.
const MAX_RESULT_ROWS: usize = 8;
/// Fixed height of one result row, so the list always ends on a whole row.
const ROW_HEIGHT: f32 = 28.;
const RESULT_FONT_SIZE: f32 = 13.;
/// Fixed height of the query row.
const HEADER_HEIGHT: f32 = 48.;
/// Fixed height of the editor's replace row.
const REPLACE_ROW_HEIGHT: f32 = 40.;
/// Space kept between the card and the document edges around it.
const CARD_MARGIN: f32 = 8.;
/// gpui-kit's Replace shortcut, shown on the replace toggle.
#[cfg(target_os = "macos")]
const REPLACE_SHORTCUT: &str = "cmd-shift-f";
#[cfg(not(target_os = "macos"))]
const REPLACE_SHORTCUT: &str = "ctrl-h";
/// The card's widest size, so it reads as a panel rather than a band across the window.
const CARD_MAX_WIDTH: f32 = 640.;
/// The corner card's width over text, where it should cover as little as it can.
const CORNER_WIDTH: f32 = 440.;
/// Room kept at the right of the corner card for the document's scrollbar.
const SCROLLBAR_GUTTER: f32 = 12.;
/// How long after the last keystroke the query is searched.
pub(crate) const DEBOUNCE_MS: u64 = 100;

/// What the find bar decided.
pub enum FindBarEvent {
  /// The query changed.
  QueryChanged(String),
  /// Make this match the current one.
  Pick(usize),
  /// Dismissed.
  Close,
  /// The editor's case toggle changed; read it with [`FindBar::case_sensitive`].
  CaseToggled,
  /// The replace row opened or closed, so the bar's height changed.
  ReplaceToggled,
  /// Replace the current match with this text.
  Replace(String),
  /// Replace every match with this text.
  ReplaceAll(String),
}

/// The editor's extra controls.
struct Editing {
  replacement: Entity<InputState>,
  replace_open: bool,
  case_sensitive: bool,
}

/// The bar over the document: query, count, and one row per PDF match.
pub struct FindBar {
  input: Entity<InputState>,
  /// Rows of the results list. Only the PDF reader fills it.
  matches: Arc<[Match]>,
  results_scroll: UniformListScrollHandle,
  total: usize,
  current: Option<usize>,
  notice: Option<SharedString>,
  query_task: Option<Task<()>>,
  /// Present only in the editor, which can replace and match case.
  editing: Option<Editing>,
  /// Sits compact in the top-right corner instead of centered and wide.
  corner: bool,
  _subscription: Subscription,
}

impl EventEmitter<FindBarEvent> for FindBar {}

impl FindBar {
  /// Open the bar with the field focused.
  pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
    let input = cx.new(|cx| InputState::new(window, cx).placeholder("Find"));
    input.update(cx, |state, cx| state.focus(window, cx));
    let subscription = cx.subscribe(&input, |this, input, event: &InputEvent, cx| match event {
      InputEvent::Change => {
        this.set_notice(None, cx);
        let query = input.read(cx).value().to_string();
        // The PDF reader debounces the search itself, so it can invalidate
        // stale results and report indexing or searching immediately.
        if !this.corner && this.editing.is_none() {
          cx.emit(FindBarEvent::QueryChanged(query));
          return;
        }
        this.query_task = Some(cx.spawn(async move |this, cx| {
          cx.background_executor().timer(Duration::from_millis(DEBOUNCE_MS)).await;
          let _ = this.update(cx, |_, cx| cx.emit(FindBarEvent::QueryChanged(query)));
        }));
      },
      // Enter is bound to NextMatch on this key context, so the field ignores it.
      InputEvent::PressEnter { .. } | InputEvent::Focus | InputEvent::Blur => {},
    });
    Self {
      input,
      matches: Arc::from([]),
      results_scroll: UniformListScrollHandle::new(),
      total: 0,
      current: None,
      notice: None,
      query_task: None,
      editing: None,
      corner: false,
      _subscription: subscription,
    }
  }

  /// Put the bar in the top-right corner at a compact width, the place it covers
  /// least of a text document. The PDF reader keeps the wide centered card for
  /// its results list.
  #[must_use]
  pub const fn in_corner(mut self) -> Self {
    self.corner = true;
    self
  }

  /// Focus the preview search and select the query for immediate replacement.
  pub(crate) fn for_preview(query: &str, window: &mut Window, cx: &mut Context<Self>) -> Self {
    let bar = Self::new(window, cx).in_corner();
    if !query.is_empty() {
      bar.input.update(cx, |state, cx| {
        state.set_value(query.to_owned(), window, cx);
        state.select_all(window, cx);
      });
    }
    bar
  }

  /// Open the bar for the editor: `query` prefilled and selected, the case
  /// toggle off, and the replace row open when `replace` is set. The caller
  /// searches for `query` itself; prefilling emits no [`FindBarEvent::QueryChanged`].
  pub fn for_editor(query: &str, replace: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
    let mut bar = Self::for_preview(query, window, cx);
    let replacement = cx.new(|cx| InputState::new(window, cx).placeholder("Replace"));
    bar.editing = Some(Editing {
      replacement,
      replace_open: replace,
      case_sensitive: false,
    });
    bar
  }

  /// Move focus to the field.
  pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
    self.input.update(cx, |state, cx| state.focus(window, cx));
  }

  /// The query as typed.
  pub fn query(&self, cx: &gpui_kit::App) -> String {
    self.input.read(cx).value().to_string()
  }

  /// Whether the editor's case toggle asks for exact case.
  pub fn case_sensitive(&self) -> bool {
    self.editing.as_ref().is_some_and(|editing| editing.case_sensitive)
  }

  /// Open the replace row and focus its field. Only the editor has one.
  pub fn open_replace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    let Some(editing) = self.editing.as_mut() else {
      return;
    };
    let opened = !editing.replace_open;
    editing.replace_open = true;
    editing.replacement.update(cx, |state, cx| state.focus(window, cx));
    if opened {
      cx.emit(FindBarEvent::ReplaceToggled);
    }
    cx.notify();
  }

  fn toggle_replace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    let Some(editing) = self.editing.as_mut() else {
      return;
    };
    editing.replace_open = !editing.replace_open;
    if editing.replace_open {
      editing.replacement.update(cx, |state, cx| state.focus(window, cx));
    } else {
      self.input.update(cx, |state, cx| state.focus(window, cx));
    }
    cx.emit(FindBarEvent::ReplaceToggled);
    cx.notify();
  }

  pub(crate) fn toggle_case(&mut self, cx: &mut Context<Self>) {
    let Some(editing) = self.editing.as_mut() else {
      return;
    };
    editing.case_sensitive = !editing.case_sensitive;
    cx.emit(FindBarEvent::CaseToggled);
    cx.notify();
  }

  fn replacement(&self, cx: &gpui_kit::App) -> Option<String> {
    let editing = self.editing.as_ref().filter(|editing| editing.replace_open)?;
    Some(editing.replacement.read(cx).value().to_string())
  }

  /// The space the bar takes now: [`panel_height`] for its results, plus the
  /// replace row while it is open.
  pub fn height(&self) -> f32 {
    let replace = self.editing.as_ref().is_some_and(|editing| editing.replace_open);
    panel_height(self.matches.len()) + if replace { REPLACE_ROW_HEIGHT + 1. } else { 0. }
  }

  /// Show a message in place of the count until the query or results change.
  pub fn set_notice(&mut self, notice: Option<SharedString>, cx: &mut Context<Self>) {
    if self.notice != notice {
      self.notice = notice;
      cx.notify();
    }
  }

  /// Replace the results list and the current match.
  pub fn set_results(&mut self, matches: Arc<[Match]>, current: Option<usize>, cx: &mut Context<Self>) {
    self.notice = None;
    self.total = matches.len();
    self.matches = matches;
    self.current = current;
    if let Some(index) = current {
      self.results_scroll.scroll_to_item(index, ScrollStrategy::Nearest);
    }
    cx.notify();
  }

  /// Replace the match count and the current match, with no results list.
  pub fn set_count(&mut self, total: usize, current: Option<usize>, cx: &mut Context<Self>) {
    if self.total == total && self.current == current {
      return;
    }
    self.notice = None;
    self.total = total;
    self.current = current;
    cx.notify();
  }
}

/// `"3 of 41"`, `"No matches"`, or nothing while the query is empty.
#[must_use]
pub fn count_label(total: usize, current: Option<usize>, query_empty: bool) -> String {
  if query_empty {
    return String::new();
  }
  if total == 0 {
    return "No matches".to_owned();
  }
  let position = current.unwrap_or(0).saturating_add(1);
  format!("{position} of {total}")
}

/// Fit the highlighted passage to the remaining space after the page number.
fn result_text(hit: &Match, label: &str, width: Pixels, window: &Window) -> SharedString {
  let style = window.text_style();
  let size = px(RESULT_FONT_SIZE);
  let measure = |text: &str| {
    window
      .text_system()
      .layout_line(text, size, &[style.to_run(text.len())], None)
      .width
  };
  // Two px_3 insets plus gap_2.
  let available = width - measure(label).max(px(52.)) - window.rem_size() * 2.;
  let mut bold = style.to_run(hit.highlight.len());
  bold.font.weight = FontWeight::BOLD;
  let runs = [
    style.to_run(hit.highlight.start),
    bold,
    style.to_run(hit.context.len().saturating_sub(hit.highlight.end)),
  ];
  let layout = window.text_system().layout_line(hit.context.as_str(), size, &runs, None);
  if layout.width <= available {
    return SharedString::from(hit.context.as_str());
  }
  let end = layout.index_for_x(available - measure("...")).unwrap_or(hit.context.len());
  cut_result(&hit.context, hit.highlight.end, end).into()
}

fn cut_result(text: &str, match_end: usize, limit: usize) -> String {
  let end = text
    .char_indices()
    .rfind(|(index, ch)| *index <= limit && ch.is_whitespace())
    .map_or(match_end, |(index, _)| index);
  let words = text.get(..end.max(match_end)).unwrap_or(text);
  format!("{}...", words.trim_end())
}

impl FindBar {
  /// One fixed-height row per visible match.
  fn result_rows(
    &self,
    range: Range<usize>,
    palette: &openit_core::theme::UiPalette,
    window: &Window,
    cx: &Context<Self>,
  ) -> Vec<gpui_kit::Stateful<gpui_kit::Div>> {
    let muted = hsla(palette.muted_foreground);
    let current = self.current;
    let width = self
      .results_scroll
      .0
      .borrow()
      .last_item_size
      .map_or(px(CARD_MAX_WIDTH), |size| size.item.width);
    range
      .filter_map(|index| self.matches.get(index).map(|hit| (index, hit)))
      .map(|(index, hit)| {
        let selected = current == Some(index);
        let label = format!("p. {} · {}", hit.start.page.saturating_add(1), index.saturating_add(1));
        let text = result_text(hit, &label, width, window);
        div()
          .id(("find-row", index))
          .role(gpui_kit::Role::ListBoxOption)
          .aria_label(format!(
            "Match {}, page {}: {}",
            index.saturating_add(1),
            hit.start.page.saturating_add(1),
            hit.context
          ))
          .flex()
          .w_full()
          .items_center()
          .gap_2()
          .px_3()
          .h(px(ROW_HEIGHT))
          .flex_shrink_0()
          .cursor_pointer()
          .when(selected, |row| row.bg(hsla(palette.list_active)))
          .hover(|row| row.bg(hsla(palette.list_hover)))
          .child(div().flex_shrink_0().min_w(px(52.)).text_color(muted).child(label))
          .child(
            div()
              .flex_1()
              .min_w_0()
              .overflow_hidden()
              .text_ellipsis()
              .whitespace_nowrap()
              .child(StyledText::new(text).with_highlights([(
                hit.highlight.clone(),
                HighlightStyle {
                  font_weight: Some(FontWeight::BOLD),
                  ..Default::default()
                },
              )])),
          )
          .on_click(cx.listener(move |_, _, _, cx| cx.emit(FindBarEvent::Pick(index))))
      })
      .collect()
  }
}

impl FindBar {
  /// The active operation or its result, displayed next to the query.
  pub(crate) fn summary(&self, cx: &gpui_kit::App) -> SharedString {
    self.notice.clone().unwrap_or_else(|| {
      let query = self.input.read(cx).value();
      count_label(self.total, self.current, query.trim().is_empty()).into()
    })
  }

  /// The query row: the editor's replace toggle, the field, the editor's case
  /// toggle, previous/next, the count, and Done.
  fn header(&self, palette: &openit_core::theme::UiPalette, cx: &Context<Self>) -> gpui_kit::Div {
    let label = self.summary(cx);
    let toggled = hsla(palette.list_active);
    let editing = self
      .editing
      .as_ref()
      .map(|editing| (editing.replace_open, editing.case_sensitive));
    div()
      .flex()
      .items_center()
      .gap_2()
      .px_3()
      .h(px(HEADER_HEIGHT))
      .when_some(editing, |row, (replace_open, _)| {
        row.child(toggle(
          replace_open,
          toggled,
          toolbar_button(
            "find-toggle-replace",
            Icon::new(IconName::Replace),
            "Toggle Replace",
            Some(REPLACE_SHORTCUT),
            cx,
            cx.listener(|this, _, window, cx| this.toggle_replace(window, cx)),
          ),
        ))
      })
      .child(
        div()
          .flex_1()
          .min_w_0()
          .text_size(px(14.))
          .child(Input::new(&self.input).bordered(false)),
      )
      .when_some(editing, |row, (_, case_sensitive)| {
        row.child(toggle(
          case_sensitive,
          toggled,
          toolbar_button(
            "find-match-case",
            Icon::new(IconName::CaseSensitive),
            "Match Case",
            None,
            cx,
            cx.listener(|this, _, _, cx| this.toggle_case(cx)),
          ),
        ))
      })
      .child(toolbar_button(
        "find-previous",
        Icon::new(IconName::ChevronUp),
        "Previous Match",
        Some("shift-enter"),
        cx,
        |_, window, cx| window.dispatch_action(Box::new(PreviousMatch), cx),
      ))
      .child(toolbar_button(
        "find-next",
        Icon::new(IconName::ChevronDown),
        "Next Match",
        Some("enter"),
        cx,
        |_, window, cx| window.dispatch_action(Box::new(NextMatch), cx),
      ))
      .child(
        div()
          .flex_shrink_0()
          .text_size(px(13.))
          .text_color(hsla(palette.muted_foreground))
          .child(label),
      )
      .child(text_button(
        "find-close",
        "Done",
        palette,
        cx.listener(|_, _, _, cx| cx.emit(FindBarEvent::Close)),
      ))
  }

  /// The editor's replace row, while it is open.
  fn replace_row(&self, palette: &openit_core::theme::UiPalette) -> Option<gpui_kit::Div> {
    let editing = self.editing.as_ref().filter(|editing| editing.replace_open)?;
    Some(
      div()
        .key_context("FindReplace")
        .flex()
        .items_center()
        .gap_2()
        .px_3()
        .h(px(REPLACE_ROW_HEIGHT))
        .border_t_1()
        .border_color(overlay_border(palette))
        .child(
          div()
            .flex_1()
            .min_w_0()
            .text_size(px(14.))
            .child(Input::new(&editing.replacement).bordered(false)),
        )
        .child(text_button("find-replace", "Replace", palette, |_, window, cx| {
          window.dispatch_action(Box::new(ReplaceMatch), cx);
        }))
        .child(text_button("find-replace-all", "Replace All", palette, |_, window, cx| {
          window.dispatch_action(Box::new(ReplaceAllMatches), cx);
        })),
    )
  }
}

impl Render for FindBar {
  fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
    let palette = cx.global::<ActivePalette>().0;
    let border = overlay_border(&palette);
    let rows_len = self.matches.len();
    let max_height = f32::from(window.viewport_size().height)
      .mul_add(0.5, -panel_height(0))
      .max(ROW_HEIGHT);
    let corner = self.corner;
    // A transparent frame that only positions the card: it handles no mouse
    // input, so the margins around the card stay part of the document.
    div()
      .flex()
      .p(px(CARD_MARGIN))
      .map(|frame| {
        if corner {
          frame.justify_end().pr(px(CARD_MARGIN + SCROLLBAR_GUTTER))
        } else {
          frame.justify_center()
        }
      })
      .child(
        div()
          .key_context("FindBar")
          .occlude()
          .flex()
          .flex_col()
          .w_full()
          .max_w(px(if corner { CORNER_WIDTH } else { CARD_MAX_WIDTH }))
          .overflow_hidden()
          .rounded_lg()
          .bg(hsla(palette.sidebar))
          .border_1()
          .border_color(border)
          .shadow_lg()
          .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| cx.stop_propagation())
          // Up and Down in the field walk the matches, like the results list beneath it.
          .capture_action(cx.listener(|_, _: &MoveUp, window, cx| {
            cx.stop_propagation();
            window.dispatch_action(Box::new(PreviousMatch), cx);
          }))
          .capture_action(cx.listener(|_, _: &MoveDown, window, cx| {
            cx.stop_propagation();
            window.dispatch_action(Box::new(NextMatch), cx);
          }))
          .on_action(cx.listener(|this, _: &ReplaceMatch, _, cx| {
            if let Some(replacement) = this.replacement(cx) {
              cx.emit(FindBarEvent::Replace(replacement));
            }
          }))
          .on_action(cx.listener(|this, _: &ReplaceAllMatches, _, cx| {
            if let Some(replacement) = this.replacement(cx) {
              cx.emit(FindBarEvent::ReplaceAll(replacement));
            }
          }))
          .child(self.header(&palette, cx))
          .children(self.replace_row(&palette))
          .when(rows_len > 0, |bar| {
            bar.child(
              uniform_list(
                "find-results",
                rows_len,
                cx.processor(move |this, range, window, cx| this.result_rows(range, &palette, window, cx)),
              )
              .track_scroll(&self.results_scroll)
              .h(px(list_height(rows_len).min(max_height)))
              .w_full()
              .border_t_1()
              .border_color(border)
              .text_size(px(RESULT_FONT_SIZE)),
            )
          })
          .capture_action(cx.listener(|_, _: &gpui_kit::component::input::Escape, _, cx| cx.emit(FindBarEvent::Close))),
      )
  }
}

/// A toolbar button that shows a resting fill while `on`.
fn toggle(on: bool, fill: gpui_kit::Hsla, button: impl IntoElement) -> impl IntoElement {
  div().flex_shrink_0().rounded_md().when(on, |wrap| wrap.bg(fill)).child(button)
}

/// A quiet text button in the bar: muted label, fill on hover.
fn text_button(
  id: &'static str,
  label: &'static str,
  palette: &openit_core::theme::UiPalette,
  on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
) -> impl IntoElement {
  Button::new(id)
    .ghost()
    .small()
    .tab_stop(true)
    .text_color(hsla(palette.muted_foreground))
    .label(label)
    .on_click(on_click)
}

/// The maximum space the bar takes for `matches` results, including margins
/// and border. Short windows show fewer rows.
#[must_use]
pub fn panel_height(matches: usize) -> f32 {
  let list = if matches == 0 {
    0.
  } else {
    list_height(matches) + 1.
  };
  CARD_MARGIN.mul_add(2., HEADER_HEIGHT + 2. + list)
}

/// Height of the results list: whole rows, at most [`MAX_RESULT_ROWS`].
fn list_height(matches: usize) -> f32 {
  let rows = matches.min(MAX_RESULT_ROWS);
  f32::from(u16::try_from(rows).unwrap_or(u16::MAX)) * ROW_HEIGHT
}

#[cfg(test)]
mod tests {
  use super::count_label;

  #[test]
  fn a_cut_result_keeps_the_match_and_only_complete_context_words() {
    let text = "Café answers the page question";
    for prefix in ["Café answers the", "Café answers the pa"] {
      assert_eq!(super::cut_result(text, "Café".len(), prefix.len()), "Café answers the...");
    }
    assert_eq!(super::cut_result(text, "Café".len(), 2), "Café...");
  }

  #[gpui_kit::test]
  fn results_scroll_beyond_the_visible_rows_and_follow_the_current_hit(cx: &mut gpui_kit::TestAppContext) {
    use gpui_kit::{ScrollDelta, ScrollEvent, point, px};
    use openit_core::pdf_text::{Match, TextPos};

    cx.update(gpui_kit::init);
    let (_dir, _store) = crate::document_view::tests::install_globals(cx);
    let hits: std::sync::Arc<[_]> = (0..40)
      .map(|page| {
        let start = TextPos { page, line: 0, run: 0, ch: 0 };
        Match {
          start,
          end: TextPos { ch: 5, ..start },
          context: "Alpha".to_owned(),
          highlight: 0..5,
        }
      })
      .collect();
    let (bar, cx) = cx.add_window_view(super::FindBar::new);
    bar.update(cx, |bar, cx| bar.set_results(hits.clone(), Some(0), cx));
    cx.run_until_parked();
    let scroll = bar.read_with(cx, |bar, _| bar.results_scroll.0.borrow().base_handle.clone());
    cx.simulate_event(ScrollEvent {
      position: scroll.bounds().center(),
      delta: ScrollDelta::Pixels(point(px(0.), px(-300.))),
      ..Default::default()
    });
    cx.run_until_parked();
    assert!(scroll.offset().y < -px(super::list_height(40)));
    bar.update(cx, |bar, cx| bar.set_results(hits.clone(), Some(39), cx));
    cx.run_until_parked();
    assert!(-scroll.offset().y + scroll.bounds().size.height >= px(super::ROW_HEIGHT.mul_add(40., -1.)));
    bar.update(cx, |bar, cx| bar.set_results(hits, Some(0), cx));
    cx.run_until_parked();
    assert_eq!(scroll.offset().y, px(0.));
  }

  #[core::prelude::v1::test]
  fn count_label_reads_like_a_finder() {
    assert_eq!(count_label(41, Some(2), false), "3 of 41");
    assert_eq!(count_label(1, Some(0), false), "1 of 1");
    assert_eq!(count_label(0, None, false), "No matches");
    assert_eq!(count_label(0, None, true), "");
  }
}
