//! Preview a color theme, then commit the choice or restore the configured theme.

use std::time::Duration;

use gpui_kit::base::actions::Cancel;
use gpui_kit::component::IndexPath;
use gpui_kit::component::command::{CommandGroup, CommandItem, CommandState};
use gpui_kit::prelude::*;
use gpui_kit::{App, AppContext, Context, Entity, EventEmitter, IntoElement, Render, Task, Window, WindowAppearance};
use openit_core::settings::ThemeMode;
use openit_core::theme::ThemeKind;

use crate::settings::{AppSettings, SettingsStore};
use crate::status_pickers::{overlay_frame, picker_command, picker_note, render_picker};
use crate::theme::{ActivePalette, ThemeCatalog, ThemeEntry, apply_for_appearance, apply_theme, default_for};

const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(80);

/// The configured theme, including the fallback when its file disappeared.
fn current_id(cx: &App, os_dark: bool) -> &str {
  let settings = &cx.global::<AppSettings>().0.theme;
  let dark = match settings.mode {
    ThemeMode::System => os_dark,
    ThemeMode::Dark => true,
    ThemeMode::Light => false,
  };
  let (id, kind) = if dark {
    (&settings.dark, ThemeKind::Dark)
  } else {
    (&settings.light, ThemeKind::Light)
  };
  if ThemeCatalog::get(cx).kind(id).is_some() {
    id
  } else {
    default_for(kind)
  }
}

/// Close the overlay.
pub enum ThemePickerEvent {
  Close,
}

/// Color theme command palette. Command keeps the original section and row
/// coordinates when filtering, including when it hides an entire section.
pub struct ThemePicker {
  state: Entity<CommandState>,
  groups: [Vec<ThemeEntry>; 2],
  os_dark: bool,
  open: bool,
  current: Option<IndexPath>,
  previewed: Option<IndexPath>,
  preview_task: Option<Task<()>>,
}

impl EventEmitter<ThemePickerEvent> for ThemePicker {}

impl ThemePicker {
  /// Open the picker on the current theme, with search focused.
  pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
    let os_dark = matches!(cx.window_appearance(), WindowAppearance::Dark | WindowAppearance::VibrantDark);
    let state = cx.new(|cx| CommandState::new(window, cx));
    state.update(cx, |state, cx| state.focus(window, cx));
    let groups: [Vec<ThemeEntry>; 2] = ThemeCatalog::get(cx)
      .entries
      .iter()
      .cloned()
      .partition(|entry| entry.kind.is_dark() == os_dark)
      .into();
    let id = current_id(cx, os_dark);
    let current = groups.iter().enumerate().find_map(|(section, group)| {
      group
        .iter()
        .position(|entry| entry.id == id)
        .map(|row| IndexPath::new(row).section(section))
    });
    Self {
      state,
      groups,
      os_dark,
      open: true,
      current,
      previewed: current,
      preview_task: None,
    }
  }

  /// Move focus to the search field.
  pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
    self.state.update(cx, |state, cx| state.focus(window, cx));
  }

  /// Restore the configured theme unless the user confirmed a pick.
  pub fn finish(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    self.preview_task = None;
    if std::mem::take(&mut self.open) && self.previewed != self.current {
      apply_for_appearance(cx.window_appearance(), Some(window), cx);
    }
  }

  fn entry_at(&self, path: IndexPath) -> Option<&ThemeEntry> {
    self.groups.get(path.section)?.get(path.row)
  }

  fn preview_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    let Some(path) = self.state.read(cx).selected_index() else {
      return;
    };
    if self.open
      && self.previewed != Some(path)
      && let Some(entry) = self.entry_at(path)
    {
      apply_theme(&entry.id, entry.kind, Some(window), cx);
      self.previewed = Some(path);
    }
  }

  fn schedule_preview(&mut self, cx: &Context<Self>) {
    self.preview_task = Some(cx.spawn(async move |this, cx| {
      cx.background_executor().timer(PREVIEW_DEBOUNCE).await;
      let _ = this.update_in(cx, Self::preview_selected);
    }));
  }

  fn confirm(&mut self, path: IndexPath, window: &mut Window, cx: &mut Context<Self>) {
    let Some(entry) = self.entry_at(path) else {
      return;
    };
    if self.previewed != Some(path) {
      apply_theme(&entry.id, entry.kind, Some(window), cx);
    }
    SettingsStore::update(cx, |settings| {
      let theme = &mut settings.theme;
      let mode = match entry.kind {
        ThemeKind::Dark => {
          theme.dark.clone_from(&entry.id);
          ThemeMode::Dark
        },
        ThemeKind::Light => {
          theme.light.clone_from(&entry.id);
          ThemeMode::Light
        },
      };
      if theme.mode != ThemeMode::System || entry.kind.is_dark() != self.os_dark {
        theme.mode = mode;
      }
    });
    self.open = false;
    self.close(window, cx);
  }

  fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    self.finish(window, cx);
    cx.emit(ThemePickerEvent::Close);
  }
}

