//! Source positions from the same GFM parser as the preview. The outline is
//! built only on demand, off the UI thread, including for an editor-only file.
use super::{DocumentView, Mode, Overlay, rope_to_string};
use crate::actions::GoToHeading;
use crate::heading_picker::{Heading, HeadingPicker, HeadingPickerEvent};
use gpui_kit::{AppContext as _, Context, Window};
use markdown::{ParseOptions, mdast::Node};
use openit_core::document::Loaded;
use openit_core::resource::{self, Resolved};
use openit_core::session::SessionId;
use percent_encoding::percent_decode_str;
use std::collections::HashMap;
use std::path::PathBuf;
use unicode_general_category::{GeneralCategory, get_general_category};
use url::Url;

struct Section {
  heading: Heading,
  offset: usize,
}

fn heading_text(node: &Node, text: &mut String) {
  match node {
    Node::Text(value) => text.push_str(&value.value),
    Node::InlineCode(value) => text.push_str(&value.value),
    Node::InlineMath(value) => text.push_str(&value.value),
    _ => {
      if let Some(children) = node.children() {
        for child in children {
          heading_text(child, text);
        }
      }
    },
  }
}

fn sections(source: &str) -> Vec<Section> {
  let mut options = ParseOptions::gfm();
  options.constructs.frontmatter = true;
  let Ok(root) = markdown::to_mdast(source, &options) else {
    return Vec::new();
  };
  let mut sections = Vec::new();
  let mut stack = vec![&root];
  while let Some(node) = stack.pop() {
    if let Node::Heading(heading) = node {
      let Some(position) = node.position() else {
        continue;
      };
      let mut title = String::new();
      heading_text(node, &mut title);
      sections.push(Section {
        heading: Heading {
          depth: usize::from(heading.depth.saturating_sub(1)),
          title: title.into(),
        },
        offset: position.start.offset,
      });
    } else if let Some(children) = node.children() {
      stack.extend(children.iter().rev());
    }
  }
  sections
}

fn slug(title: &str, used: &mut HashMap<String, usize>) -> String {
  use GeneralCategory::{
    ConnectorPunctuation, DecimalNumber, EnclosingMark, LetterNumber, LowercaseLetter, ModifierLetter, NonspacingMark,
    OtherLetter, OtherNumber, SpacingMark, TitlecaseLetter, UppercaseLetter,
  };
  let base: String = title
    .to_lowercase()
    .chars()
    .filter_map(|ch| {
      if ch == ' ' {
        Some('-')
      } else if ch == '-'
        || matches!(
          get_general_category(ch),
          UppercaseLetter
            | LowercaseLetter
            | TitlecaseLetter
            | ModifierLetter
            | OtherLetter
            | DecimalNumber
            | LetterNumber
            | OtherNumber
            | ConnectorPunctuation
            | EnclosingMark
            | NonspacingMark
            | SpacingMark
        )
      {
        Some(ch)
      } else {
        None
      }
    })
    .collect();
  let mut candidate = base.clone();
  while used.contains_key(&candidate) {
    let count = used.entry(base.clone()).or_default();
    *count += 1;
    candidate = format!("{base}-{count}");
  }
  used.insert(candidate.clone(), 0);
  candidate
}

impl DocumentView {
  pub(crate) fn open_at(
    path: PathBuf,
    loaded: Loaded,
    fragment: Option<String>,
    window: &mut Window,
    cx: &mut Context<Self>,
  ) -> Self {
    let mut view = Self::open(path, loaded, SessionId::new(), window, cx);
    if let Some(fragment) = fragment {
      view.go_to_fragment(fragment, window, cx);
    }
    view
  }

  pub(super) fn go_to_heading(&mut self, _: &GoToHeading, window: &mut Window, cx: &mut Context<Self>) {
    if let Some(Overlay::Heading(picker)) = &self.overlay {
      picker.update(cx, |picker, cx| picker.focus(window, cx));
      return;
    }
    self.navigate(None, window, cx);
  }

  pub(crate) fn go_to_fragment(&mut self, fragment: String, window: &mut Window, cx: &mut Context<Self>) {
    if fragment.is_empty() {
      self.jump_to_heading(0, window, cx);
    } else {
      self.navigate(Some(fragment), window, cx);
    }
  }

