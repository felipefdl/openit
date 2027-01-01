use super::{DocumentView, TextView, TextViewState, tooltip};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::clipboard::Clipboard;
use gpui_kit::component::text::{FrontmatterPlugin, MarkdownExtensions, MarkdownPlugin as _, TaskToggleEvent};
use gpui_kit::prelude::{InteractiveElement as _, StatefulInteractiveElement as _};
use gpui_kit::{AnyImageCache, App, Entity, ImageSource, IntoElement, Resource};
use gpui_kit::{Context, ParentElement as _, Styled as _, Window, div};

fn extensions(cx: &Context<DocumentView>) -> MarkdownExtensions {
  // DescriptionList sets only its label to text_sm. Give both cells the same line height.
  let extensions = MarkdownExtensions::default()
    .frontmatter()
    .plugin(FrontmatterPlugin)
    .block_renderer(FrontmatterPlugin.name(), |node, window, cx| {
      div().text_sm().child(FrontmatterPlugin.render(node, window, cx))
    });
  let extensions =
    ["Note", "Tip", "Important", "Warning", "Caution"]
      .into_iter()
      .fold(extensions, |extensions, title| {
        extensions.block_surface(title, move |_, cx| {
          let theme = cx.theme();
          let color = match title {
            "Tip" => theme.success,
            "Important" => theme.link,
            "Warning" => theme.warning,
            "Caution" => theme.danger,
            _ => theme.info,
          };
          div().border_l_4().border_color(color).pl_4().py_1().child(
            div()
              .mb_1()
              .text_color(color)
              .font_weight(gpui_kit::FontWeight::SEMIBOLD)
              .child(title),
          )
        })
      });
  super::pictures::register(extensions, cx)
}

impl DocumentView {
  pub(super) fn markdown_view(&self, preview: &Entity<TextViewState>, cx: &Context<Self>) -> TextView {
    let tasks = cx.weak_entity();
    let links = cx.weak_entity();
    let cache = AnyImageCache::from(self.image_cache.clone());
    TextView::new(preview)
      .markdown_extensions(self.preview_extensions.get_or_init(|| extensions(cx)).clone())
      // Returning the same URI lets TextView decode data URLs before the document policy sees them.
      .image_source(move |uri| {
        let cache = cache.clone();
        let resource = Resource::Uri(uri.clone());
        ImageSource::from(move |window: &mut Window, cx: &mut App| cache.load(&resource, window, cx))
      })
      .code_block_actions(|block, _, _| {
        div().debug_selector(|| "copy-code".to_owned()).child(
          Clipboard::new("copy-code")
            .value(block.code())
            .tooltip("Copy Code")
            .accessibility_label("Copy Code"),
        )
      })
      .on_task_toggle(move |event, window, cx| {
        let _ = tasks.update(cx, |view, cx| view.toggle_task(event, window, cx));
      })
      .link_tooltip(|url, window, cx| tooltip(url.clone(), None, window, cx))
      .on_link_click(move |url, _, window, cx| {
        let _ = links.update(cx, |view, cx| view.follow_link(url, window, cx));
      })
  }

  pub(super) fn image_problem(&self, cx: &App) -> Option<impl IntoElement + use<>> {
    let cache = self.image_cache.clone();
    let problem = cache.read(cx).problem()?.clone();
    Some(
      div()
        .id("image-problem")
        .min_w_0()
        .truncate()
        .text_color(cx.theme().foreground)
        .child(problem)
        .tooltip(move |window, cx| tooltip(cache.read(cx).problem_details().into(), None, window, cx)),
    )
  }

  pub(super) fn toggle_task(&mut self, event: &TaskToggleEvent, window: &mut Window, cx: &mut Context<Self>) {
    // A large document can still be painting the previous parse. Never apply
    // its source range to different text.
    let Some(preview) = self.preview.as_ref() else {
      return;
    };
    if self.preview_revision != Some(self.session.revision) || preview.read(cx).is_parsing() {
      return;
    }
    let marker = event.marker_range();
    let replacement = if event.checked() { "x" } else { " " };
    self.pending_top = self.reading_position(cx);
    self.ensure_editor(window, cx).update(cx, |editor, cx| {
      let selections = editor.selections();
      editor.begin_undo_group();
      editor.replace_ranges([(marker.start + 1..marker.end - 1, replacement)], window, cx);
      editor.set_selections(selections, cx);
      editor.end_undo_group();
    });
    self.focus_surface(window, cx);
  }
}
