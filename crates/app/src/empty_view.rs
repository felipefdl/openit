//! The empty window: a waiting surface that an open request fills in place.

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::input::Paste;
use gpui_kit::prelude::{InteractiveElement as _, Styled as _};
use gpui_kit::{
  AppContext as _, Context, DragMoveEvent, Entity, ExternalPaths, FocusHandle, FontWeight, IntoElement,
  ParentElement as _, Render, Subscription, Window, div, px, svg,
};

use crate::actions::{CloseWindow, CodeFont, ColorTheme, GoToFile, NewFromClipboard, OpenFile, UiFont};
use crate::drop::{apply_external_paths, external_paths_ring};
use crate::font_picker::{FontPicker, FontPickerEvent, FontSlot};
use crate::nearby_picker::{NearbyPicker, NearbyPickerEvent};
use crate::theme::{ActivePalette, observe_appearance};
use crate::theme_picker::{ThemePicker, ThemePickerEvent};
use crate::title_bar::title_bar;
use crate::updater::dialog::{UpdateEvent, UpdateView};

/// Fourth root view: no document, no draft, no status bar.
pub struct EmptyView {
  focus: FocusHandle,
  drop_hover: bool,
  nearby: Option<(Entity<NearbyPicker>, Subscription)>,
  theme_picker: Option<Entity<ThemePicker>>,
  theme_picker_subscription: Option<Subscription>,
  font_picker: Option<Entity<FontPicker>>,
  font_picker_subscription: Option<Subscription>,
  update_view: Option<Entity<UpdateView>>,
  update_view_subscription: Option<Subscription>,
  #[allow(dead_code, reason = "the subscription keeps the appearance observer alive")]
  appearance_observation: Option<Subscription>,
}

