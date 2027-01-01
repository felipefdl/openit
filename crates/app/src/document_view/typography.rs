use super::{AppSettings, DocumentView, TabSize};
use crate::actions::{ActualSize, ZoomIn, ZoomOut, ZoomToFit};
use crate::settings::SettingsStore;
use gpui_kit::{App, Context, InteractiveElement, Window};
use openit_core::settings::{DEFAULT_TEXT_SCALE, Settings};

pub(super) fn zoom_actions(root: gpui_kit::Div) -> gpui_kit::Div {
  root
    .on_action(|_: &ZoomIn, _, cx| SettingsStore::update(cx, Settings::enlarge_text))
    .on_action(|_: &ZoomOut, _, cx| SettingsStore::update(cx, Settings::shrink_text))
    .on_action(|_: &ZoomToFit, _, cx| reset(cx))
    .on_action(|_: &ActualSize, _, cx| reset(cx))
}

fn reset(cx: &mut App) {
  SettingsStore::update(cx, |settings| settings.text_scale = DEFAULT_TEXT_SCALE);
}

/// Prefer the most frequent change between two indentation levels. Ignore
/// blank lines, continuation alignment wider than eight spaces, and outliers.
pub(super) fn indentation(language: &str, text: &str) -> TabSize {
  if matches!(language, "make" | "go") {
    return TabSize { hard_tabs: true, tab_size: 8 };
  }
  let mut tabs = 0;
  let mut spaces = 0;
  let mut previous = 0_usize;
  let mut widths = [0_u16; 9];
  for line in text.lines().take(500) {
    let content = line.trim_start_matches([' ', '\t']);
    if content.is_empty() {
      continue;
    }
    if line.starts_with('\t') {
      tabs += 1;
      previous = 0;
      continue;
    }
    let width = line.len() - content.len();
    if width > 0 {
      spaces += 1;
    }
    let step = width.abs_diff(previous);
    if step > 0
      && let Some(count) = widths.get_mut(step)
    {
      *count += 1;
    }
    previous = width;
  }
  let tab_size = widths
    .iter()
    .enumerate()
    .rev()
    .filter(|(_, count)| **count > 0)
    .max_by_key(|(_, count)| **count)
    .map_or_else(|| TabSize::default().tab_size, |(width, _)| width);
  TabSize { hard_tabs: tabs > spaces, tab_size }
}

#[derive(PartialEq, Eq, Clone, Copy)]
pub(super) struct Typography {
  pub(super) scale: u16,
  wrap_code: bool,
}

impl Typography {
  pub(super) fn current(cx: &App) -> Self {
    let settings = &cx.global::<AppSettings>().0;
    Self {
      scale: settings.text_scale,
      wrap_code: settings.wrap_code,
    }
  }

  pub(super) fn wraps(self, language: &str) -> bool {
    self.wrap_code || matches!(language, "markdown" | "text")
  }
}

impl DocumentView {
  pub(super) fn update_typography(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    let next = Typography::current(cx);
    if self.typography == next {
      return;
    }
    let language = self.language();
    let wrap_changed = next.wraps(language) != self.typography.wraps(language);
    if self.typography.scale != next.scale || wrap_changed {
      self.pending_top = self.reading_position(cx);
    }
    self.typography = next;
    if wrap_changed && let Some(editor) = &self.editor {
      editor.update(cx, |state, cx| state.set_soft_wrap(next.wraps(language), window, cx));
    }
  }
}
