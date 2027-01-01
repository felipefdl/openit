//! Follow links and outline destinations in the same page coordinate system as the painter.

use std::ops::Range;

use gpui_kit::prelude::*;
use gpui_kit::{Context, IntoElement, Role, Window, div, point, px};
use openit_core::pdf::{Destination, LinkTarget, RectPt};

use super::{PAGE_GAP, PdfView, Prompt};
use crate::actions::GoToHeading;
use crate::heading_picker::{Heading, HeadingPicker, HeadingPickerEvent};
use crate::title_bar::tooltip;

impl PdfView {
  /// Only visible annotations become elements. Their hitboxes, cursor, tooltip
  /// and accessible link action stay together even on a rotated page.
  pub(super) fn link_regions(&self, visible: Range<usize>, cx: &Context<Self>) -> Vec<impl IntoElement + use<>> {
    let mut regions = Vec::new();
    let Some((layout, viewport)) = self.layout() else {
      return regions;
    };
    let Some(document) = self.document() else {
      return regions;
    };
    let scale = self.scale();
    for page in visible {
      let Some((geometry, bounds)) = document.pages().get(page).zip(layout.pages.get(page)) else {
        continue;
      };
      for (index, link) in document.links(page).iter().enumerate() {
        let rect = geometry.to_display(link.rect);
        let origin = bounds.origin - self.position + point(px(rect.x * scale), px(rect.y * scale));
        let width = px(rect.width * scale);
        let height = px(rect.height * scale);
        if origin.x >= viewport.size.width
          || origin.y >= viewport.size.height
          || origin.x + width <= px(0.)
          || origin.y + height <= px(0.)
        {
          continue;
        }
        let label = match &link.target {
          LinkTarget::Internal(destination) => format!("Go to page {}", destination.page.saturating_add(1)),
          LinkTarget::Web(url) => url.clone(),
        };
        let target = link.target.clone();
        regions.push(
          div()
            .id(gpui_kit::SharedString::from(format!("pdf-link-{page}-{index}")))
            .absolute()
            .left(origin.x)
            .top(origin.y)
            .w(width)
            .h(height)
            .role(Role::Link)
            .aria_label(label.clone())
            .cursor_pointer()
            .tooltip(move |window, cx| tooltip(label.clone().into(), None, window, cx))
            .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |view, _, window, cx| {
              window.focus(&view.focus, cx);
              match &target {
                LinkTarget::Web(url) => cx.open_url(url),
                LinkTarget::Internal(destination) => view.go_to_destination(*destination, cx),
              }
            })),
        );
      }
    }
    regions
  }

  fn destination_position(&self, destination: Destination) -> Option<gpui_kit::Point<gpui_kit::Pixels>> {
    let (layout, _) = self.layout()?;
    let geometry = self.document()?.pages().get(destination.page)?;
    let bounds = layout.pages.get(destination.page)?;
    let mut position = point(self.position.x, bounds.origin.y - px(PAGE_GAP));
    if destination.left.is_some() || destination.top.is_some() {
      let rect = geometry.to_display(RectPt {
        x: destination.left.unwrap_or_default(),
        y: destination.top.unwrap_or(geometry.height),
        width: 0.,
        height: 0.,
      });
      let (x, y) = if matches!(geometry.rotation, 90 | 270) {
        (destination.top, destination.left)
      } else {
        (destination.left, destination.top)
      };
      if x.is_some() {
        position.x = bounds.origin.x + px(rect.x.mul_add(self.scale(), -PAGE_GAP));
      }
      if y.is_some() {
        position.y += px(rect.y * self.scale());
      }
    }
    Some(position)
  }

  fn go_to_destination(&mut self, destination: Destination, cx: &mut Context<Self>) {
    if let Some(mut position) = self.destination_position(destination) {
      position.y -= self.find_inset();
      self.set_scroll(position, cx);
    }
  }

  pub(super) fn open_headings(&mut self, _: &GoToHeading, window: &mut Window, cx: &mut Context<Self>) {
    if let Some(Prompt::Heading(picker)) = &self.prompt {
      picker.update(cx, |picker, cx| picker.focus(window, cx));
      return;
    }
    let Some(document) = self.document() else {
      return;
    };
    let outline = document.outline();
    if outline.is_empty() {
      self.notice = Some("This PDF has no outline".to_owned());
      cx.notify();
      return;
    }
    let top = self.position.y + self.find_inset();
    let current = outline.iter().rposition(|entry| {
      self
        .destination_position(entry.destination)
        .is_some_and(|position| position.y <= top + px(1.))
    });
    let headings = outline
      .iter()
      .map(|entry| Heading {
        title: entry.title.clone().into(),
        depth: entry.depth.saturating_sub(1),
      })
      .collect();
    self.finish_preview(window, cx);
    let picker = cx.new(|cx| HeadingPicker::new(headings, current, window, cx));
    self.prompt_subscription = Some(cx.subscribe_in(&picker, window, |view, _, event, window, cx| {
      if let HeadingPickerEvent::Pick(index) = event
        && let Some(entry) = view.document().and_then(|document| document.outline().get(*index))
      {
        view.go_to_destination(entry.destination, cx);
      }
      view.close_prompt(window, cx);
    }));
    self.prompt = Some(Prompt::Heading(picker));
    cx.notify();
  }
}
