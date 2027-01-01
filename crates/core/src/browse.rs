//! One-directory listing, path query parsing, and fuzzy ranking for nearby files.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use nucleo_matcher::pattern::{Atom, AtomKind, CaseMatching, Normalization};
use nucleo_matcher::{Config, Matcher, Utf32Str};

use crate::error::Error;
use crate::kind::{DocumentKind, detect};

/// Maximum number of ranked rows returned to the picker.
const RANK_LIMIT: usize = 100;

/// A directory entry the nearby-files picker can show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
  /// File or directory name without a trailing slash.
  pub name: String,
  /// Whether this entry is a directory after following symbolic links.
  pub is_dir: bool,
  /// Kind from the file name.
  pub kind: DocumentKind,
}

/// Split `input` at its last `/` or `\` into a directory and a search needle.
///
/// The left side may contain `..`, start with `~` for the home directory, or be absolute.
/// A trailing `/` yields an empty needle. This function does not touch the filesystem.
pub fn parse(input: &str, root: &Path) -> (PathBuf, String) {
  let Some((left, needle)) = input.rsplit_once(['/', '\\']) else {
    return (root.to_path_buf(), input.to_owned());
  };
  let normalized;
  let left = if left.contains('\\') {
    normalized = left.replace('\\', "/");
    normalized.as_str()
  } else {
    left
  };
  let dir = match left.as_bytes() {
    [] => PathBuf::from("/"),
    [drive, b':'] if drive.is_ascii_alphabetic() => PathBuf::from(format!("{left}/")),
    [drive, b':', b'/', ..] if drive.is_ascii_alphabetic() => normalize(Path::new(left)),
    _ => normalize(&resolve_dir(left, root)),
  };
  (dir, needle.to_owned())
}

/// Collapse `.` and `..` components lexically, so the picker shows `/tmp/` rather
/// than `/tmp/dir/../`. Symbolic links are not consulted; the listing that follows
/// reads whatever the collapsed path names.
fn normalize(path: &Path) -> PathBuf {
  use std::path::Component;
  let mut out = PathBuf::new();
  for component in path.components() {
    match component {
      Component::CurDir => {},
      Component::ParentDir => match out.components().next_back() {
        Some(Component::Normal(_)) => {
          out.pop();
        },
        Some(Component::RootDir | Component::Prefix(_)) => {},
        _ => out.push(component),
      },
      other => out.push(other),
    }
  }
  out
}

/// Ranked matches for one folder, with counts before the display limit.
#[derive(Debug)]
pub struct Listing {
  /// Visible matches, including the open file when it matches.
  pub items: Vec<Ranked>,
  /// Matching entries before truncation.
  pub total: usize,
  /// Unsupported files omitted from this folder.
  pub unsupported: usize,
}

/// Read and rank one folder. A leading dot reveals dotfiles. The current file
/// remains eligible even when hidden, but still has to match a typed query.
pub fn list(dir: &Path, needle: &str, current: Option<&str>) -> Result<Listing, Error> {
  let (mut listed, unsupported) = read_folder(dir, needle.starts_with('.'), current)?;
  if needle.is_empty() {
    sort_entries(&mut listed);
  }
  let (items, total) = rank(listed, needle, current);
  Ok(Listing { items, total, unsupported })
}

/// Visit image candidates in picker order, starting just beyond the open
/// name, without wrapping or re-reading the folder after a failed decode.
pub fn adjacent_images(path: &Path, forward: bool) -> Result<impl Iterator<Item = PathBuf> + '_, Error> {
  let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
    return Err(Error::Unsupported { path: path.to_path_buf() });
  };
  let dir = path
    .parent()
    .filter(|parent| !parent.as_os_str().is_empty())
    .unwrap_or_else(|| Path::new("."));
  let (mut images, _) = read_folder(dir, name.starts_with('.'), None)?;
  images.retain(|item| !item.is_dir && matches!(item.kind, DocumentKind::Image | DocumentKind::Svg));
  sort_entries(&mut images);
  if !forward {
    images.reverse();
  }
  let start = images.iter().position(|item| item.name == name).map_or_else(
    || {
      let key = name.to_lowercase();
      images.partition_point(|entry| {
        let order = entry.name.to_lowercase().cmp(&key);
        if forward {
          order.is_lt()
        } else {
          order.is_gt()
        }
      })
    },
    |index| index + 1,
  );
  Ok(images.into_iter().skip(start).map(|item| path.with_file_name(item.name)))
}

