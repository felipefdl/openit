//! `TextView` aligns images, but its image links have no Tab stop or destination tooltip.
//! Keep named targets for README rows. Mixed paragraphs use the native renderer.
use super::{DocumentView, tooltip};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::text::{MarkdownExtensions, MarkdownNode, MarkdownParseContext};
use gpui_kit::prelude::*;
use gpui_kit::{Context, DefiniteLength, Role, SharedString, SharedUri, div, img, px, relative};
use html5ever::{QualName, local_name, namespace_url, ns, parse_fragment, tendril::TendrilSink as _};
use markdown::mdast::Node;
use markup5ever_rcdom::{Handle, NodeData, RcDom};

struct Picture {
  src: SharedUri,
  alt: SharedString,
  link: Option<SharedString>,
  width: Option<DefiniteLength>,
  height: Option<DefiniteLength>,
}

type Rows = Vec<Vec<Picture>>;

fn dimension(value: &str) -> Option<DefiniteLength> {
  let value = value.trim();
  let n = value.trim_end_matches("px").trim_end_matches('%').parse::<f32>().ok()?;
  if !n.is_finite() || n <= 0. {
    return None;
  }
  Some(if value.ends_with('%') {
    relative(n.min(100.) / 100.)
  } else {
    px(n).into()
  })
}

fn fragment(source: &str) -> Option<RcDom> {
  let context = QualName::new(None, ns!(html), local_name!("body"));
  let dom = parse_fragment(RcDom::default(), html5ever::ParseOpts::default(), context, Vec::new()).one(source);
  dom.errors.is_empty().then_some(dom)
}

fn attr(node: &Handle, key: &str) -> Option<String> {
  let NodeData::Element { attrs, .. } = &node.data else {
    return None;
  };
  attrs
    .borrow()
    .iter()
    .find(|attr| attr.name.local.as_ref() == key)
    .map(|attr| attr.value.to_string())
}

fn centered(node: &Handle) -> bool {
  attr(node, "align").is_some_and(|value| value.trim().eq_ignore_ascii_case("center"))
}

fn html_rows(node: &Handle, rows: &mut Rows, center: bool, link: Option<&SharedString>) -> Option<()> {
  let mut centered_here = center;
  let mut destination = None;
  match &node.data {
    NodeData::Document => {},
    NodeData::Text { contents } if contents.borrow().trim().is_empty() => return Some(()),
    NodeData::Element { name, .. } => match name.local.as_ref() {
      "html" => {},
      "p" | "div" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" if centered(node) && !center => {
        centered_here = true;
        if rows.last().is_some_and(|row| !row.is_empty()) {
          rows.push(Vec::new());
        }
      },
      "a" if center && link.is_none() => destination = Some(SharedString::from(attr(node, "href")?)),
      "br" if center => rows.push(Vec::new()),
      "img" if center => rows.last_mut()?.push(Picture {
        src: attr(node, "src")?.into(),
        alt: attr(node, "alt").unwrap_or_default().into(),
        link: link.cloned(),
        width: attr(node, "width").as_deref().and_then(dimension),
        height: attr(node, "height").as_deref().and_then(dimension),
      }),
      _ => return None,
    },
    _ => return None,
  }
  for child in node.children.borrow().iter() {
    html_rows(child, rows, centered_here, destination.as_ref().or(link))?;
  }
  Some(())
}

// A blank line after a div opener lets GFM parse its body as Markdown. The
// toolkit hands its block parsers the inner paragraph, not the enclosing div.
fn in_centered_div(prefix: &str) -> bool {
  let mut closed = 0_usize;
  for line in prefix.lines().rev() {
    let line = line.trim();
    if line.eq_ignore_ascii_case("</div>") {
      closed += 1;
    } else if line.get(..4).is_some_and(|tag| tag.eq_ignore_ascii_case("<div"))
      && line.ends_with('>')
      && line.matches('>').count() == 1
    {
      if closed > 0 {
        closed -= 1;
        continue;
      }
      return fragment(&format!("{line}</div>")).is_some_and(|dom| {
        dom
          .document
          .children
          .borrow()
          .first()
          .is_some_and(|root| root.children.borrow().first().is_some_and(centered))
      });
    }
  }
  false
}