  fn navigate(&mut self, fragment: Option<String>, window: &Window, cx: &Context<Self>) {
    let Some(snapshot) = self.snapshot(cx) else {
      return;
    };
    self.outline_task = Some(cx.spawn_in(window, async move |view, cx| {
      let (outline, target) = cx
        .background_spawn(async move {
          let outline = sections(&rope_to_string(&snapshot.text));
          let target = fragment.map(|fragment| {
            let mut used = HashMap::new();
            outline
              .iter()
              .find(|item| slug(&item.heading.title, &mut used) == fragment)
              .map(|item| item.offset)
              .ok_or(fragment)
          });
          (outline, target)
        })
        .await;
      let _ = view.update_in(cx, |view, window, cx| {
        if snapshot.revision != view.session.revision {
          return;
        }
        if let Some(target) = target {
          match target {
            Ok(offset) => view.jump_to_heading(offset, window, cx),
            Err(fragment) => view.show_notice(format!("No heading matches #{fragment}.").into(), None, cx),
          }
        } else if outline.is_empty() {
          view.show_notice("This document has no headings.".into(), None, cx);
        } else {
          view.show_outline(outline, window, cx);
        }
      });
    }));
  }

  fn show_outline(&mut self, outline: Vec<Section>, window: &mut Window, cx: &mut Context<Self>) {
    let position = match self.mode {
      Mode::Preview => self.reading_position(cx).unwrap_or_default(),
      Mode::Edit => self.editor.as_ref().map_or(0, |editor| editor.read(cx).cursor()),
    };
    let current = outline.iter().rposition(|item| item.offset <= position);
    let (headings, offsets): (Vec<_>, Vec<_>) = outline.into_iter().map(|item| (item.heading, item.offset)).unzip();
    self.dismiss_overlay(window, cx);
    let picker = cx.new(|cx| HeadingPicker::new(headings, current, window, cx));
    let revision = self.session.revision;
    self.overlay_subscription = Some(cx.subscribe_in(&picker, window, move |view, _, event, window, cx| {
      view.close_overlay(window, cx);
      if let HeadingPickerEvent::Pick(index) = event
        && let Some(&offset) = offsets.get(*index)
      {
        if revision == view.session.revision {
          view.jump_to_heading(offset, window, cx);
        } else {
          view.go_to_heading(&GoToHeading, window, cx);
        }
      }
    }));
    self.overlay = Some(Overlay::Heading(picker));
    cx.notify();
  }

  fn jump_to_heading(&mut self, offset: usize, window: &mut Window, cx: &mut Context<Self>) {
    self.pending_top = Some(offset);
    if self.mode == Mode::Edit {
      self
        .ensure_editor(window, cx)
        .update(cx, |editor, cx| editor.set_selected_range(offset..offset, cx));
    }
    self.focus_surface(window, cx);
    cx.notify();
  }

  pub(super) fn follow_link(&mut self, target: &str, window: &mut Window, cx: &mut Context<Self>) {
    let url = Url::parse(target).ok();
    if url
      .as_ref()
      .is_some_and(|url| matches!(url.scheme(), "http" | "https" | "mailto"))
    {
      cx.open_url(target);
      return;
    }
    let (file, fragment) = target.split_once('#').map_or((target, None), |(file, fragment)| {
      (file, Some(percent_decode_str(fragment).decode_utf8_lossy().into_owned()))
    });
    if file.is_empty()
      && let Some(fragment) = fragment
    {
      self.go_to_fragment(fragment, window, cx);
      return;
    }
    let path = if let Some(url) = url.filter(|url| url.scheme() == "file") {
      url.to_file_path().ok()
    } else {
      let file = file.split_once('?').map_or(file, |(name, _)| name);
      match resource::resolve(file, self.path().parent()) {
        Resolved::Local(path) => Some(path),
        Resolved::Denied(reason) => {
          self.show_notice(format!("Cannot open link: {reason}.").into(), None, cx);
          return;
        },
        Resolved::Remote(_) => None,
      }
    };
    let Some(path) = path else {
      self.show_notice("Cannot open this file link.".into(), None, cx);
      return;
    };
    if path == self.path() {
      self.go_to_fragment(fragment.unwrap_or_default(), window, cx);
      return;
    }
    cx.spawn(async move |view, cx| {
      let (path, metadata) = cx
        .background_spawn(async move {
          let metadata = path.metadata();
          (path, metadata)
        })
        .await;
      if metadata.as_ref().is_ok_and(std::fs::Metadata::is_file) {
        cx.update(|cx| crate::window::open_document_at(path, fragment, crate::handoff::OpenOrigin::Link(view), cx));
      } else {
        let _ = view.update(cx, |view, cx| {
          let name = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy();
          let (message, reveal) = match metadata {
            Ok(meta) if meta.is_dir() => (format!("This link points to a folder: {name}"), Some(path)),
            Ok(_) => (format!("This link does not point to a file: {name}"), None),
            Err(error) => (format!("Cannot open {name}: {}", error.kind()), None),
          };
          view.show_notice(message.into(), reveal, cx);
        });
      }
    })
    .detach();
  }
}