impl EmptyView {
  /// Install the empty surface as this window's root.
  pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
    let focus = cx.focus_handle();
    window.focus(&focus, cx);
    Self {
      focus,
      drop_hover: false,
      nearby: None,
      theme_picker: None,
      theme_picker_subscription: None,
      font_picker: None,
      font_picker_subscription: None,
      update_view: None,
      update_view_subscription: None,
      appearance_observation: Some(observe_appearance(window)),
    }
  }

  fn go_to_file(&mut self, _: &GoToFile, window: &mut Window, cx: &mut Context<Self>) {
    if let Some((picker, _)) = &self.nearby {
      picker.update(cx, |picker, cx| picker.focus(window, cx));
      return;
    }
    self.dismiss_updates();
    self.dismiss_theme_picker(window, cx);
    self.dismiss_font_picker(window, cx);
    let picker = cx.new(|cx| NearbyPicker::new(None, window, cx));
    let subscription = cx.subscribe_in(&picker, window, |this, _, _: &NearbyPickerEvent, window, cx| {
      this.nearby = None;
      window.focus(&this.focus, cx);
      cx.notify();
    });
    self.nearby = Some((picker, subscription));
    cx.notify();
  }

  fn open_theme_picker(&mut self, _: &ColorTheme, window: &mut Window, cx: &mut Context<Self>) {
    self.nearby = None;
    self.dismiss_updates();
    self.dismiss_font_picker(window, cx);
    if let Some(picker) = &self.theme_picker {
      picker.update(cx, |picker, cx| picker.focus(window, cx));
      return;
    }
    let picker = cx.new(|cx| ThemePicker::new(window, cx));
    self.theme_picker_subscription =
      Some(cx.subscribe_in(&picker, window, |this, _, _: &ThemePickerEvent, window, cx| {
        this.close_theme_picker(window, cx);
      }));
    self.theme_picker = Some(picker);
    cx.notify();
  }

  fn close_theme_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    self.theme_picker = None;
    self.theme_picker_subscription = None;
    window.focus(&self.focus, cx);
    cx.notify();
  }

  fn open_ui_font_picker(&mut self, _: &UiFont, window: &mut Window, cx: &mut Context<Self>) {
    self.open_font_picker(FontSlot::Ui, window, cx);
  }

  fn open_code_font_picker(&mut self, _: &CodeFont, window: &mut Window, cx: &mut Context<Self>) {
    self.open_font_picker(FontSlot::Code, window, cx);
  }

  fn open_font_picker(&mut self, slot: FontSlot, window: &mut Window, cx: &mut Context<Self>) {
    self.dismiss_updates();
    self.nearby = None;
    self.dismiss_theme_picker(window, cx);
    if let Some(picker) = &self.font_picker {
      if picker.read(cx).slot() == slot {
        picker.update(cx, |picker, cx| picker.focus(window, cx));
        return;
      }
      picker.update(cx, |picker, cx| picker.finish(window, cx));
    }
    let picker = cx.new(|cx| FontPicker::new(slot, window, cx));
    self.font_picker_subscription =
      Some(cx.subscribe_in(&picker, window, |this, _, _: &FontPickerEvent, window, cx| {
        this.close_font_picker(window, cx);
      }));
    self.font_picker = Some(picker);
    cx.notify();
  }

  fn close_font_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    self.font_picker = None;
    self.font_picker_subscription = None;
    window.focus(&self.focus, cx);
    cx.notify();
  }

  fn dismiss_font_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    if let Some(picker) = self.font_picker.take() {
      picker.update(cx, |picker, cx| picker.finish(window, cx));
    }
    self.font_picker_subscription = None;
  }

  fn dismiss_theme_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    if let Some(picker) = self.theme_picker.take() {
      picker.update(cx, |picker, cx| picker.finish(window, cx));
    }
    self.theme_picker_subscription = None;
  }

  fn dismiss_updates(&mut self) {
    self.update_view = None;
    self.update_view_subscription = None;
  }

  /// Open the updates modal, or refocus it when already open.
  pub(crate) fn open_updates(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    self.nearby = None;
    if let Some(view) = &self.update_view {
      view.update(cx, |view, cx| view.focus(window, cx));
      return;
    }
    self.dismiss_theme_picker(window, cx);
    self.dismiss_font_picker(window, cx);
    let view = cx.new(|cx| UpdateView::new(window, cx));
    self.update_view_subscription = Some(cx.subscribe_in(&view, window, |this, _, _: &UpdateEvent, window, cx| {
      this.close_updates(window, cx);
    }));
    self.update_view = Some(view);
    cx.notify();
  }

  fn close_updates(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    self.dismiss_updates();
    window.focus(&self.focus, cx);
    cx.notify();
  }

  #[allow(clippy::unused_self, reason = "CloseWindow listener signature")]
  fn close(&mut self, _: &CloseWindow, window: &mut Window, _: &mut Context<Self>) {
    window.remove_window();
  }

  #[allow(clippy::unused_self, reason = "Paste listener signature")]
  fn paste(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
    // The action listener holds the window. Defer so `empty_window` can update it.
    cx.spawn(async move |_, cx| {
      cx.update(|cx| cx.dispatch_action(&NewFromClipboard));
    })
    .detach();
  }

  fn on_external_drag(&mut self, event: &DragMoveEvent<ExternalPaths>, _: &mut Window, cx: &mut Context<Self>) {
    let over = event.bounds.contains(&event.event.position);
    if self.drop_hover != over {
      self.drop_hover = over;
      cx.notify();
    }
  }

  fn on_external_drop(&mut self, paths: &ExternalPaths, _: &mut Window, cx: &mut Context<Self>) {
    self.drop_hover = false;
    apply_external_paths(paths, cx);
  }
}