impl Render for ThemePicker {
  fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
    let palette = cx.global::<ActivePalette>().0;
    let on_select = cx.entity().downgrade();
    let on_confirm = on_select.clone();
    let mut command = picker_command(&self.state, "Select a color theme...", &palette)
      .on_select(move |_, _, cx| {
        let _ = on_select.update(cx, |this, cx| this.schedule_preview(cx));
      })
      .on_confirm(move |index, window, cx| {
        let _ = on_confirm.update(cx, |this, cx| this.confirm(index, window, cx));
      });
    for (section, group) in self.groups.iter().enumerate() {
      let label = if (section == 0) == self.os_dark {
        "Dark Themes"
      } else {
        "Light Themes"
      };
      let items = group.iter().enumerate().map(|(row, entry)| {
        CommandItem::new()
          .label(entry.label.clone())
          .checked(self.current == Some(IndexPath::new(row).section(section)))
      });
      command = command.group(CommandGroup::new().label(label).items(items));
    }
    if cx.global::<AppSettings>().0.theme.mode == ThemeMode::System {
      let note = if self.os_dark {
        "Choosing a light theme stops following the system appearance."
      } else {
        "Choosing a dark theme stops following the system appearance."
      };
      command = command.footer(move |_, _, cx| picker_note(note.into(), cx));
    }
    let command = render_picker(command, &self.state, self.current, window, cx);
    overlay_frame(
      "theme-picker-backdrop",
      &palette,
      cx.listener(|this, _, window, cx| this.close(window, cx)),
      move |panel| panel.child(command),
    )
    .capture_action(cx.listener(|this, _: &Cancel, window, cx| this.close(window, cx)))
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use gpui_kit::TestAppContext;
  use openit_core::settings::Settings;

  #[gpui_kit::test]
  fn filtering_out_the_first_group_previews_and_confirms_the_other_kind(cx: &mut TestAppContext) {
    cx.update(|cx| {
      gpui_kit::init(cx);
      cx.set_global(AppSettings(Settings::default()));
      cx.set_global(SettingsStore::new(None));
      cx.set_global(crate::theme::ThemeDirs::default());
      crate::theme::init(cx);
    });
    let (picker, cx) = cx.add_window_view(ThemePicker::new);
    let dark = !picker.read_with(cx, |picker, _| picker.os_dark);
    let (name, id, mode) = if dark {
      ("One Dark", "one-dark", ThemeMode::Dark)
    } else {
      ("One Light", "one-light", ThemeMode::Light)
    };
    cx.simulate_input(name);
    cx.executor().advance_clock(PREVIEW_DEBOUNCE);
    cx.run_until_parked();
    cx.update(|_, cx| {
      assert_eq!(cx.global::<ActivePalette>().0, ThemeCatalog::get(cx).palette(id).unwrap());
      assert_eq!(cx.global::<AppSettings>().0.theme.mode, ThemeMode::System);
    });
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.update(|_, cx| {
      assert_eq!(cx.global::<AppSettings>().0.theme.mode, mode);
      assert_eq!(current_id(cx, !dark), id);
    });
  }
}