fn sort_entries(items: &mut [Entry]) {
  items.sort_by_cached_key(|item| (!item.is_dir, item.name.to_lowercase()));
}

fn read_folder(dir: &Path, show_dotfiles: bool, current: Option<&str>) -> Result<(Vec<Entry>, usize), Error> {
  let reader = fs::read_dir(dir).map_err(|source| browse_error(dir, source))?;
  let mut listed = Vec::new();
  let mut unsupported = 0;
  for entry in reader {
    let entry = entry.map_err(|source| browse_error(dir, source))?;
    if let Some(item) = collect_entry(&entry.path(), show_dotfiles, current) {
      if !item.is_dir && item.kind == DocumentKind::Unsupported {
        unsupported += 1;
      } else {
        listed.push(item);
      }
    }
  }
  Ok((listed, unsupported))
}

/// A nearby-files row after fuzzy ranking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ranked {
  /// The listing entry.
  pub entry: Entry,
  /// Character indices in the entry name that matched the needle.
  pub positions: Vec<u32>,
}

impl Ranked {
  /// Displayed name. Directories keep a trailing `/`.
  pub fn display_name(&self) -> String {
    if self.entry.is_dir {
      format!("{}/", self.entry.name)
    } else {
      self.entry.name.clone()
    }
  }
}

/// Rank `entries` by fuzzy match against `needle`.
///
/// An empty needle keeps listing order and yields no positions. Otherwise nucleo
/// scores each entry name in one pool. Tighter matches (smaller index span) rank
/// first, then higher nucleo score, then name. The result is capped at 100 rows.
fn rank(entries: Vec<Entry>, needle: &str, current: Option<&str>) -> (Vec<Ranked>, usize) {
  if needle.is_empty() {
    return limited(
      entries.into_iter().map(|entry| Ranked { entry, positions: Vec::new() }),
      current,
    );
  }

  let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
  let atom = Atom::new(needle, CaseMatching::Ignore, Normalization::Smart, AtomKind::Fuzzy, false);
  let mut scored = Vec::with_capacity(entries.len());
  let mut buf = Vec::new();
  for entry in entries {
    let mut indices = Vec::new();
    let haystack = Utf32Str::new(&entry.name, &mut buf);
    if let Some(score) = atom.indices(haystack, &mut matcher, &mut indices) {
      scored.push((score, Ranked { entry, positions: indices }));
    }
    buf.clear();
  }
  scored.sort_by(|(score_a, ranked_a), (score_b, ranked_b)| {
    match_span(&ranked_a.positions)
      .cmp(&match_span(&ranked_b.positions))
      .then_with(|| score_b.cmp(score_a))
      .then_with(|| ranked_a.entry.name.to_lowercase().cmp(&ranked_b.entry.name.to_lowercase()))
  });
  limited(scored.into_iter().map(|(_, ranked)| ranked), current)
}

fn limited(mut matches: impl ExactSizeIterator<Item = Ranked>, current: Option<&str>) -> (Vec<Ranked>, usize) {
  let total = matches.len();
  let mut items: Vec<_> = matches.by_ref().take(RANK_LIMIT).collect();
  if let Some(current) = current
    && !items.iter().any(|row| row.entry.name == current)
    && let Some(row) = matches.find(|row| row.entry.name == current)
    && let Some(last) = items.last_mut()
  {
    *last = row;
  }
  (items, total)
}

fn match_span(positions: &[u32]) -> u32 {
  positions
    .last()
    .zip(positions.first())
    .map_or(0, |(last, first)| last.saturating_sub(*first))
}