impl Render for EmptyView {
  fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
    if !cx.has_active_drag() {
      self.drop_hover = false;
    }
    let theme = cx.theme();
    let drop_hover = self.drop_hover;
    let mark = cx.global::<ActivePalette>().mark().opacity(if drop_hover { 1.0 } else { 0.6 });
    let hint = if drop_hover {
      theme.foreground
    } else {
      theme.muted_foreground
    };
    crate::window::window_frame()
      .key_context("EmptyView")
      .track_focus(&self.focus)
      .on_action(cx.listener(Self::close))
      .on_action(cx.listener(Self::paste))
      .on_action(cx.listener(Self::go_to_file))
      .on_action(cx.listener(Self::open_theme_picker))
      .on_action(cx.listener(Self::open_ui_font_picker))
      .on_action(cx.listener(Self::open_code_font_picker))
      .on_drag_move(cx.listener(Self::on_external_drag))
      .on_drop(cx.listener(Self::on_external_drop))
      .drag_over::<ExternalPaths>(|style, _, _, cx| external_paths_ring(style, cx))
      .relative()
      .flex()
      .flex_col()
      .size_full()
      .bg(theme.background)
      .font_family(theme.font_family.clone())
      .text_color(theme.foreground)
      .child(
        title_bar(cx).child(
          div()
            .flex()
            .items_center()
            .w_full()
            .h_full()
            .text_sm()
            .font_weight(FontWeight::SEMIBOLD)
            .child("OpenIt"),
        ),
      )
      .children(crate::settings::warning(cx))
      .child(
        div()
          .flex_1()
          .flex()
          .flex_col()
          .items_center()
          .justify_center()
          .gap_3()
          .child(
            svg()
              .path("brand/openit-glyph.svg")
              .size(px(80.))
              .text_color(mark)
              .flex_shrink_0(),
          )
          .child(
            Button::new("select-file")
              .outline()
              .label("Select a file")
              .on_click(cx.listener(|_, _, window, cx| window.dispatch_action(Box::new(OpenFile), cx))),
          )
          .child(
            div()
              .text_size(px(12.))
              .text_color(hint)
              .child("Drop a file here, or paste text, an image or a file."),
          ),
      )
      .children(self.nearby.as_ref().map(|(picker, _)| picker.clone()))
      .children(self.theme_picker.clone().map(IntoElement::into_any_element))
      .children(self.font_picker.clone().map(IntoElement::into_any_element))
      .children(self.update_view.clone().map(IntoElement::into_any_element))
  }
}

#[cfg(test)]
mod tests {
  use std::cell::Cell;
  use std::rc::Rc;

  use gpui_kit::component::input::Paste;
  use gpui_kit::component::theme::Theme;
  use gpui_kit::test::TestWindowExt as _;
  use gpui_kit::{ClipboardItem, KeyBinding, TestAppContext, WindowAppearance};

  use openit_core::settings::Settings;

  use crate::actions::{CodeFont, ColorTheme, NewFromClipboard, OpenFile, UiFont};
  use crate::document_view::DocumentView;

  use super::EmptyView;

  fn init_app(cx: &TestAppContext) {
    cx.update(|cx| {
      gpui_kit::init(cx);
      cx.set_global(crate::settings::AppSettings(Settings::default()));
      cx.set_global(crate::theme::ThemeDirs::default());
      crate::theme::init(cx);
    });
  }

  #[gpui_kit::test]
  fn tab_reaches_the_file_picker_button(cx: &mut TestAppContext) {
    init_app(cx);
    cx.update(crate::bind_keys);
    let dispatched = Rc::new(Cell::new(false));
    cx.update({
      let dispatched = Rc::clone(&dispatched);
      move |cx| {
        cx.on_action(move |_: &OpenFile, _| dispatched.set(true));
      }
    });
    let (_view, cx) = cx.add_window_view(EmptyView::new);
    cx.simulate_keystrokes(if crate::title_bar::MENU_BUTTON {
      "tab tab"
    } else {
      "tab"
    });
    cx.update(gpui_kit::test::TestWindowExt::render_frame);
    let keystroke = gpui_kit::Keystroke::parse("enter").unwrap();
    cx.simulate_event(gpui_kit::KeyDownEvent {
      keystroke: keystroke.clone(),
      is_held: false,
      prefer_character_input: false,
    });
    cx.simulate_event(gpui_kit::KeyUpEvent { keystroke });
    cx.run_until_parked();
    assert!(dispatched.get());
  }

  #[gpui_kit::test]
  fn the_select_file_button_dispatches_open_file(cx: &mut TestAppContext) {
    init_app(cx);
    let dispatched = Rc::new(Cell::new(false));
    cx.update({
      let dispatched = Rc::clone(&dispatched);
      move |cx| {
        cx.on_action(move |_: &OpenFile, _| dispatched.set(true));
      }
    });
    let (_view, cx) = cx.add_window_view(EmptyView::new);
    cx.update(|window, cx| {
      window.render_frame(cx);
      window.click("select-file", cx);
    });
    assert!(dispatched.get(), "the ghost button dispatches OpenFile");
  }

