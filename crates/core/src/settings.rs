//! User settings: one TOML file in the platform config directory.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::resource::DomainFamily;
use crate::save::write_config_atomic;

/// How theme appearance follows the operating system.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
  /// Follow the operating system appearance.
  #[default]
  System,
  /// Always use the configured light theme.
  Light,
  /// Always use the configured dark theme.
  Dark,
}

/// Theme settings persisted in the user configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeSettings {
  /// Whether to follow the system or pin an appearance.
  pub mode: ThemeMode,
  /// Theme id used for light appearances.
  pub light: String,
  /// Theme id used for dark appearances.
  pub dark: String,
}

impl Default for ThemeSettings {
  fn default() -> Self {
    Self {
      mode: ThemeMode::System,
      light: "warm-burnout-light".to_owned(),
      dark: "warm-burnout-dark".to_owned(),
    }
  }
}

/// Font families persisted in the user configuration.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct FontSettings {
  /// UI font family. An absent or empty name keeps the toolkit default.
  #[serde(default, with = "font_name")]
  pub ui: Option<String>,
  /// Code font family. An absent or empty name keeps the toolkit default.
  #[serde(default, with = "font_name")]
  pub code: Option<String>,
}

// TOML has no null. Keep both keys editable even when the system chooses the font.
mod font_name {
  use serde::{Deserialize as _, Deserializer, Serializer};

  pub(super) fn serialize<'a, S: Serializer>(
    name: impl Into<Option<&'a String>>,
    serializer: S,
  ) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(name.into().map_or("", String::as_str))
  }

  pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    let name = String::deserialize(deserializer)?;
    Ok((!name.is_empty()).then_some(name))
  }
}

/// Preset widths for the centered Markdown preview column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkdownPreviewWidth {
  /// Use a readable 700 px column.
  #[default]
  Readable,
  /// Use a wider 960 px column.
  Wide,
  /// Use all available width while retaining minimum side padding.
  FullWidth,
}

/// The mode used when opening Markdown documents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkdownMode {
  /// Open Markdown documents in preview mode.
  #[default]
  Preview,
  /// Open Markdown documents in edit mode.
  Edit,
}

/// How the uncommitted-changes view lays out the two versions of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLayout {
  /// Side by side on wide windows, inline on narrow ones.
  #[default]
  Auto,
  /// The original and the changed version in two columns.
  SideBySide,
  /// One column, removed lines above added ones.
  Inline,
}

/// Largest settings file accepted by the configuration loader.
pub const MAX_SETTINGS_BYTES: u64 = 1024 * 1024;

/// Settings the user can change. Unknown keys in the file are ignored so an
/// older build can read a newer file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[expect(
  clippy::struct_excessive_bools,
  reason = "each flag is an independent persisted setting"
)]
pub struct Settings {
  /// Save documents with a path automatically after an editing pause.
  pub autosave: bool,
  /// Check GitHub Releases for a newer package after launch.
  pub auto_check_updates: bool,
  /// Fetch remote images and schemas from any domain without asking.
  pub allow_remote: bool,
  /// Registrable domains whose subdomains may be fetched without asking.
  #[serde(default = "default_allowed_domains")]
  pub allowed_domains: Vec<String>,
  /// Theme appearance mode and selected light and dark theme ids.
  #[serde(default)]
  pub theme: ThemeSettings,
  /// UI and code font families. Absent keys keep the toolkit default.
  #[serde(default)]
  pub font: FontSettings,
  /// Keep the status bar visible in Markdown preview, where it is hidden by default.
  #[serde(default)]
  pub always_show_status_bar: bool,
  /// Preset width used by the centered Markdown preview column.
  #[serde(default)]
  pub markdown_preview_width: MarkdownPreviewWidth,
  /// Mode used when opening Markdown documents.
  #[serde(default)]
  pub markdown_mode: MarkdownMode,
  /// Layout of the uncommitted-changes view.
  #[serde(default)]
  pub diff_layout: DiffLayout,
  /// Wrap long lines in code. Markdown and plain text always wrap.
  #[serde(default)]
  pub wrap_code: bool,
  /// Size of Markdown and editor text, in percent of the normal size.
  #[serde(default = "default_text_scale")]
  pub text_scale: u16,
  /// Manual schema picks keyed by the document's canonical path.
  #[serde(default)]
  pub schemas: BTreeMap<String, String>,
}

