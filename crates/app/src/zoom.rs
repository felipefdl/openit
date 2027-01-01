//! Zoom behavior shared by images and PDF pages.

use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::{Anchor, Context, FocusHandle, IntoElement};

use crate::actions::{ActualSize, ZoomToFit};

/// A discrete step stops at actual size rather than skipping past it.
pub(crate) fn step(scale: f32, factor: f32) -> f32 {
  let next = scale * factor;
  if (scale < 1. && next > 1.) || (scale > 1. && next < 1.) {
    1.
  } else {
    next
  }
}

/// The percentage in a viewer's status bar. Route the menu's actions back to
/// the surface even when the user opened the menu from the keyboard.
pub(crate) fn menu<T: 'static>(
  percent: u32,
  fit: &'static str,
  focus: &FocusHandle,
  cx: &Context<T>,
  double: fn(&mut T, &mut Context<T>),
) -> impl IntoElement + use<T> {
  let view = cx.weak_entity();
  let focus = focus.clone();
  Button::new("status-zoom")
    .ghost()
    .xsmall()
    .tab_stop(true)
    .label(format!("{percent}%"))
    .accessibility_label(format!("Zoom: {percent}%"))
    .dropdown_menu_with_anchor(Anchor::BottomRight, move |menu, _, _| {
      let view = view.clone();
      menu
        .accessibility_label("Zoom")
        .action_context(focus.clone())
        .menu(fit, Box::new(ZoomToFit))
        .menu("100%", Box::new(ActualSize))
        .item(PopupMenuItem::new("200%").on_click(move |_, _, cx| {
          let _ = view.update(cx, double);
        }))
    })
}

#[cfg(test)]
mod tests {
  use super::step;

  #[test]
  fn crossing_actual_size_stops_once_in_either_direction() {
    for (before, factor) in [(0.9, 1.25), (1.1, 0.8)] {
      let actual = step(before, factor);
      assert!((actual - 1.).abs() < f32::EPSILON);
      assert!((step(actual, factor) - factor).abs() < f32::EPSILON);
    }
  }
}