  #[gpui_kit::test]
  fn paste_dispatches_new_from_clipboard(cx: &mut TestAppContext) {
    init_app(cx);
    let dispatched = Rc::new(Cell::new(false));
    cx.update({
      let dispatched = Rc::clone(&dispatched);
      move |cx| {
        cx.bind_keys([KeyBinding::new("cmd-v", Paste, Some("EmptyView"))]);
        cx.on_action(move |_: &NewFromClipboard, _| dispatched.set(true));
      }
    });
    let (_view, cx) = cx.add_window_view(EmptyView::new);
    cx.simulate_keystrokes("cmd-v");
    cx.run_until_parked();
    assert!(dispatched.get(), "cmd-v on the empty window dispatches NewFromClipboard");
  }

  #[gpui_kit::test]
  fn paste_fills_the_empty_window_from_clipboard_text(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = crate::document_view::tests::install_globals(cx);
    cx.update(|cx| {
      cx.bind_keys([KeyBinding::new("cmd-v", Paste, Some("EmptyView"))]);
      cx.on_action(|_: &NewFromClipboard, cx| crate::handle_new_from_clipboard(cx));
    });
    cx.write_to_clipboard(ClipboardItem::new_string("from the clipboard".to_owned()));
    let (_view, cx) = cx.add_window_view(EmptyView::new);

    cx.simulate_keystrokes("cmd-v");
    cx.run_until_parked();

    let handle = cx.windows().into_iter().next().expect("the empty window stays");
    let view = handle
      .update(cx, |_, window, _| window.root::<DocumentView>().flatten())
      .expect("the window is still open")
      .expect("paste replaces EmptyView with a document");
    view.read_with(cx, |view, _| {
      assert_eq!(view.title(), "Untitled");
      assert!(view.is_dirty());
    });
  }

  #[gpui_kit::test]
  fn an_empty_clipboard_briefly_explains_why_nothing_opened(cx: &mut TestAppContext) {
    init_app(cx);
    cx.update(|cx| {
      cx.on_action(|_: &NewFromClipboard, cx| cx.defer(crate::handle_new_from_clipboard));
    });
    cx.write_to_clipboard(ClipboardItem::new_string(String::new()));
    let (_, cx) = cx.add_window_view(EmptyView::new);
    cx.dispatch_action(NewFromClipboard);
    cx.update(gpui_kit::test::TestWindowExt::render_frame);
    let notice = cx.debug_bounds("clipboard-notice").unwrap();
    assert!(notice.size.width > gpui_kit::px(0.) && notice.left() < gpui_kit::px(480.));
    cx.executor().advance_clock(std::time::Duration::from_secs(4));
    cx.run_until_parked();
    cx.update(gpui_kit::test::TestWindowExt::render_frame);
    assert!(cx.debug_bounds("clipboard-notice").is_none());
    assert_eq!(cx.windows().len(), 1);
  }

