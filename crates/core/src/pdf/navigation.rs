//! Actions safe for a reader: local destinations and web links, never launch or script actions.

use std::collections::{HashMap, HashSet};

use hayro::hayro_syntax::Pdf;
use hayro::hayro_syntax::object::{Array, Dict, MaybeRef, Name, Number, Object, ObjectIdentifier, String as PdfString};

use super::{PdfDocument, RectPt};
use crate::resource::{Resolved, resolve};

/// A destination on a zero-based page. Coordinates are PDF points relative to its crop box.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Destination {
  /// Index in document order.
  pub page: usize,
  /// Left coordinate, if the destination specifies one.
  pub left: Option<f32>,
  /// Top coordinate measured up from the bottom, if specified.
  pub top: Option<f32>,
}

/// A link a reader can follow.
#[derive(Clone, Debug, PartialEq)]
pub enum LinkTarget {
  /// A position in this document.
  Internal(Destination),
  /// An authorized HTTP or HTTPS URL.
  Web(String),
}

/// A clickable region in the unrotated page frame.
#[derive(Debug)]
pub struct Link {
  /// Active rectangle.
  pub rect: RectPt,
  /// What a click opens.
  pub target: LinkTarget,
}

/// A navigable outline item in reading order.
#[derive(Debug)]
pub struct OutlineEntry {
  /// One for a top-level item.
  pub depth: usize,
  /// Decoded bookmark title.
  pub title: String,
  /// Where the section starts.
  pub destination: Destination,
}

impl PdfDocument {
  /// Active links on a page.
  #[must_use]
  pub fn links(&self, page: usize) -> &[Link] {
    self.navigation.links.get(page).map_or(&[], Vec::as_slice)
  }

  /// Bookmarks that point into this document, in outline order.
  #[must_use]
  pub fn outline(&self) -> &[OutlineEntry] {
    &self.navigation.outline
  }
}

pub(super) struct Navigation {
  links: Vec<Vec<Link>>,
  outline: Vec<OutlineEntry>,
}

impl Navigation {
  pub(super) fn read(pdf: &Pdf) -> Self {
    let xref = pdf.xref();
    let catalog = xref.get::<Dict<'_>>(xref.root_id());
    let destinations = Destinations::new(pdf, catalog.as_ref());
    let links = pdf
      .pages()
      .iter()
      .enumerate()
      .map(|(index, page)| {
        let Some(annots) = page.raw().get::<Array<'_>>(b"Annots") else {
          return Vec::new();
        };
        annots
          .filter_iter::<Dict<'_>>()
          .filter_map(|item| destinations.link(index, &item))
          .collect()
      })
      .collect();
    let first = catalog
      .and_then(|root| root.get::<Dict<'_>>(b"Outlines"))
      .and_then(|outline| outline.get::<Dict<'_>>(b"First"));
    let outline = destinations.outline(pdf, first);
    Self { links, outline }
  }
}

struct Destinations {
  pages: HashMap<ObjectIdentifier, usize>,
  origins: Vec<(f32, f32)>,
  names: HashMap<Vec<u8>, Destination>,
}

impl Destinations {
  fn new(pdf: &Pdf, catalog: Option<&Dict<'_>>) -> Self {
    let mut pages = HashMap::new();
    let mut origins = Vec::with_capacity(pdf.pages().len());
    for (index, page) in pdf.pages().iter().enumerate() {
      if let Some(id) = page.raw().obj_id() {
        pages.insert(id, index);
      }
      origins.push(page_origin(page.raw()));
    }
    let mut result = Self { pages, origins, names: HashMap::new() };
    let Some(catalog) = catalog else {
      return result;
    };
    if let Some(dests) = catalog.get::<Dict<'_>>(b"Dests") {
      for key in dests.keys() {
        if let Some(destination) = dests.get::<Object<'_>>(key.as_ref()).and_then(|obj| result.explicit(obj)) {
          result.names.insert(key.to_vec(), destination);
        }
      }
    }
    if let Some(root) = catalog
      .get::<Dict<'_>>(b"Names")
      .and_then(|names| names.get::<Dict<'_>>(b"Dests"))
    {
      result.read_names(pdf, root);
    }
    result
  }

