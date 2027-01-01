//! Font picker: preview a family and commit just one `[font]` key.

use std::time::Duration;

use gpui_kit::base::actions::Cancel;
use gpui_kit::component::IndexPath;
use gpui_kit::component::command::{CommandItem, CommandState};
use gpui_kit::component::theme::Theme;
use gpui_kit::prelude::*;
use gpui_kit::{App, AppContext, Context, Entity, EventEmitter, IntoElement, Render, SharedString, Task, Window};

use crate::settings::{AppSettings, SettingsStore};
use crate::status_pickers::{overlay_frame, picker_command, render_picker};
use crate::theme::ActivePalette;

const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(80);

/// Which settings key and Theme field the picker writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontSlot {
  /// `font.ui` / `Theme.font_family`.
  Ui,
  /// `font.code` / `Theme.mono_font_family`.
  Code,
}

impl FontSlot {
  const fn placeholder(self) -> &'static str {
    match self {
      Self::Ui => "Select a UI font...",
      Self::Code => "Select a code font...",
    }
  }

  const fn family(self, theme: &mut Theme) -> &mut SharedString {
    match self {
      Self::Ui => &mut theme.font_family,
      Self::Code => &mut theme.mono_font_family,
    }
  }
}

/// Close the overlay.
pub enum FontPickerEvent {
  Close,
}

struct Choice {
  label: SharedString,
  family: Option<SharedString>,
}

/// Font family command palette. One type, two slots.
pub struct FontPicker {
  slot: FontSlot,
  state: Entity<CommandState>,
  choices: Vec<Choice>,
  current: usize,
  preview_task: Option<Task<()>>,
  saved: Option<SharedString>,
}

impl EventEmitter<FontPickerEvent> for FontPicker {}

impl FontPicker {
  /// Open the picker on the configured family, including an unavailable one.
  pub fn new(slot: FontSlot, window: &mut Window, cx: &mut Context<Self>) -> Self {
    let names = cx.text_system().all_font_names();
    Self::with_names(slot, names, window, cx)
  }

  fn with_names(slot: FontSlot, names: Vec<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
    let state = cx.new(|cx| CommandState::new(window, cx));
    state.update(cx, |state, cx| state.focus(window, cx));
    let font = &cx.global::<AppSettings>().0.font;
    let configured = match slot {
      FontSlot::Ui => font.ui.as_deref(),
      FontSlot::Code => font.code.as_deref(),
    };
    let mut choices = Vec::with_capacity(names.len() + 1);
    choices.push(Choice {
      label: "System Default".into(),
      family: None,
    });
    choices.extend(names.into_iter().map(|name| {
      let family = SharedString::from(name);
      Choice {
        label: family.clone(),
        family: Some(family),
      }
    }));
    let current = configured.map_or(0, |name| {
      choices
        .iter()
        .position(|choice| choice.family.as_deref() == Some(name))
        .unwrap_or_else(|| {
          let row = choices.len();
          let family = SharedString::from(name.to_owned());
          choices.push(Choice {
            label: family.clone(),
            family: Some(family),
          });
          row
        })
    });
    let saved = Some(slot.family(Theme::global_mut(cx)).clone());
    Self {
      slot,
      state,
      choices,
      current,
      preview_task: None,
      saved,
    }
  }

  /// Which slot this opener writes.
  pub const fn slot(&self) -> FontSlot {
    self.slot
  }

  /// Move focus to the search field.
  pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
    self.state.update(cx, |state, cx| state.focus(window, cx));
  }

  /// Restore the saved family unless the user confirmed a pick.
  pub fn finish(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    self.preview_task = None;
    if let Some(saved) = self.saved.take() {
      self.apply(Some(saved), window, cx);
    }
  }

  fn apply(&self, family: Option<SharedString>, window: &mut Window, cx: &mut App) {
    let family = family.unwrap_or_else(|| self.slot.family(&mut Theme::default()).clone());
    let active = self.slot.family(Theme::global_mut(cx));
    if *active != family {
      *active = family;
      Theme::sync_base(cx);
      window.refresh();
    }
  }

  fn schedule_preview(&mut self, cx: &Context<Self>) {
    self.preview_task = Some(cx.spawn(async move |this, cx| {
      cx.background_executor().timer(PREVIEW_DEBOUNCE).await;
      let _ = this.update_in(cx, |this, window, cx| {
        if this.saved.is_some()
          && let Some(index) = this.state.read(cx).selected_index()
          && let Some(choice) = this.choices.get(index.row)
        {
          this.apply(choice.family.clone(), window, cx);
        }
      });
    }));
  }

  fn confirm(&mut self, path: IndexPath, window: &mut Window, cx: &mut Context<Self>) {
    let Some(choice) = self.choices.get(path.row) else {
      return;
    };
    self.saved = None;
    self.apply(choice.family.clone(), window, cx);
    let name = choice.family.as_ref().map(ToString::to_string);
    SettingsStore::update(cx, |settings| match self.slot {
      FontSlot::Ui => settings.font.ui = name,
      FontSlot::Code => settings.font.code = name,
    });
    self.close(window, cx);
  }

  fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    self.finish(window, cx);
    cx.emit(FontPickerEvent::Close);
  }
}

