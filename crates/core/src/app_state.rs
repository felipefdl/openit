//! What the application remembers between launches without being asked: recent
//! files, the last window size, and where each PDF was left.
//!
//! Unlike [`crate::settings`], nobody edits this file, so a damaged one is
//! replaced instead of reported.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::save::write_atomic;

/// Files kept in the Open Recent list.
pub const MAX_RECENT_FILES: usize = 15;
/// PDFs whose reading place is kept.
pub const MAX_PDF_PLACES: usize = 200;
/// Largest state file read back.
const MAX_STATE_BYTES: u64 = 1024 * 1024;

/// The size of a window, in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowSize {
  /// Window width.
  pub width: f32,
  /// Window height.
  pub height: f32,
}

/// Where a PDF was left.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PdfPlace {
  /// Zero-based page at the top of the viewport.
  pub page: usize,
  /// How far into that page the viewport starts, from 0 to 1 of its height.
  pub offset: f32,
  /// The zoom, or `None` for fit to width.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub scale: Option<f32>,
}

/// One remembered PDF. `used` orders entries so the oldest leave first.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct PdfEntry {
  used: u64,
  place: PdfPlace,
}

/// Everything remembered between launches.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppState {
  recent: Vec<PathBuf>,
  #[serde(skip_serializing_if = "Option::is_none")]
  window: Option<WindowSize>,
  #[serde(skip_serializing_if = "BTreeMap::is_empty")]
  pdfs: BTreeMap<String, PdfEntry>,
}

impl AppState {
  /// The platform default: `<data_local_dir>/openit/state.toml`.
  #[must_use]
  pub fn default_path() -> Option<PathBuf> {
    dirs::data_local_dir().map(|dir| dir.join("openit").join("state.toml"))
  }

  /// Read `path`. A missing, oversized, or damaged file yields an empty state.
  #[must_use]
  pub fn load(path: &Path) -> Self {
    let text = match read_bounded(path) {
      Ok(text) => text,
      Err(error) => {
        if error.kind() != io::ErrorKind::NotFound {
          tracing::warn!(%error, "application state unreadable; starting empty");
        }
        return Self::default();
      },
    };
    toml::from_str(&text).unwrap_or_else(|error| {
      tracing::warn!(%error, "application state damaged; starting empty");
      Self::default()
    })
  }

  /// Write the state to `path`, creating parent directories.
  pub fn save(&self, path: &Path) -> Result<(), Error> {
    let failed = |source: io::Error| Error::Settings { path: path.to_path_buf(), source };
    let dir = path
      .parent()
      .filter(|parent| !parent.as_os_str().is_empty())
      .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir).map_err(failed)?;
    let text = toml::to_string(self).map_err(|error| failed(io::Error::other(error)))?;
    write_atomic(path, dir, |_| Ok(()), |file| file.write_all(text.as_bytes())).map_err(failed)
  }

  /// Recent files, newest first.
  #[must_use]
  pub fn recent(&self) -> &[PathBuf] {
    &self.recent
  }

  /// Put `path` at the front of the recent files.
  pub fn record_recent(&mut self, path: &Path) {
    self.recent.retain(|recent| recent != path);
    self.recent.insert(0, path.to_path_buf());
    self.recent.truncate(MAX_RECENT_FILES);
  }

  /// Remove a single file that no longer exists.
  pub fn forget_recent(&mut self, path: &Path) {
    self.recent.retain(|recent| recent != path);
  }

  /// Forget every recent file.
  pub fn clear_recent(&mut self) {
    self.recent.clear();
  }

  /// The size the last window had.
  #[must_use]
  pub const fn window(&self) -> Option<WindowSize> {
    self.window
  }

  /// Remember the size for the next window.
  pub const fn set_window(&mut self, size: WindowSize) {
    self.window = Some(size);
  }

  /// Where the PDF at `path` was left.
  #[must_use]
  pub fn pdf_place(&self, path: &Path) -> Option<PdfPlace> {
    self.pdfs.get(&*path.to_string_lossy()).map(|entry| entry.place)
  }

  /// Remember where the PDF at `path` was left, dropping the longest unused one over the limit.
  pub fn set_pdf_place(&mut self, path: &Path, place: PdfPlace) {
    let used = self.pdfs.values().map(|entry| entry.used).max().unwrap_or(0).saturating_add(1);
    self.pdfs.insert(path.to_string_lossy().into_owned(), PdfEntry { used, place });
    while self.pdfs.len() > MAX_PDF_PLACES {
      let Some(oldest) = self
        .pdfs
        .iter()
        .min_by_key(|(_, entry)| entry.used)
        .map(|(path, _)| path.clone())
      else {
        break;
      };
      self.pdfs.remove(&oldest);
    }
  }
}

fn read_bounded(path: &Path) -> io::Result<String> {
  let mut text = String::new();
  let read = fs::File::open(path)?.take(MAX_STATE_BYTES + 1).read_to_string(&mut text)?;
  if u64::try_from(read).unwrap_or(u64::MAX) > MAX_STATE_BYTES {
    return Err(io::Error::new(io::ErrorKind::InvalidData, "state file exceeds size limit"));
  }
  Ok(text)
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::path::{Path, PathBuf};

  use super::{AppState, MAX_PDF_PLACES, MAX_RECENT_FILES, PdfPlace, WindowSize};

  const fn place(page: usize) -> PdfPlace {
    PdfPlace { page, offset: 0.25, scale: Some(1.5) }
  }

  #[test]
  fn state_survives_a_round_trip_and_a_damaged_file_starts_empty() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested").join("state.toml");
    let mut state = AppState::default();
    state.record_recent(Path::new("/docs/a.md"));
    state.set_window(WindowSize { width: 800.0, height: 600.0 });
    state.set_pdf_place(Path::new("/docs/b.pdf"), place(12));
    state.save(&path).unwrap();
    assert_eq!(AppState::load(&path), state);

    fs::write(&path, "recent = [").unwrap();
    assert_eq!(AppState::load(&path), AppState::default());
  }

  #[test]
  fn reopening_a_file_moves_it_to_the_front_and_old_ones_leave() {
    let mut state = AppState::default();
    for index in 0..=MAX_RECENT_FILES {
      state.record_recent(Path::new(&format!("/docs/{index}.md")));
    }
    state.record_recent(Path::new("/docs/3.md"));
    assert_eq!(state.recent().len(), MAX_RECENT_FILES);
    assert_eq!(state.recent().first(), Some(&PathBuf::from("/docs/3.md")));
    assert!(!state.recent().contains(&PathBuf::from("/docs/0.md")));
  }

  #[test]
  fn the_longest_unused_pdf_is_forgotten_first() {
    let mut state = AppState::default();
    for index in 0..MAX_PDF_PLACES {
      state.set_pdf_place(Path::new(&format!("/docs/{index}.pdf")), place(index));
    }
    state.set_pdf_place(Path::new("/docs/0.pdf"), place(7));
    state.set_pdf_place(Path::new("/docs/new.pdf"), place(1));
    assert_eq!(state.pdf_place(Path::new("/docs/0.pdf")), Some(place(7)));
    assert_eq!(state.pdf_place(Path::new("/docs/1.pdf")), None);
    assert_eq!(state.pdf_place(Path::new("/docs/new.pdf")), Some(place(1)));
  }
}
