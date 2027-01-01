//! The title bar, its file name, and its bare icon buttons.
//!
//! gpui-component's own `Button::tooltip` reaches its tooltip overlay through
//! `Root`, and OpenIt windows do not use `Root`, so that call is silently
//! inert. The tooltip rides on a wrapper element here instead, which GPUI
//! itself shows.

use std::collections::HashMap;
use std::time::Duration;

use gpui_kit::component::GlobalState;
use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonVariants as _};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, TitleBar};
use gpui_kit::prelude::{InteractiveElement as _, StatefulInteractiveElement as _};
use gpui_kit::{
  Anchor, AnyElement, AnyView, App, ClickEvent, Context, DismissEvent, Entity, Focusable as _, FontWeight, Global,
  IntoElement, Keystroke, MouseButton, OwnedMenu, OwnedMenuItem, ParentElement, RenderOnce, SharedString, Styled as _,
  Task, Window, WindowId, anchored, deferred, div, px,
};

use crate::actions::{CloseWindow, OpenMenu};

/// Windows and Linux have no system menu bar, so the title bar holds the menus
/// in a button that is also the first Tab stop.
pub(crate) const MENU_BUTTON: bool = !cfg!(target_os = "macos");

#[derive(Default)]
struct TitleOverlays {
  menus: HashMap<WindowId, Entity<PopupMenu>>,
  clipboard: HashMap<WindowId, Task<()>>,
}

impl Global for TitleOverlays {}

pub(crate) fn closed(id: WindowId, cx: &mut App) {
  if cx.has_global::<TitleOverlays>() {
    let overlays = cx.global_mut::<TitleOverlays>();
    overlays.menus.remove(&id);
    overlays.clipboard.remove(&id);
  }
}

/// A second paste restarts the timer in just this window.
pub(crate) fn empty_clipboard(cx: &App) {
  crate::window::with_window(cx, |window, cx| {
    let handle = window.window_handle();
    let id = handle.window_id();
    let timeout = cx.spawn(async move |cx| {
      cx.background_executor().timer(Duration::from_secs(3)).await;
      let _ = handle.update(cx, |_, window, cx| {
        cx.global_mut::<TitleOverlays>().clipboard.remove(&id);
        window.refresh();
      });
    });
    cx.default_global::<TitleOverlays>().clipboard.insert(id, timeout);
    window.refresh();
  });
}

pub(crate) fn open_menu(_: &OpenMenu, window: &mut Window, cx: &mut App) {
  let id = window.window_handle().window_id();
  if let Some(menu) = cx.default_global::<TitleOverlays>().menus.get(&id).cloned() {
    menu.focus_handle(cx).focus(window, cx);
    return;
  }
  let items = GlobalState::global(cx).app_menus().to_vec();
  let menu = PopupMenu::build(window, cx, |mut menu, window, cx| {
    if let Some(focus) = window.focused(cx) {
      menu = menu.action_context(focus);
    }
    for submenu in items {
      menu = add_submenu(menu, submenu, window, cx);
    }
    menu.accessibility_label("Application menu")
  });
  window
    .subscribe(&menu, cx, move |_, _: &DismissEvent, window, cx| {
      cx.global_mut::<TitleOverlays>().menus.remove(&id);
      window.refresh();
    })
    .detach();
  menu.focus_handle(cx).focus(window, cx);
  cx.global_mut::<TitleOverlays>().menus.insert(id, menu);
  window.refresh();
}

fn add_submenu(menu: PopupMenu, submenu: OwnedMenu, window: &mut Window, cx: &mut Context<PopupMenu>) -> PopupMenu {
  let nested = PopupMenu::build(window, cx, |mut menu, window, cx| {
    if let Some(focus) = window.focused(cx) {
      menu = menu.action_context(focus);
    }
    for item in submenu.items {
      menu = match item {
        OwnedMenuItem::Separator => menu.separator(),
        OwnedMenuItem::Submenu(child) => add_submenu(menu, child, window, cx),
        OwnedMenuItem::Action { name, action, checked, disabled, .. } => {
          let disabled = disabled || !window.is_action_available(action.as_ref(), cx);
          menu.item(PopupMenuItem::new(name).action(action).disabled(disabled).checked(checked))
        },
        OwnedMenuItem::SystemMenu(_) => menu,
      };
    }
    menu.scrollable(true).max_h(window.viewport_size().height - px(48.))
  });
  menu.item(PopupMenuItem::submenu(submenu.name, nested).disabled(submenu.disabled))
}

/// Give the content a definite remaining width. A title row's document
/// content asks for 100%, which otherwise pushes trailing actions off-screen.
#[derive(IntoElement)]
pub(crate) struct TitleRow {
  bar: TitleBar,
  menu_button: bool,
  children: Vec<AnyElement>,
}

impl ParentElement for TitleRow {
  fn extend(&mut self, children: impl IntoIterator<Item = AnyElement>) {
    self.children.extend(children);
  }
}