fn resolve_dir(left: &str, root: &Path) -> PathBuf {
  if let Some(expanded) = expand_tilde(left) {
    return expanded;
  }
  let path = Path::new(left);
  if path.is_absolute() {
    path.to_path_buf()
  } else {
    root.join(left)
  }
}

fn expand_tilde(path: &str) -> Option<PathBuf> {
  if path == "~" {
    return Some(dirs::home_dir().unwrap_or_else(|| PathBuf::from("~")));
  }
  let rest = path.strip_prefix("~/")?;
  Some(dirs::home_dir().map_or_else(|| PathBuf::from(path), |home| home.join(rest)))
}

fn collect_entry(path: &Path, show_dotfiles: bool, current: Option<&str>) -> Option<Entry> {
  let name = path.file_name()?.to_str()?.to_owned();
  if !show_dotfiles && name.starts_with('.') && current != Some(name.as_str()) {
    return None;
  }
  let metadata = match fs::metadata(path) {
    Ok(metadata) => metadata,
    Err(source) => {
      tracing::debug!(path = %path.display(), %source, "skipping unlistable entry");
      return None;
    },
  };
  let is_dir = metadata.is_dir();
  let kind = detect(path);
  Some(Entry { name, is_dir, kind })
}

fn browse_error(dir: &Path, source: io::Error) -> Error {
  tracing::debug!(path = %dir.display(), %source, "directory is unreadable");
  Error::Browse { path: dir.to_path_buf(), source }
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::path::{Path, PathBuf};

  use super::{Entry, Ranked, adjacent_images, list, parse, rank};
  use crate::kind::DocumentKind;

  fn display_names(entries: &[Ranked]) -> Vec<String> {
    entries.iter().map(Ranked::display_name).collect()
  }

  fn fixture() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(".hidden"), "").unwrap();
    fs::write(dir.path().join("notes.md"), "").unwrap();
    fs::write(dir.path().join("report.docx"), "").unwrap();
    fs::create_dir(dir.path().join("sub")).unwrap();
    let path = dir.path().to_path_buf();
    (dir, path)
  }

  #[test]
  fn listing_hides_dotfiles_and_unsupported_files() {
    let (_keep, path) = fixture();
    let listed = list(&path, "", None).unwrap();
    assert_eq!(display_names(&listed.items), ["sub/", "notes.md"]);
    assert_eq!(listed.unsupported, 1);
    assert_eq!(listed.items[1].entry.kind, DocumentKind::Markdown);
  }

  #[test]
  fn listing_includes_dotfiles_when_requested() {
    let (_keep, path) = fixture();
    let listed = list(&path, ".", None).unwrap();
    assert!(display_names(&listed.items).iter().any(|name| name == ".hidden"));
    let listed = list(&path, "", Some(".hidden")).unwrap();
    assert_eq!(display_names(&listed.items), ["sub/", ".hidden", "notes.md"]);
  }

  #[test]
  fn adjacent_images_skip_other_files_and_stop_at_the_ends_even_beyond_the_picker_limit() {
    let (_keep, path) = fixture();
    for name in [".hidden.png", "a.svg", "B.png", "c.md", "d.jpg"] {
      fs::write(path.join(name), "").unwrap();
    }
    for n in 0..110 {
      fs::write(path.join(format!("z{n:03}.png")), "").unwrap();
    }
    let next = |name: &str, forward| adjacent_images(&path.join(name), forward).unwrap().next();
    assert_eq!(next("a.svg", false), None);
    assert_eq!(next(".hidden.png", true), Some(path.join("a.svg")));
    assert_eq!(next("B.png", false), Some(path.join("a.svg")));
    assert_eq!(next("B.png", true), Some(path.join("d.jpg")));
    assert_eq!(next("z108.png", true), Some(path.join("z109.png")));
    assert_eq!(next("z109.png", true), None);
    fs::remove_file(path.join("B.png")).unwrap();
    assert_eq!(next("B.png", false), Some(path.join("a.svg")));
    assert_eq!(next("B.png", true), Some(path.join("d.jpg")));
  }

  #[test]
  fn parse_splits_at_the_last_slash() {
    let root = Path::new("/tmp/root");
    assert_eq!(parse("../sub/rep", root), (PathBuf::from("/tmp/sub"), "rep".to_owned()));
    assert_eq!(parse("../../../up/", root), (PathBuf::from("/up"), String::new()));
    assert_eq!(parse("./a/./b/", root), (PathBuf::from("/tmp/root/a/b"), String::new()));
    assert_eq!(parse("/tmp/", root), (PathBuf::from("/tmp"), String::new()));
    let home = dirs::home_dir().expect("home directory");
    assert_eq!(parse("~/x", root), (home, "x".to_owned()));
  }

  #[test]
  fn windows_paths_resolve_the_directory_and_leave_the_needle() {
    let root = Path::new("/tmp/root");
    assert_eq!(parse(r"..\docs\rep", root), (PathBuf::from("/tmp/docs"), "rep".into()));
    assert_eq!(parse(r"C:\docs\sub\file", root), (PathBuf::from("C:/docs/sub"), "file".into()));
    assert_eq!(parse(r"C:\", root), (PathBuf::from("C:/"), String::new()));
    assert_eq!(parse(r"docs\sub/", root), (root.join("docs/sub"), String::new()));
  }

  #[cfg(unix)]
  #[test]
  fn unreadable_directory_returns_an_error() {
    use crate::error::Error;
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir().unwrap();
    let locked = dir.path().join("locked");
    fs::create_dir(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let result = list(&locked, "", None);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    match result {
      Err(Error::Browse { path, source }) => {
        assert_eq!(path, locked);
        assert_eq!(source.kind(), std::io::ErrorKind::PermissionDenied);
      },
      other => panic!("expected Browse, got {other:?}"),
    }
  }

  fn markdown(name: &str) -> Entry {
    Entry {
      name: name.to_owned(),
      is_dir: false,
      kind: DocumentKind::Markdown,
    }
  }

  #[test]
  fn a_large_listing_keeps_the_current_match_without_displacing_the_best_result() {
    for needle in ["file", ""] {
      let entries = (0..300).map(|i| markdown(&format!("file-{i:03}.md"))).collect();
      let (rows, total) = rank(entries, needle, Some("file-299.md"));
      assert_eq!(total, 300);
      assert_eq!(rows.len(), 100);
      assert_eq!(rows[0].entry.name, "file-000.md");
      assert_eq!(rows[99].entry.name, "file-299.md");
    }
  }

  #[test]
  fn rank_places_readme_above_draft_for_rdm() {
    let entries = vec![markdown("readme-draft.md"), markdown("README.md")];
    let (ranked, _) = rank(entries, "rdm", None);
    assert_eq!(ranked[0].entry.name, "README.md");
    assert_eq!(ranked[1].entry.name, "readme-draft.md");
    let chars: Vec<char> = ranked[0].entry.name.chars().collect();
    let matched: Vec<char> = ranked[0]
      .positions
      .iter()
      .map(|&index| chars[usize::try_from(index).unwrap()])
      .collect();
    assert_eq!(matched[0], 'R');
    let lowered: String = matched.into_iter().collect::<String>().to_ascii_lowercase();
    assert_eq!(lowered, "rdm");
  }

  #[test]
  fn empty_needle_keeps_listing_order() {
    let entries = vec![
      markdown("zeta.md"),
      Entry {
        name: "alpha".to_owned(),
        is_dir: true,
        kind: DocumentKind::Text { language: None },
      },
      markdown("beta.md"),
    ];
    let (ranked, _) = rank(entries, "", None);
    assert_eq!(
      ranked.iter().map(Ranked::display_name).collect::<Vec<_>>(),
      ["zeta.md", "alpha/", "beta.md"]
    );
    assert!(ranked.iter().all(|row| row.positions.is_empty()));
  }
}