/// The text size that changes nothing.
pub const DEFAULT_TEXT_SCALE: u16 = 100;
/// The text sizes zooming steps through, in percent.
const TEXT_SCALES: [u16; 11] = [50, 67, 75, 90, 100, 110, 125, 150, 175, 200, 300];

const fn default_text_scale() -> u16 {
  DEFAULT_TEXT_SCALE
}

fn default_allowed_domains() -> Vec<String> {
  vec![
    "github.com".to_owned(),
    "githubusercontent.com".to_owned(),
    "schemastore.org".to_owned(),
  ]
}

impl Default for Settings {
  fn default() -> Self {
    Self {
      autosave: false,
      auto_check_updates: false,
      allow_remote: false,
      allowed_domains: default_allowed_domains(),
      theme: ThemeSettings::default(),
      font: FontSettings::default(),
      always_show_status_bar: false,
      markdown_preview_width: MarkdownPreviewWidth::default(),
      markdown_mode: MarkdownMode::default(),
      diff_layout: DiffLayout::default(),
      wrap_code: false,
      text_scale: DEFAULT_TEXT_SCALE,
      schemas: BTreeMap::new(),
    }
  }
}

impl Settings {
  /// The text size as a factor, kept readable whatever the file says.
  #[must_use]
  pub fn text_factor(&self) -> f32 {
    f32::from(self.text_scale.clamp(50, 300)) / 100.0
  }

  /// Make text one step larger.
  pub fn enlarge_text(&mut self) {
    if let Some(next) = TEXT_SCALES.iter().find(|scale| **scale > self.text_scale) {
      self.text_scale = *next;
    }
  }

  /// Make text one step smaller.
  pub fn shrink_text(&mut self) {
    if let Some(next) = TEXT_SCALES.iter().rev().find(|scale| **scale < self.text_scale) {
      self.text_scale = *next;
    }
  }