  fn read_names<'a>(&mut self, pdf: &'a Pdf, root: Dict<'a>) {
    let mut pending = vec![root];
    let mut visited = HashSet::new();
    while let Some(node) = pending.pop() {
      if !visited.insert(node.data().as_ptr()) {
        continue;
      }
      if let Some(kids) = node.get::<Array<'_>>(b"Kids") {
        pending.extend(kids.filter_iter::<Dict<'_>>());
      }
      if let Some(names) = node.get::<Array<'_>>(b"Names") {
        // Consume a whole pair before resolving it. A dangling reference is
        // a bad destination, not the end of the leaf.
        let resolve = |entry| match entry {
          MaybeRef::NotRef(value) => Some(value),
          MaybeRef::Ref(id) => pdf.xref().get::<Object<'_>>(id.into()),
        };
        let mut entries = names.raw_iter();
        while let (Some(key), Some(value)) = (entries.next(), entries.next()) {
          if let Some(Object::String(key)) = resolve(key)
            && let Some(target) = resolve(value).and_then(|object| self.explicit(object))
          {
            self.names.insert(key.to_vec(), target);
          }
        }
      }
    }
  }

  fn explicit(&self, object: Object<'_>) -> Option<Destination> {
    let array = match object {
      Object::Dict(dict) => dict.get::<Array<'_>>(b"D")?,
      Object::Array(array) => array,
      _ => return None,
    };
    let mut values = array.raw_iter();
    let page = match values.next()? {
      MaybeRef::Ref(reference) => *self.pages.get(&ObjectIdentifier::from(reference))?,
      MaybeRef::NotRef(Object::Number(n)) => usize::try_from(n.as_i64()).ok()?,
      MaybeRef::NotRef(_) => return None,
    };
    let &(x, y) = self.origins.get(page)?;
    let MaybeRef::NotRef(Object::Name(mode)) = values.next()? else {
      return None;
    };
    let mut coordinate = || match values.next()? {
      MaybeRef::NotRef(Object::Number(n)) => Some(n.as_f32()).filter(|n| n.is_finite()),
      _ => None,
    };
    let (left, top) = match mode.as_ref() {
      b"XYZ" => (coordinate(), coordinate()),
      b"FitH" | b"FitBH" => (None, coordinate()),
      b"FitV" | b"FitBV" => (coordinate(), None),
      b"Fit" | b"FitB" => (None, None),
      b"FitR" => {
        let left = coordinate();
        coordinate()?;
        coordinate()?;
        (left, coordinate())
      },
      _ => return None,
    };
    Some(Destination {
      page,
      left: left.map(|left| left - x),
      top: top.map(|top| top - y),
    })
  }

  fn target(&self, item: &Dict<'_>) -> Option<LinkTarget> {
    let dest = if let Some(dest) = item.get::<Object<'_>>(b"Dest") {
      dest
    } else {
      let action = item.get::<Dict<'_>>(b"A")?;
      match action.get::<Name<'_>>(b"S")?.as_ref() {
        b"GoTo" => action.get::<Object<'_>>(b"D")?,
        b"URI" => {
          let uri = action.get::<PdfString<'_>>(b"URI")?;
          let Resolved::Remote(url) = resolve(std::str::from_utf8(&uri).ok()?, None) else {
            return None;
          };
          return Some(LinkTarget::Web(url.into()));
        },
        _ => return None,
      }
    };
    let destination = match dest {
      Object::Name(key) => *self.names.get(key.as_ref())?,
      Object::String(key) => *self.names.get(key.as_bytes())?,
      other => self.explicit(other)?,
    };
    Some(LinkTarget::Internal(destination))
  }

  fn link(&self, index: usize, item: &Dict<'_>) -> Option<Link> {
    if item.get::<Name<'_>>(b"Subtype")?.as_ref() != b"Link" || item.get::<i32>(b"F").unwrap_or(0) & 0x22 != 0 {
      return None;
    }
    let &(x, y) = self.origins.get(index)?;
    let [x0, y0, x1, y1] = rectangle(item, b"Rect")?;
    let rect = RectPt {
      x: x0.min(x1) - x,
      y: y0.min(y1) - y,
      width: (x1 - x0).abs(),
      height: (y1 - y0).abs(),
    };
    Some(Link { rect, target: self.target(item)? })
  }

  fn outline<'a>(&self, pdf: &'a Pdf, first: Option<Dict<'a>>) -> Vec<OutlineEntry> {
    let mut entries = Vec::new();
    let mut pending = Vec::new();
    let mut visited = HashSet::new();
    if let Some(first) = first {
      pending.push((first, 1_usize));
    }
    while let Some((item, depth)) = pending.pop() {
      if !visited.insert(item.data().as_ptr()) {
        continue;
      }
      // Each sibling is a peer, not an ancestor. Start a fresh reference
      // chain for each hop; the visited set above handles outline cycles.
      let follow = |key: &[u8]| match item.get_raw::<Dict<'_>>(key)? {
        MaybeRef::NotRef(dict) => Some(dict),
        MaybeRef::Ref(id) => pdf.xref().get(id.into()),
      };
      if let Some(next) = follow(b"Next") {
        pending.push((next, depth));
      }
      if let Some(child) = follow(b"First") {
        pending.push((child, depth.saturating_add(1)));
      }
      if let Some(LinkTarget::Internal(destination)) = self.target(&item)
        && let Some(text) = item.get::<PdfString<'_>>(b"Title")
      {
        let title = decode_title(&text);
        if !title.trim().is_empty() {
          entries.push(OutlineEntry { depth, title, destination });
        }
      }
    }
    entries
  }
}