fn markdown_rows(children: &[Node], rows: &mut Rows, link: Option<&SharedString>) -> Option<()> {
  for child in children {
    match child {
      Node::Text(text) if text.value.trim().is_empty() => {},
      Node::Break(_) => rows.push(Vec::new()),
      Node::Html(html) if matches!(html.value.as_str(), "<br>" | "<br/>" | "<br />") => rows.push(Vec::new()),
      Node::Image(image) => rows.last_mut()?.push(Picture {
        src: image.url.clone().into(),
        alt: image.alt.clone().into(),
        link: link.cloned(),
        width: None,
        height: None,
      }),
      Node::Link(anchor) if link.is_none() => markdown_rows(&anchor.children, rows, Some(&anchor.url.clone().into()))?,
      _ => return None,
    }
  }
  Some(())
}

fn parse(node: &Node, cx: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
  let source = cx.node_source(node)?;
  let inside_div = || {
    in_centered_div(
      cx.source()
        .get(..node.position().map_or(0, |p| p.start.offset))
        .unwrap_or_default(),
    )
  };
  let mut rows = vec![Vec::new()];
  match node {
    Node::Html(html)
      if html
        .value
        .as_bytes()
        .windows(4)
        .any(|bytes| bytes.eq_ignore_ascii_case(b"<img")) =>
    {
      let dom = fragment(&html.value)?;
      html_rows(&dom.document, &mut rows, inside_div(), None)?;
    },
    Node::Paragraph(p) if source.contains("![") => {
      markdown_rows(&p.children, &mut rows, None)?;
      if !inside_div() {
        return None;
      }
    },
    _ => return None,
  }
  if rows.iter().all(Vec::is_empty) {
    return None;
  }
  let text = rows
    .iter()
    .flatten()
    .map(|image| image.alt.as_ref())
    .collect::<Vec<_>>()
    .join(" ");
  Some(MarkdownNode::new("centered-images", rows).text(text).markdown(source))
}

pub(super) fn register(extensions: MarkdownExtensions, cx: &Context<DocumentView>) -> MarkdownExtensions {
  let owner = cx.weak_entity();
  extensions
    .block_parser(parse)
    .block_renderer("centered-images", move |node, _, cx| {
      let ring = cx.theme().ring;
      let offset = node.source_range().map_or(0, |range| range.start);
      let mut block = div().id(("image-block", offset)).w_full().flex().flex_col().gap_1();
      if let Some(rows) = node.data::<Rows>() {
        for (i, images) in rows.iter().enumerate() {
          let mut row = div().id(i).w_full().flex().flex_wrap().items_center().justify_center().gap_1();
          for (j, image) in images.iter().enumerate() {
            let alt = image.alt.clone();
            let element = img(image.src.clone())
              .id("image")
              .max_w_full()
              .debug_selector(|| "centered-image".to_owned())
              .when_some(image.width, gpui_kit::Styled::w)
              .when_some(image.height, gpui_kit::Styled::h)
              .with_fallback(move || div().child(alt.clone()).into_any_element());
            let wrapper = div()
              .id(j)
              .max_w_full()
              .role(Role::Image)
              .aria_label(image.alt.clone())
              .child(element);
            row = row.child(wrapper.when_some(image.link.clone(), |wrapper, link| {
              let view = owner.clone();
              let destination = link.clone();
              wrapper
                .role(Role::Link)
                .focusable()
                .tab_stop(true)
                .focus_visible(move |style| style.border_1().border_color(ring))
                .cursor_pointer()
                .tooltip(move |window, cx| tooltip(destination.clone(), None, window, cx))
                .on_click(move |_, window, cx| {
                  let _ = view.update(cx, |view, cx| view.follow_link(&link, window, cx));
                })
            }));
          }
          block = block.child(row);
        }
      }
      block
    })
}