  /// The platform default: `<config_dir>/openit/settings.toml`.
  pub fn default_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("openit").join("settings.toml"))
  }

  /// Read `path`. A missing file yields the defaults.
  pub fn load(path: &Path) -> Result<Self, Error> {
    let path_buf = path.to_path_buf();
    let path_metadata = match fs::metadata(path) {
      Ok(metadata) => metadata,
      Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
      Err(source) => return Err(Error::Settings { path: path_buf, source }),
    };
    if !path_metadata.is_file() {
      return Err(Error::Settings {
        path: path_buf,
        source: io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"),
      });
    }
    let file = match File::open(path) {
      Ok(file) => file,
      Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
      Err(source) => return Err(Error::Settings { path: path_buf, source }),
    };
    let metadata = file
      .metadata()
      .map_err(|source| Error::Settings { path: path_buf.clone(), source })?;
    if !metadata.is_file() {
      return Err(Error::Settings {
        path: path_buf,
        source: io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"),
      });
    }
    let size = metadata.len();
    if size > MAX_SETTINGS_BYTES {
      return Err(Error::Settings {
        path: path_buf,
        source: io::Error::new(io::ErrorKind::InvalidData, "settings file exceeds size limit"),
      });
    }
    let capacity = usize::try_from(size.min(MAX_SETTINGS_BYTES)).unwrap_or(usize::MAX);
    let mut text = String::with_capacity(capacity);
    let bytes_read = file
      .take(MAX_SETTINGS_BYTES + 1)
      .read_to_string(&mut text)
      .map_err(|source| Error::Settings { path: path_buf.clone(), source })?;
    let bytes_read = u64::try_from(bytes_read).unwrap_or(u64::MAX);
    if bytes_read > MAX_SETTINGS_BYTES {
      return Err(Error::Settings {
        path: path_buf,
        source: io::Error::new(io::ErrorKind::InvalidData, "settings file exceeds size limit"),
      });
    }
    toml::from_str(&text).map_err(|source| Error::SettingsFormat { path: path_buf, source })
  }

  fn toml(&self, path: &Path) -> Result<String, Error> {
    toml::to_string_pretty(self).map_err(|error| Error::Settings {
      path: path.to_path_buf(),
      source: io::Error::other(error),
    })
  }

  /// Create a complete editable settings file, leaving any existing file alone.
  pub fn create_if_missing(&self, path: &Path) -> Result<(), Error> {
    if path
      .try_exists()
      .map_err(|source| Error::Settings { path: path.to_path_buf(), source })?
    {
      return Ok(());
    }
    write_config_atomic(path, self.toml(path)?, None).map(drop)
  }

  /// Write `self` only if the file still parses at the point of replacement.
  pub fn save(&self, path: &Path) -> Result<(), Error> {
    write_config_atomic(path, self.toml(path)?, Some(&mut |target| Self::load(target).map(|_| None))).map(drop)
  }

  /// Apply edits made since `before` to the latest valid file. Return the
  /// committed fingerprint and any changes the app needs to adopt from disk.
  pub fn save_changes(&self, path: &Path, before: &Self) -> Result<(crate::watch::Fingerprint, Option<Self>), Error> {
    let mut merged = None;
    let mut reconcile = |target: &Path| {
      let mut current = Self::load(target)?;
      if merged.is_none() && current == *before {
        return Ok(None);
      }
      current.apply_changes(before, self);
      if &current == merged.as_ref().unwrap_or(self) {
        return Ok(None);
      }
      let text = current.toml(path)?;
      merged = Some(current);
      Ok(Some(text))
    };
    let fingerprint = write_config_atomic(path, self.toml(path)?, Some(&mut reconcile))?;
    Ok((fingerprint, merged))
  }

  /// Replay only preferences changed in the app while the file was unreadable.
  /// Keep unrelated repairs, including other font, theme and schema entries.
  pub fn apply_changes(&mut self, before: &Self, edited: &Self) {
    macro_rules! apply {
      ($($field:ident $(.$key:ident)?),+) => {
        $(if before.$field$(.$key)? != edited.$field$(.$key)? {
          self.$field$(.$key)?.clone_from(&edited.$field$(.$key)?);
        })+
      };
    }
    apply!(
      autosave,
      auto_check_updates,
      allow_remote,
      always_show_status_bar,
      markdown_preview_width,
      markdown_mode,
      diff_layout,
      wrap_code,
      text_scale,
      theme.mode,
      theme.light,
      theme.dark,
      font.ui,
      font.code
    );
    self
      .allowed_domains
      .retain(|domain| !before.allowed_domains.contains(domain) || edited.allowed_domains.contains(domain));
    for domain in &edited.allowed_domains {
      if !before.allowed_domains.contains(domain) && !self.allowed_domains.contains(domain) {
        self.allowed_domains.push(domain.clone());
      }
    }
    for path in before.schemas.keys() {
      if !edited.schemas.contains_key(path) {
        self.schemas.remove(path);
      }
    }
    for (path, schema) in &edited.schemas {
      if before.schemas.get(path) != Some(schema) {
        self.schemas.insert(path.clone(), schema.clone());
      }
    }
  }

  /// Persist permission for `family` (idempotent).
  pub fn allow_family(&mut self, family: &DomainFamily) {
    let name = family.to_string();
    if !self.allowed_domains.iter().any(|domain| domain == &name) {
      self.allowed_domains.push(name);
    }
  }
}

#[cfg(test)]
mod tests {
  use std::fs;

  use super::{DiffLayout, Error, FontSettings, MAX_SETTINGS_BYTES, MarkdownMode, MarkdownPreviewWidth, Settings};

  #[test]
  fn missing_file_is_the_default() {
    let dir = tempfile::tempdir().unwrap();
    let settings = Settings::load(&dir.path().join("settings.toml")).unwrap();
    assert_eq!(settings, Settings::default());
    assert!(!settings.autosave);
  }

  #[test]
  fn autosave_reads_from_toml_and_unknown_keys_are_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    fs::write(&path, "autosave = true\nfuture_key = 1\n").unwrap();