fn rectangle(item: &Dict<'_>, key: &[u8]) -> Option<[f32; 4]> {
  let bounds = item.get::<Array<'_>>(key)?;
  let mut values = bounds.iter::<Number>().map(|value| value.as_f32());
  let result = [values.next()?, values.next()?, values.next()?, values.next()?];
  result.iter().all(|n| n.is_finite()).then_some(result)
}

fn page_origin(page: &Dict<'_>) -> (f32, f32) {
  let mut media = None;
  let mut crop = None;
  let mut parent = Some(page.clone());
  let mut visited = HashSet::new();
  while let Some(node) = parent {
    if !visited.insert(node.data().as_ptr()) {
      break;
    }
    media = media.or_else(|| rectangle(&node, b"MediaBox"));
    crop = crop.or_else(|| rectangle(&node, b"CropBox"));
    if media.is_some() && crop.is_some() {
      break;
    }
    parent = node.get::<Dict<'_>>(b"Parent");
  }
  let lower_left = |[x0, y0, x1, y1]: [f32; 4]| (x0.min(x1), y0.min(y1));
  match (media.map(lower_left), crop.map(lower_left)) {
    (Some((x, y)), Some((left, bottom))) => (x.max(left), y.max(bottom)),
    (Some(origin), None) | (None, Some(origin)) => origin,
    (None, None) => (0., 0.),
  }
}

fn decode_title(bytes: &[u8]) -> String {
  if let Some(utf16) = bytes.strip_prefix(&[0xfe, 0xff]) {
    return char::decode_utf16(utf16.as_chunks::<2>().0.iter().copied().map(u16::from_be_bytes))
      .map(|ch| ch.unwrap_or(char::REPLACEMENT_CHARACTER))
      .collect();
  }
  let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
  std::str::from_utf8(bytes).map_or_else(|_| bytes.iter().copied().map(char::from).collect(), str::to_owned)
}

#[cfg(test)]
mod tests {
  use super::LinkTarget;
  use crate::pdf::{open_pdf, test_support::linked_pdf};

  #[test]
  fn outline_siblings_are_not_limited_by_the_parsers_reference_depth() {
    let document = open_pdf(crate::pdf::test_support::long_outline_pdf().into(), None).unwrap();
    assert_eq!(document.outline().last().unwrap().title, "Chapter 200");
  }

  #[test]
  fn a_dangling_destination_does_not_hide_later_names_or_shift_reversed_page_boxes() {
    let document = open_pdf(linked_pdf().into(), None).unwrap();
    let link = &document.links(0)[0];
    assert_eq!((link.rect.x, link.rect.y), (24., 700.));
  }

  #[test]
  fn local_and_web_links_use_approved_destinations_and_cyclic_outlines_end() {
    let document = open_pdf(linked_pdf().into(), None).unwrap();
    assert_eq!(document.links(0).len(), 2);
    let LinkTarget::Internal(target) = document.links(0)[0].target else {
      panic!("expected contents link")
    };
    assert_eq!(target.page, 1);
    assert_eq!(target.top, Some(600.));
    assert_eq!(document.links(0)[1].target, LinkTarget::Web("https://example.org/read".into()));
    assert!(matches!(document.links(1)[0].target, LinkTarget::Internal(dest) if dest.page == 0));
    assert_eq!(document.outline().len(), 2);
    assert_eq!(document.outline()[1].title, "Café");
    assert_eq!(document.outline()[1].depth, 2);
    assert_eq!(document.outline()[1].destination, target);
  }
}