impl Render for FontPicker {
  fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
    let palette = cx.global::<ActivePalette>().0;
    let on_select = cx.entity().downgrade();
    let on_confirm = on_select.clone();
    let items = self
      .choices
      .iter()
      .enumerate()
      .map(|(row, choice)| CommandItem::new().label(choice.label.clone()).checked(row == self.current));
    let command = picker_command(&self.state, self.slot.placeholder(), &palette)
      .on_select(move |_, _, cx| {
        let _ = on_select.update(cx, |this, cx| this.schedule_preview(cx));
      })
      .on_confirm(move |index, window, cx| {
        let _ = on_confirm.update(cx, |this, cx| this.confirm(index, window, cx));
      })
      .items(items);
    let command = render_picker(command, &self.state, Some(IndexPath::new(self.current)), window, cx);
    overlay_frame(
      "font-picker-backdrop",
      &palette,
      cx.listener(|this, _, window, cx| this.close(window, cx)),
      move |panel| panel.child(command),
    )
    .capture_action(cx.listener(|this, _: &Cancel, window, cx| this.close(window, cx)))
  }
}

#[cfg(test)]
mod tests {
  use gpui_kit::TestAppContext;
  use gpui_kit::component::theme::Theme;
  use openit_core::settings::Settings;

  use super::{AppSettings, FontPicker, FontSlot, PREVIEW_DEBOUNCE, SettingsStore};
  use crate::theme::ThemeDirs;

  fn init_app(cx: &TestAppContext) {
    cx.update(|cx| {
      gpui_kit::init(cx);
      let mut settings = Settings::default();
      settings.font.ui = Some("KeepUi".into());
      settings.font.code = Some("KeepCode".into());
      cx.set_global(AppSettings(settings));
      cx.set_global(SettingsStore::new(None));
      cx.set_global(ThemeDirs::default());
      crate::theme::init(cx);
    });
  }

  fn families() -> Vec<String> {
    vec!["Alpha Sans".into(), "Beta Mono".into(), "Gamma Serif".into()]
  }

  #[gpui_kit::test]
  fn ui_font_enter_writes_ui_only(cx: &mut TestAppContext) {
    init_app(cx);
    let (_picker, cx) = cx.add_window_view(|window, cx| FontPicker::with_names(FontSlot::Ui, families(), window, cx));
    cx.simulate_input("Alpha");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.update(|_, cx| {
      let font = &cx.global::<AppSettings>().0.font;
      assert_eq!(font.ui.as_deref(), Some("Alpha Sans"));
      assert_eq!(font.code.as_deref(), Some("KeepCode"));
    });
  }

  #[gpui_kit::test]
  fn code_font_enter_writes_code_only(cx: &mut TestAppContext) {
    init_app(cx);
    let (_picker, cx) = cx.add_window_view(|window, cx| FontPicker::with_names(FontSlot::Code, families(), window, cx));
    cx.simulate_input("Beta");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.update(|_, cx| {
      let font = &cx.global::<AppSettings>().0.font;
      assert_eq!(font.ui.as_deref(), Some("KeepUi"));
      assert_eq!(font.code.as_deref(), Some("Beta Mono"));
    });
  }

  #[gpui_kit::test]
  fn system_default_clears_only_the_selected_slot(cx: &mut TestAppContext) {
    init_app(cx);
    let (picker, cx) = cx.add_window_view(|window, cx| FontPicker::with_names(FontSlot::Ui, families(), window, cx));
    cx.run_until_parked();
    picker.read_with(cx, |picker, cx| {
      let row = picker.state.read(cx).selected_index().unwrap().row;
      assert_eq!(
        picker.choices[row].family.as_deref(),
        Some("KeepUi"),
        "missing family stays current"
      );
    });
    cx.simulate_input("System Default");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.update(|_, cx| {
      let font = &cx.global::<AppSettings>().0.font;
      assert_eq!(font.ui, None);
      assert_eq!(font.code.as_deref(), Some("KeepCode"));
      assert_eq!(Theme::global(cx).font_family, Theme::default().font_family);
    });
  }

  #[gpui_kit::test]
  fn typing_and_arrows_preview_fonts_and_escape_restores_the_family(cx: &mut TestAppContext) {
    init_app(cx);
    let (_picker, cx) = cx.add_window_view(|window, cx| FontPicker::with_names(FontSlot::Ui, families(), window, cx));
    cx.simulate_input("a");
    cx.simulate_keystrokes("down");
    cx.executor().advance_clock(PREVIEW_DEBOUNCE);
    cx.run_until_parked();
    cx.update(|_, cx| {
      assert_eq!(Theme::global(cx).font_family.as_ref(), "Alpha Sans");
      assert_eq!(gpui_kit::base::Theme::global(cx).tokens.typography.sans.as_ref(), "Alpha Sans");
      assert_eq!(Theme::global(cx).mono_font_family.as_ref(), "KeepCode");
    });
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    cx.update(|_, cx| {
      assert_eq!(Theme::global(cx).font_family.as_ref(), "KeepUi");
      assert_eq!(gpui_kit::base::Theme::global(cx).tokens.typography.sans.as_ref(), "KeepUi");
    });
  }

  #[gpui_kit::test]
  fn code_highlight_previews_mono_only(cx: &mut TestAppContext) {
    init_app(cx);
    let (_picker, cx) = cx.add_window_view(|window, cx| FontPicker::with_names(FontSlot::Code, families(), window, cx));
    cx.simulate_input("Beta");
    cx.executor().advance_clock(PREVIEW_DEBOUNCE);
    cx.run_until_parked();
    cx.update(|_, cx| {
      assert_eq!(Theme::global(cx).font_family.as_ref(), "KeepUi");
      assert_eq!(Theme::global(cx).mono_font_family.as_ref(), "Beta Mono");
      assert_eq!(cx.global::<AppSettings>().0.font.code.as_deref(), Some("KeepCode"));
    });
  }
}