impl RenderOnce for TitleRow {
  fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
    let id = window.window_handle().window_id();
    let overlays = cx.try_global::<TitleOverlays>();
    let mut bar = self.bar;
    if self.menu_button {
      let popup = overlays.and_then(|overlays| overlays.menus.get(&id));
      bar = bar.child(
        div()
          .flex()
          .flex_shrink_0()
          .items_center()
          .on_mouse_down(MouseButton::Left, |_, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
          })
          .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
          .child(toolbar_button(
            "app-menu",
            Icon::new(IconName::Menu),
            "Menu",
            Some("f10"),
            cx,
            |_, window, cx| open_menu(&OpenMenu, window, cx),
          ))
          .children(popup.cloned().map(|menu| {
            deferred(
              anchored()
                .anchor(Anchor::TopLeft)
                .offset(gpui_kit::point(px(0.), px(24.)))
                .snap_to_window_with_margin(px(6.))
                .child(menu),
            )
          })),
      );
    }
    bar = bar.child(div().flex_1().w_0().min_w_0().h_full().children(self.children));
    if overlays.is_some_and(|overlays| overlays.clipboard.contains_key(&id)) {
      bar = bar.child(deferred(
        div()
          .id("clipboard-notice")
          .debug_selector(|| "clipboard-notice".to_owned())
          .absolute()
          .top(px(42.))
          .left(px(12.))
          .px_3()
          .py_2()
          .rounded_md()
          .shadow_md()
          .bg(cx.theme().popover)
          .text_color(cx.theme().popover_foreground)
          .text_sm()
          .child("Nothing to open on the clipboard"),
      ));
    }
    bar
  }
}

/// The window's one title row, flat in the document's own color. Its close
/// button, which OpenIt draws itself on Linux, asks about unsaved work like
/// every other way of closing.
pub(crate) fn title_bar(cx: &App) -> TitleRow {
  TitleRow {
    bar: TitleBar::new()
      .border_0()
      .bg(cx.theme().background)
      .on_close_window(|_, window, cx| window.dispatch_action(Box::new(CloseWindow), cx)),
    menu_button: MENU_BUTTON,
    children: Vec::new(),
  }
}

/// A tooltip naming what a click does, with its shortcut drawn the platform's
/// way (`⇧⌘E` on macOS, `Ctrl+Shift+E` elsewhere). `shortcut` uses GPUI
/// keystroke syntax, where `secondary` is Cmd on macOS and Ctrl elsewhere.
pub(crate) fn tooltip(
  text: SharedString,
  shortcut: Option<&'static str>,
  window: &mut Window,
  cx: &mut App,
) -> AnyView {
  let os = cx.platform_info().os;
  let key = shortcut.and_then(|keys| match Keystroke::parse_with_os(keys, os) {
    Ok(key) => Some(Kbd::new(key)),
    Err(error) => {
      tracing::error!(%error, keys, "tooltip shortcut does not parse");
      None
    },
  });
  Tooltip::new(text).key_binding(key).build(window, cx)
}

/// One bare icon in the title bar: no frame at rest, a rounded fill on hover
/// that deepens while pressed, and a tooltip naming what a click does. The
/// tooltip's text is also the button's name for screen readers.
pub(crate) fn toolbar_button(
  id: &'static str,
  icon: Icon,
  tip: impl Into<SharedString>,
  shortcut: Option<&'static str>,
  cx: &App,
  on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
  let theme = cx.theme();
  let variant = ButtonCustomVariant::new(cx)
    .color(theme.transparent)
    .hover(theme.list_hover)
    .active(theme.list_hover.opacity(0.7))
    .foreground(theme.foreground);
  let tip: SharedString = tip.into();
  let name = tip.clone();
  div()
    .id(id)
    .flex()
    .flex_shrink_0()
    .tooltip(move |window, cx| tooltip(tip.clone(), shortcut, window, cx))
    .child(
      Button::new(SharedString::new_static(id))
        .custom(variant)
        .small()
        .icon(icon)
        .rounded_md()
        .accessibility_label(name)
        .on_click(on_click),
    )
}