    assert!(Settings::load(&path).unwrap().autosave);
  }

  #[test]
  fn auto_check_updates_is_off_by_default_and_reads_from_toml() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    assert!(!Settings::default().auto_check_updates);

    fs::write(&path, "auto_check_updates = true\n").unwrap();

    assert!(Settings::load(&path).unwrap().auto_check_updates);
  }

  #[test]
  fn the_status_bar_is_not_pinned_visible_by_default_and_reads_from_toml() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    assert!(!Settings::default().always_show_status_bar);

    fs::write(&path, "always_show_status_bar = true\n").unwrap();

    assert!(Settings::load(&path).unwrap().always_show_status_bar);
  }

  #[test]
  fn invalid_toml_is_an_error_naming_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    fs::write(&path, "autosave = [").unwrap();

    let err = Settings::load(&path).unwrap_err();
    assert!(err.to_string().contains("settings.toml"));
  }

  #[test]
  fn neither_opening_nor_saving_settings_overwrites_a_broken_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    let broken = "autosave = true\n[theme";
    fs::write(&path, broken).unwrap();
    let settings = Settings::default();
    settings.create_if_missing(&path).unwrap();
    assert!(matches!(settings.save(&path), Err(Error::SettingsFormat { .. })));
    assert_eq!(fs::read_to_string(&path).unwrap(), broken);
  }

  #[test]
  fn save_creates_parents_and_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested").join("settings.toml");
    let settings = Settings { autosave: true, ..Settings::default() };

    settings.save(&path).unwrap();

    assert_eq!(Settings::load(&path).unwrap(), settings);
    assert!(fs::read_to_string(&path).unwrap().contains("autosave = true"));
  }

  #[test]
  fn markdown_preferences_save_and_reload() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    let settings = Settings {
      markdown_preview_width: MarkdownPreviewWidth::Wide,
      markdown_mode: MarkdownMode::Edit,
      diff_layout: DiffLayout::SideBySide,
      ..Settings::default()
    };

    settings.save(&path).unwrap();

    assert_eq!(Settings::load(&path).unwrap(), settings);
  }

  #[test]
  fn font_table_round_trips_both_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    let settings = Settings {
      font: FontSettings {
        ui: Some("Inter".to_owned()),
        code: Some("JetBrains Mono".to_owned()),
      },
      ..Settings::default()
    };

    settings.save(&path).unwrap();

    let loaded = Settings::load(&path).unwrap();
    assert_eq!(loaded.font.ui.as_deref(), Some("Inter"));
    assert_eq!(loaded.font.code.as_deref(), Some("JetBrains Mono"));
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("[font]"));
    assert!(text.contains("ui = \"Inter\""));
    assert!(text.contains("code = \"JetBrains Mono\""));
  }

  #[test]
  fn omitting_the_font_table_keeps_toolkit_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    fs::write(&path, "autosave = true\n").unwrap();

    let loaded = Settings::load(&path).unwrap();
    assert_eq!(loaded.font, FontSettings::default());
    assert!(loaded.font.ui.is_none());
    assert!(loaded.font.code.is_none());
  }

  #[test]
  fn omitting_a_font_key_keeps_that_slot_default() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    fs::write(&path, "[font]\nui = \"Inter\"\n").unwrap();

    let loaded = Settings::load(&path).unwrap();
    assert_eq!(loaded.font.ui.as_deref(), Some("Inter"));
    assert!(loaded.font.code.is_none());
  }

  #[test]
  fn unknown_font_family_is_kept_as_written() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    fs::write(&path, "[font]\nui = \"NotARealFont\"\ncode = \"AlsoFake\"\n").unwrap();

    let loaded = Settings::load(&path).unwrap();
    assert_eq!(loaded.font.ui.as_deref(), Some("NotARealFont"));
    assert_eq!(loaded.font.code.as_deref(), Some("AlsoFake"));
  }

  #[test]
  fn schema_picks_save_and_reload_by_canonical_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    let mut settings = Settings::default();
    settings.schemas.insert(
      "/tmp/package.json".to_owned(),
      "https://www.schemastore.org/package.json".to_owned(),
    );

    settings.save(&path).unwrap();

    let loaded = Settings::load(&path).unwrap();
    assert_eq!(
      loaded.schemas.get("/tmp/package.json").map(String::as_str),
      Some("https://www.schemastore.org/package.json")
    );
    assert!(fs::read_to_string(&path).unwrap().contains("package.json"));
  }

  #[test]
  fn oversized_settings_file_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    let file = fs::File::create(&path).unwrap();
    file.set_len(MAX_SETTINGS_BYTES + 1).unwrap();

    let err = Settings::load(&path).unwrap_err();

    assert!(matches!(
      err,
      Error::Settings { source, .. } if source.kind() == std::io::ErrorKind::InvalidData
    ));
  }

  #[cfg(unix)]
  #[test]
  fn a_fifo_at_the_settings_path_is_refused_without_blocking() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    assert!(std::process::Command::new("mkfifo").arg(&path).status().unwrap().success());
    let load_path = path;
    let (sender, receiver) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || sender.send(Settings::load(&load_path)).unwrap());

    let err = receiver.recv_timeout(std::time::Duration::from_secs(2)).unwrap().unwrap_err();
    handle.join().unwrap();

    assert!(matches!(
      err,
      Error::Settings { source, .. } if source.kind() == std::io::ErrorKind::InvalidInput
    ));
  }
}