  #[gpui_kit::test]
  fn a_corrupt_clipboard_image_explains_the_failure(cx: &TestAppContext) {
    init_app(cx);
    let image = gpui_kit::Image::from_bytes(gpui_kit::ImageFormat::Png, vec![0, 1, 2]);
    cx.write_to_clipboard(ClipboardItem::new_image(&image));
    cx.update(crate::handle_new_from_clipboard);
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1);
    assert!(cx.pending_prompt().unwrap().0.contains("clipboard image"));
  }

  #[gpui_kit::test]
  fn go_to_file_opens_from_an_empty_window_and_escape_returns_focus(cx: &mut TestAppContext) {
    init_app(cx);
    cx.update(crate::bind_keys);
    let (view, cx) = cx.add_window_view(EmptyView::new);
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
      "cmd-p"
    } else {
      "ctrl-p"
    });
    assert!(view.read_with(cx, |view, _| view.nearby.is_some()));
    let field = cx.update(|window, cx| window.focused(cx).unwrap());
    cx.simulate_keystrokes("tab");
    assert!(cx.update(|window, _| field.is_focused(window)));
    cx.simulate_keystrokes("shift-tab");
    assert!(cx.update(|window, _| field.is_focused(window)));
    cx.simulate_keystrokes("escape");
    assert!(cx.update(|window, cx| {
      let view = view.read(cx);
      view.nearby.is_none() && view.focus.is_focused(window)
    }));
  }

  #[gpui_kit::test]
  fn switching_to_fonts_undoes_the_theme_preview(cx: &mut TestAppContext) {
    init_app(cx);
    let (_, cx) = cx.add_window_view(EmptyView::new);
    let background = |cx: &gpui_kit::VisualTestContext| {
      cx.read_global::<crate::theme::ActivePalette, _>(|palette, _| palette.0.background)
    };
    let original = background(cx);
    cx.dispatch_action(crate::actions::ColorTheme);
    cx.simulate_keystrokes("down");
    cx.executor().advance_clock(std::time::Duration::from_millis(100));
    cx.run_until_parked();
    assert_ne!(background(cx), original);
    cx.dispatch_action(crate::actions::UiFont);
    assert_eq!(background(cx), original);
  }

  #[gpui_kit::test]
  fn color_theme_opens_and_escape_closes_it(cx: &mut TestAppContext) {
    init_app(cx);
    cx.update(|cx| cx.bind_keys([KeyBinding::new("cmd-k cmd-t", ColorTheme, None)]));
    let (view, cx) = cx.add_window_view(EmptyView::new);

    cx.simulate_keystrokes("cmd-k cmd-t");
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.theme_picker.is_some()));

    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.theme_picker.is_none()));
  }

  #[gpui_kit::test]
  fn ui_font_chord_opens_and_escape_closes_it(cx: &mut TestAppContext) {
    init_app(cx);
    cx.update(|cx| cx.bind_keys([KeyBinding::new("cmd-k cmd-u", UiFont, None)]));
    let (view, cx) = cx.add_window_view(EmptyView::new);

    cx.simulate_keystrokes("cmd-k cmd-u");
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, cx| {
      view
        .font_picker
        .as_ref()
        .is_some_and(|picker| picker.read(cx).slot() == crate::font_picker::FontSlot::Ui)
    }));

    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.font_picker.is_none()));
  }

  #[gpui_kit::test]
  fn code_font_chord_opens_and_escape_closes_it(cx: &mut TestAppContext) {
    init_app(cx);
    cx.update(|cx| cx.bind_keys([KeyBinding::new("cmd-k cmd-c", CodeFont, None)]));
    let (view, cx) = cx.add_window_view(EmptyView::new);

    cx.simulate_keystrokes("cmd-k cmd-c");
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, cx| {
      view
        .font_picker
        .as_ref()
        .is_some_and(|picker| picker.read(cx).slot() == crate::font_picker::FontSlot::Code)
    }));

    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.font_picker.is_none()));
  }

  #[gpui_kit::test]
  fn ui_font_opener_opens_and_escape_closes_it(cx: &mut TestAppContext) {
    init_app(cx);
    let (view, cx) = cx.add_window_view(EmptyView::new);
    cx.update(|window, cx| {
      view.update(cx, |view, cx| {
        view.open_font_picker(crate::font_picker::FontSlot::Ui, window, cx);
      });
    });
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.font_picker.is_some()));

    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.font_picker.is_none()));
  }

  #[gpui_kit::test]
  fn a_window_appearance_change_reapplies_the_theme(cx: &mut TestAppContext) {
    init_app(cx);
    let (_view, cx) = cx.add_window_view(EmptyView::new);

    cx.update(|window, cx| {
      crate::theme::apply_for_appearance(WindowAppearance::Dark, Some(window), cx);
    });
    assert!(cx.read_global::<Theme, _>(|theme, _| theme.mode.is_dark()));
    cx.update(|window, cx| {
      crate::theme::apply_for_appearance(WindowAppearance::Light, Some(window), cx);
    });
    assert!(!cx.read_global::<Theme, _>(|theme, _| theme.mode.is_dark()));
  }
}