/// The document name in the title bar, with a dirty marker and a chevron.
/// Hover uses the same fill as [`toolbar_button`]; a click lists nearby files.
pub(crate) fn file_name(
  title: impl Into<SharedString>,
  dirty: bool,
  cx: &App,
  on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
  let theme = cx.theme();
  let accent = theme.list_hover;
  let pressed = accent.opacity(0.7);
  let ring = theme.ring;
  let marker = if dirty { " \u{2022}" } else { "" };
  let title: SharedString = title.into();
  let label = format!("{title}{marker}");
  div().flex_1().min_w_0().overflow_hidden().flex().items_center().child(
    div()
      .id("file-name")
      .debug_selector(|| "file-name".to_owned())
      .focusable()
      .tab_stop(true)
      .role(gpui_kit::Role::Button)
      .aria_label(format!("Go to File: {title}"))
      .focus_visible(move |style| style.border_color(ring))
      .border_1()
      .border_color(theme.transparent)
      .flex()
      .min_w_0()
      .max_w_full()
      .overflow_hidden()
      .items_center()
      .gap_1()
      .px_1()
      .rounded_md()
      .cursor_pointer()
      .hover(move |style| style.bg(accent))
      .active(move |style| style.bg(pressed))
      .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
      .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
      .tooltip(|window, cx| {
        let path = crate::window::reported_path(window, cx)
          .map_or_else(|| "Go to File".into(), |path| SharedString::from(path.display().to_string()));
        tooltip(path, Some("secondary-p"), window, cx)
      })
      .on_click(on_click)
      .child(
        div()
          .flex_1()
          .min_w_0()
          .overflow_hidden()
          .text_ellipsis()
          .whitespace_nowrap()
          .text_sm()
          .font_weight(FontWeight::SEMIBOLD)
          .child(label),
      )
      .child(
        Icon::new(IconName::ChevronDown)
          .small()
          .text_color(theme.muted_foreground)
          .flex_shrink_0(),
      ),
  )
}

#[cfg(test)]
mod tests {
  use super::*;
  use gpui_kit::test::TestWindowExt as _;
  use gpui_kit::{FocusHandle, Render, TestAppContext, VisualTestContext, size};

  struct MenuHost(FocusHandle);

  impl Render for MenuHost {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
      let mut bar = title_bar(cx);
      bar.menu_button = true;
      crate::window::window_frame()
        .track_focus(&self.0)
        .flex()
        .flex_col()
        .size_full()
        .child(
          bar.child(
            div()
              .flex()
              .items_center()
              .size_full()
              .child(file_name("a long document name ".repeat(25), false, cx, |_, _, _| {}))
              .child(toolbar_button(
                "edit-document",
                Icon::new(IconName::Eye),
                "Preview",
                None,
                cx,
                |_, _, _| {},
              )),
          ),
        )
    }
  }

  fn host(cx: &mut TestAppContext) -> &mut VisualTestContext {
    cx.update(|cx| {
      gpui_kit::init(cx);
      cx.set_global(crate::settings::AppSettings(openit_core::settings::Settings::default()));
      cx.set_global(crate::settings::SettingsStore::default());
      cx.set_global(crate::theme::ThemeDirs::default());
      crate::theme::init(cx);
      crate::attach_app_handlers(cx);
      #[cfg(target_os = "macos")]
      cx.bind_keys([gpui_kit::KeyBinding::new("f10", OpenMenu, None)]);
    });
    let (_, cx) = cx.add_window_view(|window, cx| {
      let focus = cx.focus_handle();
      window.focus(&focus, cx);
      MenuHost(focus)
    });
    cx.update(gpui_kit::test::TestWindowExt::render_frame);
    cx
  }

  #[gpui_kit::test]
  fn menu_button_and_f10_work_without_a_toolkit_root(cx: &mut TestAppContext) {
    let cx = host(cx);
    let before = cx.update(|window, cx| window.focused(cx));
    cx.update(|window, _| {
      assert_eq!(window.find("app-menu").label(), Some("Menu"));
      assert_eq!(window.find("edit-document").label(), Some("Preview"));
    });
    cx.update(|window, cx| window.click("app-menu", cx));
    cx.run_until_parked();
    cx.update(|window, cx| {
      window.render_frame(cx);
      assert!(
        window
          .find_all("popup-menu")
          .iter()
          .any(gpui_kit::test::ElementSnapshot::visible)
      );
      for (index, menu) in GlobalState::global(cx).app_menus().iter().enumerate() {
        let matches = window.find_all(index);
        assert!(matches.iter().any(|row| row.label() == Some(menu.name.as_ref())), "{matches:?}");
      }
    });
    cx.simulate_keystrokes("escape");
    assert_eq!(before, cx.update(|window, cx| window.focused(cx)));
    cx.simulate_keystrokes("f10 down right enter");
    cx.run_until_parked();
    assert!(cx.pending_prompt().unwrap().0.contains("OpenIt"));
    cx.simulate_prompt_answer("Close");
  }

  #[gpui_kit::test]
  fn a_long_title_leaves_room_for_the_menu_and_document_actions(cx: &mut TestAppContext) {
    let cx = host(cx);
    let handle = cx.update(|window, _| window.window_handle());
    cx.simulate_window_resize(handle, size(px(480.), px(320.)));
    cx.update(gpui_kit::test::TestWindowExt::render_frame);
    let name = cx.debug_bounds("file-name").unwrap();
    let (menu, action) =
      cx.update(|window, _| (window.find("app-menu").bounds(), window.find("edit-document").bounds()));
    assert!(
      menu.right() <= name.left() && name.right() <= action.left(),
      "{menu:?} {name:?} {action:?}"
    );
    assert!(name.size.width > px(40.) && action.right() <= px(480.));
  }
}
