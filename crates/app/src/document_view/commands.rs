use super::{DocumentView, Mode, PREVIEW_SPACER, PermissionPrompt, toolbar_button};
use crate::actions::{GoToLine, NextMatch, NextProblem, PreviousMatch, PreviousProblem};
use gpui_kit::component::button::Button;
use gpui_kit::component::input::{Copy, Escape, Replace, Search};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _};
use gpui_kit::prelude::{InteractiveElement as _, StatefulInteractiveElement as _};
use gpui_kit::{ClipboardItem, Context, Div, IntoElement, ParentElement as _, SharedString, Styled as _, Window, div};

impl DocumentView {
  pub(super) fn commands(&self, root: Div, cx: &Context<Self>) -> Div {
    let root = root
      .on_action(cx.listener(Self::next_match))
      .on_action(cx.listener(Self::previous_match));
    if self.showing_changes() {
      return root;
    }
    let root = root
      .on_action(cx.listener(Self::open_find))
      .on_action(cx.listener(|this, _: &Search, window, cx| this.open_find(&crate::actions::Find, window, cx)))
      .on_action(cx.listener(|this, _: &Escape, window, cx| {
        if this.find.is_some() && this.overlay.is_none() {
          this.close_find(window, cx);
        } else {
          cx.propagate();
        }
      }));
    if self.mode == Mode::Preview {
      return root.capture_action(cx.listener(|this, _: &Copy, window, cx| {
        // The toolkit's Select All includes the layout-only end spacer in
        // source mode. Only intercept a full-document copy from this surface.
        let Some(preview) = this.preview.as_ref().map(|preview| preview.read(cx)) else {
          return;
        };
        if preview.focus_handle().is_focused(window)
          && let Some(selection) = preview.selected_source_range()
          && selection.start == 0
          && selection.end == preview.rendered_text().source().len()
          && let Some(source) = preview.rendered_text().source().strip_suffix(PREVIEW_SPACER)
        {
          cx.write_to_clipboard(ClipboardItem::new_string(source.to_owned()));
          cx.stop_propagation();
        }
      }));
    }
    root
      .on_action(cx.listener(|this, _: &GoToLine, window, cx| this.open_go_to_line(window, cx)))
      .on_action(cx.listener(|this, _: &NextProblem, window, cx| this.step_problem(true, window, cx)))
      .on_action(cx.listener(|this, _: &PreviousProblem, window, cx| this.step_problem(false, window, cx)))
      .on_action(cx.listener(|this, _: &Replace, window, cx| this.open_replace(window, cx)))
  }

  fn step_problem(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
    let editor = self.ensure_editor(window, cx);
    let state = editor.read(cx);
    let cursor = state.cursor();
    // A schema validator need not report problems in source order.
    let problems = state
      .diagnostics()
      .into_iter()
      .flat_map(gpui_kit::base::input::DiagnosticSet::iter);
    let problem = if forward {
      problems.min_by_key(|issue| (issue.range.start <= cursor, issue.range.start))
    } else {
      problems.max_by_key(|issue| (issue.range.start < cursor, issue.range.start))
    };
    let Some(problem) = problem else {
      self.show_notice("No problems found.".into(), None, cx);
      return;
    };
    let position = problem.diagnostic.range.start;
    let message = problem.message.clone();
    self.dismiss_find(window, cx);
    editor.update(cx, |state, cx| {
      state.set_cursor_position(position, window, cx);
      state.focus(window, cx);
    });
    self.show_notice(message, None, cx);
  }

  pub(super) fn change_controls(cx: &Context<Self>) -> impl IntoElement {
    div()
      .flex()
      .items_center()
      .gap_1()
      .child(toolbar_button(
        "change-previous",
        Icon::new(IconName::ChevronUp),
        "Previous Change",
        Some("secondary-shift-g"),
        cx,
        cx.listener(|this, _, window, cx| this.previous_match(&PreviousMatch, window, cx)),
      ))
      .child(toolbar_button(
        "change-next",
        Icon::new(IconName::ChevronDown),
        "Next Change",
        Some("secondary-g"),
        cx,
        cx.listener(|this, _, window, cx| this.next_match(&NextMatch, window, cx)),
      ))
  }

  pub(super) fn render_permission_bar(&self, cx: &Context<Self>) -> Option<impl IntoElement> {
    let requests = self.requests.read(cx);
    let family = requests.pending.first()?.family.clone();
    let count = requests.pending.len();
    let theme = cx.theme();
    let bar = div()
      .flex()
      .items_center()
      .gap_2()
      .h_8()
      .flex_shrink_0()
      .px_3()
      .border_t_1()
      .border_color(theme.border)
      .bg(theme.muted)
      .text_xs();
    let message = |text: SharedString| {
      div()
        .id("permission-question")
        .flex_1()
        .min_w_0()
        .truncate()
        .child(text.clone())
        .tooltip(move |window, cx| super::tooltip(text.clone(), None, window, cx))
    };
    let button =
      |id: &'static str, label: &'static str| Button::new(id).small().label(label).tab_stop(true).flex_shrink_0();
    if self.permission_prompt == PermissionPrompt::ConfirmAlways {
      return Some(
        bar
          .child(message("Allow remote content from all sites in every document?".into()))
          .child(
            button("allow-always-cancel", "Cancel").on_click(cx.listener(|this, _, window, cx| {
              this.set_permission_prompt(PermissionPrompt::Families, cx);
              this.focus_surface(window, cx);
            })),
          )
          .child(
            button("allow-always-confirm", "Allow everywhere")
              .tooltip("Turn this off in Settings... in the OpenIt menu")
              .on_click(cx.listener(|this, _, window, cx| {
                this.answer_always(cx);
                this.focus_surface(window, cx);
              })),
          ),
      );
    }
    let question = if count > 1 {
      format!("{family} and {} more sites want to load content.", count - 1)
    } else {
      format!("Load content from {family}?")
    };
    Some(
      bar
        .child(message(question.into()))
        .child(
          button("decline-families", "Not now")
            .tooltip("Keep remote content blocked in this document")
            .on_click(cx.listener(|this, _, window, cx| {
              this.decline_families(cx);
              this.focus_surface(window, cx);
            })),
        )
        .child(
          button("allow-family", "Allow")
            .accessibility_label(format!("Allow {family}"))
            .tooltip(format!("Always allow {family} and its subdomains"))
            .on_click(cx.listener(move |this, _, window, cx| {
              this.answer_family(family.clone(), cx);
              this.focus_surface(window, cx);
            })),
        )
        .child(
          button("allow-always", "Always allow...")
            .tooltip("Allow remote content in every document")
            .on_click(cx.listener(|this, _, window, cx| {
              this.set_permission_prompt(PermissionPrompt::ConfirmAlways, cx);
              this.focus_surface(window, cx);
            })),
        ),
    )
  }
}
