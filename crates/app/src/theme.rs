use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{Read as _, Result as IoResult};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui_kit::component::highlighter::HighlightThemeStyle;
use gpui_kit::component::theme::{Colorize as _, Theme, ThemeConfig, ThemeConfigColors, ThemeMode as GpuiThemeMode};
use gpui_kit::{App, Global, Hsla, SharedString, Subscription, Window, WindowAppearance};
use openit_core::settings::ThemeMode as SettingsThemeMode;
use openit_core::theme::{
  Rgba, ThemeKind, ThemeSpec, ThemeStyle, UiPalette, parse_theme_family, parse_theme_family_meta, syntax_styles,
};
use serde_json::Value;

use crate::assets;
use crate::settings::AppSettings;

const MAX_THEME_BYTES: usize = 1024 * 1024;

/// The user theme directory selected by the application controller.
#[derive(Debug, Clone, Default)]
pub struct ThemeDirs {
  /// The directory containing user-authored `.json` theme families.
  pub user: Option<PathBuf>,
}

impl Global for ThemeDirs {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeEntry {
  /// Stable theme id.
  pub id: String,
  /// Authored theme name shown to users.
  pub label: String,
  /// Appearance targeted by this theme.
  pub kind: ThemeKind,
}

enum FamilySource {
  Bundled(Cow<'static, [u8]>),
  User(PathBuf),
}

/// Every bundled and user theme. Style bodies are parsed on demand.
pub struct ThemeCatalog {
  /// Themes sorted by label.
  pub(crate) entries: Vec<ThemeEntry>,
  sources: HashMap<String, Rc<FamilySource>>,
  parsed: RefCell<HashMap<String, ThemeSpec>>,
  palettes: RefCell<HashMap<String, UiPalette>>,
  configs: RefCell<HashMap<String, Rc<ThemeConfig>>>,
  dark_base: ThemeStyle,
  light_base: ThemeStyle,
  /// How many catalogs this application has built, counting this one.
  #[cfg(test)]
  builds: usize,
}

impl Global for ThemeCatalog {}

impl ThemeCatalog {
  /// Return the application theme catalog.
  pub fn get(cx: &App) -> &Self {
    cx.global::<Self>()
  }

  /// How many catalogs this application has built.
  #[cfg(test)]
  pub(crate) const fn builds(&self) -> usize {
    self.builds
  }

  /// Return the resolved palette for `id`.
  pub fn palette(&self, id: &str) -> Option<UiPalette> {
    self.ensure_parsed(id);
    self.palettes.borrow().get(id).copied()
  }

  /// Return the parsed specification for `id`.
  #[cfg(test)]
  pub fn spec(&self, id: &str) -> Option<ThemeSpec> {
    self.ensure_parsed(id);
    self.parsed.borrow().get(id).cloned()
  }

  /// Return the appearance kind for `id`.
  pub fn kind(&self, id: &str) -> Option<ThemeKind> {
    self.entries.iter().find_map(|entry| (entry.id == id).then_some(entry.kind))
  }

  const fn base(&self, kind: ThemeKind) -> &ThemeStyle {
    match kind {
      ThemeKind::Dark => &self.dark_base,
      ThemeKind::Light => &self.light_base,
    }
  }

  fn remember(&self, specs: Vec<ThemeSpec>) {
    let mut parsed = self.parsed.borrow_mut();
    let mut palettes = self.palettes.borrow_mut();
    for spec in specs {
      if parsed.contains_key(&spec.id) {
        continue;
      }
      let base = match spec.kind {
        ThemeKind::Dark => &self.dark_base,
        ThemeKind::Light => &self.light_base,
      };
      palettes.insert(spec.id.clone(), UiPalette::from_style(&spec.style, spec.kind, base));
      parsed.insert(spec.id.clone(), spec);
    }
  }

  fn ensure_parsed(&self, id: &str) {
    if self.parsed.borrow().contains_key(id) {
      return;
    }
    let Some(source) = self.sources.get(id).cloned() else {
      return;
    };
    let Some(specs) = parse_family_source(&source) else {
      return;
    };
    self.remember(specs);
  }

  fn cached_config(&self, id: &str) -> Option<Rc<ThemeConfig>> {
    if let Some(config) = self.configs.borrow().get(id) {
      return Some(Rc::clone(config));
    }
    self.ensure_parsed(id);
    let spec = self.parsed.borrow().get(id)?.clone();
    let palette = *self.palettes.borrow().get(id)?;
    let config = Rc::new(theme_config(&spec, &palette, self.base(spec.kind)));
    self.configs.borrow_mut().insert(id.to_owned(), Rc::clone(&config));
    Some(config)
  }

  fn visual(&self, id: &str) -> Option<(ThemeKind, UiPalette, Rc<ThemeConfig>)> {
    let kind = self.kind(id)?;
    let palette = self.palette(id)?;
    let config = self.cached_config(id)?;
    Some((kind, palette, config))
  }
}

/// The palette of the theme in effect for application-owned surfaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActivePalette(pub UiPalette);

impl Global for ActivePalette {}

impl ActivePalette {
  /// Brand mark color for application-owned surfaces.
  pub fn mark(self) -> Hsla {
    hsla(self.0.primary)
  }
}

/// Build gpui-component's theme config for one OpenIt theme.
pub fn theme_config(spec: &ThemeSpec, palette: &UiPalette, _base: &ThemeStyle) -> ThemeConfig {
  // ThemeConfigColors has private base fields, so each supported color is assigned explicitly.
  let mut colors = ThemeConfigColors::default();
  macro_rules! set_color {
    ($field:ident, $value:expr) => {
      colors.$field = Some(hex($value));
    };
  }
  set_color!(background, palette.background);
  set_color!(foreground, palette.foreground);
  set_color!(sidebar, palette.sidebar);
  set_color!(sidebar_foreground, palette.sidebar_foreground);
  set_color!(sidebar_border, palette.sidebar_border);
  set_color!(sidebar_accent, palette.list_hover);
  set_color!(sidebar_accent_foreground, palette.foreground);
  set_color!(sidebar_primary, palette.primary);
  set_color!(sidebar_primary_foreground, palette.primary_foreground);
  set_color!(title_bar, palette.title_bar);
  set_color!(title_bar_border, palette.border);
  set_color!(status_bar, palette.status_bar);
  set_color!(status_bar_border, palette.border);
  set_color!(border, palette.border);
  set_color!(primary, palette.primary);
  set_color!(primary_foreground, palette.primary_foreground);
  set_color!(primary_hover, palette.primary_hover);
  set_color!(primary_active, palette.primary_hover);
  set_color!(secondary, palette.secondary);
  set_color!(secondary_foreground, palette.secondary_foreground);
  set_color!(secondary_hover, palette.secondary_hover);
  set_color!(secondary_active, palette.secondary_hover);
  set_color!(muted, palette.muted);
  set_color!(muted_foreground, palette.muted_foreground);
  set_color!(accent, palette.accent);
  set_color!(accent_foreground, palette.list_active_foreground);
  set_color!(input, palette.input_border);
  set_color!(ring, palette.ring);
  set_color!(caret, palette.caret);
  set_color!(list, palette.sidebar);
  set_color!(list_active, palette.list_active);
  set_color!(list_active_border, palette.ring);
  set_color!(list_hover, palette.list_hover);
  set_color!(list_even, palette.sidebar);
  set_color!(list_highlight_foreground, palette.list_highlight_foreground);
  set_color!(list_head, palette.sidebar);
  set_color!(popover, palette.popover);
  set_color!(popover_foreground, palette.popover_foreground);
  colors.selection = Some(editor_selection(palette).to_hex().into());
  set_color!(link, palette.link);
  set_color!(link_hover, palette.link_hover);
  set_color!(link_active, palette.link_hover);
  set_color!(danger, palette.danger);
  set_color!(danger_foreground, Rgba::rgb(255, 255, 255));
  set_color!(warning, palette.warning);
  set_color!(warning_foreground, palette.warning);
  set_color!(success, palette.success);
  set_color!(info, palette.info);
  set_color!(scrollbar, palette.background.with_alpha(0));
  set_color!(scrollbar_thumb, palette.scrollbar_thumb);
  set_color!(scrollbar_thumb_hover, palette.scrollbar_thumb_hover);
  set_color!(tab_bar, palette.sidebar);
  set_color!(tab, palette.sidebar);
  set_color!(tab_active, palette.background);
  set_color!(tab_foreground, palette.muted_foreground);
  set_color!(tab_active_foreground, palette.foreground);
  set_color!(overlay, palette.overlay);

  let mut highlight = syntax_styles(&spec.style);
  if let Value::Object(fields) = &mut highlight {
    fields.insert("editor.background".to_owned(), Value::String(palette.background.to_hex()));
    fields.insert("editor.foreground".to_owned(), Value::String(palette.foreground.to_hex()));
  }
  let highlight: Option<HighlightThemeStyle> = match serde_json::from_value(highlight) {
    Ok(highlight) => Some(highlight),
    Err(error) => {
      tracing::warn!(theme = %spec.id, %error, "could not deserialize theme highlight styles");
      None
    },
  };

  let mut config = ThemeConfig::default();
  config.name = spec.name.clone().into();
  config.mode = if spec.kind == ThemeKind::Dark {
    GpuiThemeMode::Dark
  } else {
    GpuiThemeMode::Light
  };
  config.colors = colors;
  config.highlight = highlight;
  config
}

fn hex(color: Rgba) -> SharedString {
  color.to_hex().into()
}

/// GPUI paints search hits with the selection's hue, lightness and alpha but
/// saturation 0.1. Keep a colorful selection and a visible, translucent wash
/// even for themes that supply a gray, nearly transparent or opaque selection.
fn editor_selection(palette: &UiPalette) -> Hsla {
  let mut selection = hsla(palette.selection);
  if selection.s < 0.1 {
    selection.h = hsla(palette.primary).h;
  }
  selection.s = selection.s.max(0.8);
  selection.l = if palette.kind.is_dark() {
    selection.l.clamp(0.48, 0.58)
  } else {
    selection.l.clamp(0.35, 0.42)
  };
  selection.a = 0.3;
  selection
}

/// A palette color as a GPUI `Hsla`, for elements gpui-component does not paint.
pub fn hsla(color: Rgba) -> Hsla {
  gpui_kit::Rgba {
    r: f32::from(color.r) / 255.0,
    g: f32::from(color.g) / 255.0,
    b: f32::from(color.b) / 255.0,
    a: f32::from(color.a) / 255.0,
  }
  .into()
}

/// Parse bundled and user themes and apply the saved theme.
pub fn init(cx: &mut App) {
  reload_user_themes(None, cx);
}

/// Rescan user themes, replace the catalog, and keep the configured theme applied.
pub fn reload_user_themes(window: Option<&mut Window>, cx: &mut App) {
  let catalog = load_catalog(cx);
  cx.set_global(catalog);
  apply_for_appearance(cx.window_appearance(), window, cx);
}

/// Switch gpui-component and the active application palette to `id`.
/// Unknown ids fall back to the default of `wanted`.
///
/// Font families come from `[font]` after the color config is applied, so a
/// theme switch cannot wipe a saved pick. Size fields are left alone.
pub fn apply_theme(id: &str, wanted: ThemeKind, window: Option<&mut Window>, cx: &mut App) {
  let resolved = {
    let catalog = ThemeCatalog::get(cx);
    if catalog.kind(id).is_some() {
      id
    } else {
      default_for(wanted)
    }
  };
  let catalog_visual = ThemeCatalog::get(cx).visual(resolved);
  let (kind, palette, config) = catalog_visual.unwrap_or_else(|| {
    tracing::warn!(%id, ?wanted, "could not resolve theme; using the built-in palette");
    built_in_visual(wanted)
  });
  Theme::global_mut(cx).apply_config(&config);
  apply_font_families(cx);
  let refresh_all = window.is_none();
  Theme::change(
    if kind == ThemeKind::Dark {
      GpuiThemeMode::Dark
    } else {
      GpuiThemeMode::Light
    },
    window,
    cx,
  );
  cx.set_global(ActivePalette(palette));
  if refresh_all {
    refresh_windows(cx);
  }
}

/// The palette and gpui-component config used when no catalog theme resolves, so every view
/// still finds an [`ActivePalette`]. Roles come from the same defaults a bare theme gets.
fn built_in_visual(kind: ThemeKind) -> (ThemeKind, UiPalette, Rc<ThemeConfig>) {
  let spec = ThemeSpec {
    id: "built-in".to_owned(),
    name: "Built-in".to_owned(),
    kind,
    style: ThemeStyle::default(),
  };
  let palette = UiPalette::from_style(&spec.style, kind, &ThemeStyle::default());
  let config = Rc::new(theme_config(&spec, &palette, &spec.style));
  (kind, palette, config)
}

/// The border of a floating picker or dialog. Dark themes author borders barely lighter than
/// their surfaces, so the edge is pulled toward the foreground to stay visible.
pub fn overlay_border(palette: &UiPalette) -> Hsla {
  let border = if palette.kind.is_dark() {
    palette.border.mix(palette.foreground, 0.3)
  } else {
    palette.border
  };
  hsla(border)
}

fn apply_font_families(cx: &mut App) {
  let (ui, code) = {
    let font = &cx.global::<AppSettings>().0.font;
    (font.ui.clone(), font.code.clone())
  };
  let defaults = Theme::default();
  let theme = Theme::global_mut(cx);
  theme.font_family = ui.map_or(defaults.font_family, SharedString::from);
  theme.mono_font_family = code.map_or(defaults.mono_font_family, SharedString::from);
}

/// Reapply the configured theme when this window's OS appearance changes.
pub fn observe_appearance(window: &Window) -> Subscription {
  window.observe_window_appearance(|window, cx| {
    apply_for_appearance(window.appearance(), Some(window), cx);
  })
}

fn refresh_windows(cx: &mut App) {
  for handle in cx.windows() {
    let _ = handle.update(cx, |_, window, _| window.refresh());
  }
}

/// Apply the configured light or dark theme for a window appearance.
pub fn apply_for_appearance(appearance: WindowAppearance, window: Option<&mut Window>, cx: &mut App) {
  let settings = cx.global::<AppSettings>().0.theme.clone();
  let is_dark = matches!(appearance, WindowAppearance::Dark | WindowAppearance::VibrantDark);
  let (wanted, id) = match settings.mode {
    SettingsThemeMode::System => {
      if is_dark {
        (ThemeKind::Dark, settings.dark)
      } else {
        (ThemeKind::Light, settings.light)
      }
    },
    SettingsThemeMode::Light => (ThemeKind::Light, settings.light),
    SettingsThemeMode::Dark => (ThemeKind::Dark, settings.dark),
  };
  apply_theme(&id, wanted, window, cx);
}

/// Return the bundled default id for an appearance kind.
pub const fn default_for(kind: ThemeKind) -> &'static str {
  match kind {
    ThemeKind::Dark => "warm-burnout-dark",
    ThemeKind::Light => "warm-burnout-light",
  }
}

fn load_catalog(cx: &App) -> ThemeCatalog {
  #[cfg(test)]
  let builds = cx.try_global::<ThemeCatalog>().map_or(0, |catalog| catalog.builds) + 1;
  let mut entries = Vec::new();
  let mut sources = HashMap::new();
  let mut taken = HashSet::new();

  for (file_name, bytes) in assets::theme_files() {
    let json = match std::str::from_utf8(&bytes) {
      Ok(json) => json,
      Err(error) => {
        tracing::warn!(%error, "skipping bundled theme family {file_name}");
        continue;
      },
    };
    let meta = match parse_theme_family_meta(json) {
      Ok(meta) => meta,
      Err(error) => {
        tracing::warn!(%error, "skipping bundled theme family {file_name}");
        continue;
      },
    };
    let source = Rc::new(FamilySource::Bundled(bytes));
    for theme in meta {
      if !taken.insert(theme.id.clone()) {
        tracing::warn!(id = %theme.id, "skipping duplicate theme id");
        continue;
      }
      entries.push(ThemeEntry {
        id: theme.id.clone(),
        label: theme.name,
        kind: theme.kind,
      });
      sources.insert(theme.id, Rc::clone(&source));
    }
  }

  let bundled_ids = taken.clone();
  let user_dir = cx.global::<ThemeDirs>().user.as_deref();
  load_user_families(&mut entries, &mut sources, &mut taken, &bundled_ids, user_dir);

  let (dark_base, light_base, base_specs) = bases_from(&sources);
  entries.sort_by_key(|entry| entry.label.to_lowercase());
  let catalog = ThemeCatalog {
    entries,
    sources,
    parsed: RefCell::new(HashMap::new()),
    palettes: RefCell::new(HashMap::new()),
    configs: RefCell::new(HashMap::new()),
    dark_base,
    light_base,
    #[cfg(test)]
    builds,
  };
  catalog.remember(base_specs);
  let settings = &cx.global::<AppSettings>().0.theme;
  catalog.ensure_parsed(&settings.dark);
  catalog.ensure_parsed(&settings.light);
  catalog
}

fn bases_from(sources: &HashMap<String, Rc<FamilySource>>) -> (ThemeStyle, ThemeStyle, Vec<ThemeSpec>) {
  let specs = sources
    .get("one-dark")
    .and_then(|source| parse_family_source(source))
    .unwrap_or_default();
  let dark = specs
    .iter()
    .find(|spec| spec.name == "One Dark")
    .map_or_default(|spec| spec.style.clone());
  let light = specs
    .iter()
    .find(|spec| spec.name == "One Light")
    .map_or_default(|spec| spec.style.clone());
  (dark, light, specs)
}

fn parse_family_source(source: &FamilySource) -> Option<Vec<ThemeSpec>> {
  match source {
    FamilySource::Bundled(bytes) => parse_family_json(std::str::from_utf8(bytes).ok()?),
    FamilySource::User(path) => parse_family_json(&read_theme_file(path).ok()?),
  }
}

fn parse_family_json(json: &str) -> Option<Vec<ThemeSpec>> {
  match parse_theme_family(json) {
    Ok(specs) => Some(specs),
    Err(error) => {
      tracing::warn!(%error, "could not parse theme family");
      None
    },
  }
}

fn load_user_families(
  entries: &mut Vec<ThemeEntry>,
  sources: &mut HashMap<String, Rc<FamilySource>>,
  taken: &mut HashSet<String>,
  bundled_ids: &HashSet<String>,
  themes_dir: Option<&Path>,
) {
  let Some(themes_dir) = themes_dir else {
    return;
  };
  let mut paths = Vec::new();
  let dir_entries = match fs::read_dir(themes_dir) {
    Ok(dir_entries) => dir_entries,
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
    Err(error) => {
      tracing::warn!(path = %themes_dir.display(), %error, "could not scan user themes directory");
      return;
    },
  };
  for entry in dir_entries {
    match entry {
      Ok(entry) if entry.path().extension() == Some(OsStr::new("json")) => paths.push(entry.path()),
      Ok(_) => {},
      Err(error) => tracing::warn!(path = %themes_dir.display(), %error, "could not read user theme entry"),
    }
  }
  paths.sort();

  for path in paths {
    let json = match read_theme_file(&path) {
      Ok(json) => json,
      Err(error) => {
        tracing::warn!(path = %path.display(), %error, "skipping user theme file");
        continue;
      },
    };
    let meta = match parse_theme_family_meta(&json) {
      Ok(meta) => meta,
      Err(error) => {
        tracing::warn!(path = %path.display(), %error, "skipping user theme file");
        continue;
      },
    };
    let source = Rc::new(FamilySource::User(path.clone()));
    for theme in meta {
      let id = theme.id.clone();
      if !taken.insert(id.clone()) {
        if bundled_ids.contains(&id) {
          tracing::warn!(%id, path = %path.display(), "skipping user theme with a bundled id");
        } else {
          tracing::warn!(%id, path = %path.display(), "skipping duplicate user theme id");
        }
        continue;
      }
      entries.push(ThemeEntry {
        id: theme.id.clone(),
        label: theme.name,
        kind: theme.kind,
      });
      sources.insert(theme.id, Rc::clone(&source));
    }
  }
}

fn read_theme_file(path: &Path) -> IoResult<String> {
  let file = File::open(path)?;
  if !file.metadata()?.is_file() {
    return Err(std::io::Error::other("not a regular file"));
  }
  let limit = u64::try_from(MAX_THEME_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
  let mut bytes = Vec::new();
  file.take(limit).read_to_end(&mut bytes)?;
  if bytes.len() > MAX_THEME_BYTES {
    return Err(std::io::Error::other("theme file exceeds the 1 MiB limit"));
  }
  String::from_utf8(bytes).map_err(std::io::Error::other)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::settings::AppSettings;
  use gpui_kit::component::theme::Theme;
  use gpui_kit::{BorrowAppContext, TestAppContext, WindowAppearance};
  use openit_core::settings::{FontSettings, Settings, ThemeMode as SettingsThemeMode};

  fn init_theme(cx: &TestAppContext) {
    cx.update(|cx| {
      gpui_kit::init(cx);
      cx.set_global(AppSettings(Settings::default()));
      cx.set_global(ThemeDirs::default());
      init(cx);
    });
  }

  #[gpui_kit::test]
  fn init_registers_every_bundled_theme(cx: &TestAppContext) {
    init_theme(cx);
    cx.update(|cx| {
      assert!(!ThemeCatalog::get(cx).entries.is_empty(), "bundled themes are registered");
      assert_eq!(ThemeCatalog::get(cx).kind("one-dark"), Some(ThemeKind::Dark));
      assert_eq!(ThemeCatalog::get(cx).kind("one-light"), Some(ThemeKind::Light));
      assert!(ThemeCatalog::get(cx).kind("gruvbox-dark-hard").is_some());
      assert!(ThemeCatalog::get(cx).kind("ayu-mirage").is_some());
    });
  }

  #[gpui_kit::test]
  fn bundled_themes_keep_text_and_interaction_states_visible(cx: &TestAppContext) {
    init_theme(cx);
    cx.update(|cx| {
      let entries = ThemeCatalog::get(cx).entries.clone();
      for entry in entries {
        apply_theme(&entry.id, entry.kind, None, cx);
        let t = Theme::global(cx);
        let check = |role: &str, ink: Hsla, surface: Hsla, minimum: f32| {
          let light = |color: Hsla| {
            let c = color.to_rgb();
            let linear = |v: f32| {
              if v <= 0.04045 {
                v / 12.92
              } else {
                ((v + 0.055) / 1.055).powf(2.4)
              }
            };
            linear(c.r).mul_add(0.2126, linear(c.g).mul_add(0.7152, linear(c.b) * 0.0722))
          };
          let a = light(surface.blend(ink));
          let b = light(surface);
          let ratio = (a.max(b) + 0.05) / (a.min(b) + 0.05);
          assert!(ratio >= minimum, "{} {role}: {ink:?} on {surface:?} gives {ratio}:1", entry.id);
        };
        let panel = t.background.blend(t.sidebar);
        let hover = panel.blend(t.list_hover);
        let selected = panel.blend(t.accent);
        check("selected row", selected, panel, 1.55);
        check("selection vs hover", selected, hover, 1.25);
        check("row label", t.accent_foreground, selected, 4.5);
        check("menu highlight", t.accent_foreground, t.popover.blend(t.accent), 4.5);
        let ghost = if entry.kind.is_dark() {
          t.accent.opacity(0.5)
        } else {
          t.accent
        };
        check("ghost hover", t.accent_foreground, t.background.blend(ghost), 4.5);
        for bg in [panel, selected] {
          check("matched query", t.list_highlight_foreground, bg, 4.5);
        }
        for bg in [t.background, panel, t.muted, t.popover, t.title_bar, t.status_bar] {
          check("muted text", t.muted_foreground, bg, 4.5);
          check("focus and drop ring", t.ring, bg, 3.);
        }
        for bg in [hover, selected, t.background.blend(t.list_hover)] {
          check("muted row text", t.muted_foreground, bg, 4.5);
        }
        for bg in [t.background, panel, t.muted] {
          check("link", t.link, bg, 4.5);
          check("hovered link", t.link_hover, bg, 4.5);
        }
        for bg in [t.background, panel, t.muted, t.status_bar] {
          check("warning", t.warning, bg, 4.5);
          check("source changed", t.warning_foreground, bg, 4.5);
        }
        for bg in [t.background, panel, t.popover, t.status_bar] {
          check("error", t.danger, bg, 4.5);
        }
        for bg in [t.button_primary, t.button_primary_hover, t.button_primary_active] {
          check("primary button", t.button_primary_foreground, bg, 4.5);
        }
        for bg in [t.button, t.button_hover, t.button_active] {
          check("button", t.button_foreground, t.background.blend(bg), 4.5);
        }
        let hit = Hsla { s: 0.1, ..t.selection };
        check("search match", hit, t.background, 1.3);
        assert!(t.selection.s - hit.s > 0.6, "{} selection blends into search", entry.id);
      }
    });
  }

  #[gpui_kit::test]
  fn apply_theme_with_an_unknown_id_falls_back_to_the_default_of_its_kind(cx: &TestAppContext) {
    init_theme(cx);
    cx.update(|cx| {
      apply_theme("nope", ThemeKind::Dark, None, cx);
      assert!(Theme::global(cx).mode.is_dark());
      let expected = ThemeCatalog::get(cx).palette("warm-burnout-dark").expect("bundled default");
      assert_eq!(cx.global::<ActivePalette>().0, expected);
    });
  }

  #[gpui_kit::test]
  fn apply_theme_without_any_theme_installs_a_built_in_palette(cx: &TestAppContext) {
    init_theme(cx);
    cx.update(|cx| {
      cx.set_global(ThemeCatalog {
        entries: Vec::new(),
        sources: HashMap::new(),
        parsed: RefCell::new(HashMap::new()),
        palettes: RefCell::new(HashMap::new()),
        configs: RefCell::new(HashMap::new()),
        dark_base: ThemeStyle::default(),
        light_base: ThemeStyle::default(),
        builds: 1,
      });
      apply_theme("nope", ThemeKind::Dark, None, cx);
      assert!(Theme::global(cx).mode.is_dark());
      assert_eq!(cx.global::<ActivePalette>().0.kind, ThemeKind::Dark);
      apply_theme("nope", ThemeKind::Light, None, cx);
      assert!(!Theme::global(cx).mode.is_dark());
      assert_eq!(cx.global::<ActivePalette>().0.kind, ThemeKind::Light);
    });
  }

  #[gpui_kit::test]
  fn system_mode_follows_the_appearance(cx: &TestAppContext) {
    init_theme(cx);
    cx.update(|cx| {
      apply_for_appearance(WindowAppearance::Light, None, cx);
      assert!(!Theme::global(cx).mode.is_dark());
      apply_for_appearance(WindowAppearance::Dark, None, cx);
      assert!(Theme::global(cx).mode.is_dark());
    });
  }

  #[gpui_kit::test]
  fn a_pinned_mode_ignores_the_appearance(cx: &TestAppContext) {
    init_theme(cx);
    cx.update(|cx| {
      cx.update_global::<AppSettings, _>(|settings, _| settings.0.theme.mode = SettingsThemeMode::Dark);
      apply_for_appearance(WindowAppearance::Light, None, cx);
      assert!(Theme::global(cx).mode.is_dark());
    });
  }

  #[gpui_kit::test]
  fn a_user_theme_file_is_loaded_and_a_bundled_id_wins(cx: &TestAppContext) {
    let dir = tempfile::tempdir().expect("theme directory");
    std::fs::write(
      dir.path().join("mine.json"),
      r##"{"name":"Mine","themes":[{"name":"Mine Dark","appearance":"dark","style":{"editor.background":"#010203"}}]}"##,
    )
    .expect("user theme");
    std::fs::write(
      dir.path().join("override.json"),
      r##"{"name":"Override","themes":[{"name":"One Dark","appearance":"dark","style":{"editor.background":"#ffffff"}}]}"##,
    )
    .expect("duplicate bundled theme");
    std::fs::write(
      dir.path().join("a-user.json"),
      r##"{"name":"First","themes":[{"name":"Same User","appearance":"dark","style":{"editor.background":"#010203"}}]}"##,
    )
    .expect("first duplicate user theme");
    std::fs::write(
      dir.path().join("z-user.json"),
      r##"{"name":"Second","themes":[{"name":"Same User","appearance":"dark","style":{"editor.background":"#ffffff"}}]}"##,
    )
    .expect("second duplicate user theme");
    let mut oversized = r#"{"name":"Too Big","themes":[{"name":"Too Big","appearance":"dark","style":{}}]}"#.to_owned();
    oversized.push_str(&" ".repeat(2 * 1024 * 1024));
    std::fs::write(dir.path().join("too-big.json"), oversized).expect("large theme");
    std::fs::write(
      dir.path().join("broken.json"),
      r#"{"name":"Broken","themes":[{"name":"Broken","appearance":"dark","style":{}"#,
    )
    .expect("broken theme");

    cx.update(|cx| {
      gpui_kit::init(cx);
      cx.set_global(AppSettings(Settings::default()));
      cx.set_global(ThemeDirs { user: Some(dir.path().to_path_buf()) });
      init(cx);
      reload_user_themes(None, cx);
      assert_eq!(ThemeCatalog::get(cx).kind("mine-dark"), Some(ThemeKind::Dark));
      assert_eq!(
        ThemeCatalog::get(cx).spec("one-dark").map(|spec| spec.name),
        Some("One Dark".to_owned())
      );
      assert_eq!(ThemeCatalog::get(cx).kind("too-big"), None);
      assert_eq!(ThemeCatalog::get(cx).kind("broken"), None);
      assert_eq!(ThemeCatalog::get(cx).kind("same-user"), Some(ThemeKind::Dark));
      assert_eq!(
        ThemeCatalog::get(cx).palette("same-user").map(|palette| palette.background),
        Some(Rgba::rgb(1, 2, 3))
      );
    });
  }

  #[gpui_kit::test]
  fn an_opaque_theme_selection_is_painted_translucent(cx: &TestAppContext) {
    let dir = tempfile::tempdir().expect("theme directory");
    std::fs::write(
      dir.path().join("solid.json"),
      r##"{"name":"Solid","themes":[{"name":"Solid Dark","appearance":"dark","style":{"players":[{"selection":"#454a56"}]}}]}"##,
    )
    .expect("user theme");
    cx.update(|cx| {
      gpui_kit::init(cx);
      cx.set_global(AppSettings(Settings::default()));
      cx.set_global(ThemeDirs { user: Some(dir.path().to_path_buf()) });
      init(cx);
      reload_user_themes(None, cx);
      let palette = ThemeCatalog::get(cx).palette("solid-dark").expect("user theme palette");
      assert_eq!(palette.selection.a, 255, "the theme authors an opaque selection");
      apply_theme("solid-dark", ThemeKind::Dark, None, cx);
      let selection = Theme::global(cx).selection;
      assert!(selection.a > 0.0 && selection.a <= 0.31, "selection alpha {}", selection.a);
    });
  }

  #[gpui_kit::test]
  fn an_oblique_syntax_token_still_builds_a_highlight_style(cx: &TestAppContext) {
    let dir = tempfile::tempdir().expect("theme directory");
    std::fs::write(
      dir.path().join("oblique.json"),
      r##"{"name":"Oblique","themes":[{"name":"Oblique Dark","appearance":"dark","style":{"syntax":{"keyword":{"color":"#ffffff","font_style":"oblique"}}}}]}"##,
    )
    .expect("user theme");
    let mut settings = Settings::default();
    settings.theme.mode = SettingsThemeMode::Dark;
    settings.theme.dark = "oblique-dark".to_owned();
    cx.update(|cx| {
      gpui_kit::init(cx);
      cx.set_global(AppSettings(settings));
      cx.set_global(ThemeDirs { user: Some(dir.path().to_path_buf()) });
      init(cx);
    });

    let keyword = cx
      .read_global::<Theme, _>(|theme, _| theme.highlight_theme.style.syntax.style("keyword"))
      .expect("keyword highlight style");
    assert_eq!(keyword.color, Some(hsla(Rgba::rgb(255, 255, 255))));
    assert_eq!(keyword.font_style, Some(gpui_kit::FontStyle::Italic));
  }

  #[gpui_kit::test]
  fn reloading_user_themes_replaces_the_catalog_and_active_colors(cx: &TestAppContext) {
    let dir = tempfile::tempdir().expect("theme directory");
    let path = dir.path().join("editable.json");
    let mut settings = Settings::default();
    settings.theme.mode = SettingsThemeMode::Dark;
    settings.theme.dark = "editable-dark".to_owned();
    std::fs::write(
      &path,
      r##"{"name":"Editable","themes":[{"name":"Editable Dark","appearance":"dark","style":{"editor.background":"#010203"}}]}"##,
    )
    .expect("initial theme");

    cx.update(|cx| {
      gpui_kit::init(cx);
      cx.set_global(AppSettings(settings));
      cx.set_global(ThemeDirs { user: Some(dir.path().to_path_buf()) });
      init(cx);
      assert_eq!(ThemeCatalog::get(cx).kind("editable-dark"), Some(ThemeKind::Dark));
      assert_eq!(Theme::global(cx).background, hsla(Rgba::rgb(1, 2, 3)));
    });

    std::fs::write(
      &path,
      r##"{"name":"Editable","themes":[{"name":"Editable Dark","appearance":"dark","style":{"editor.background":"#040506"}}]}"##,
    )
    .expect("updated theme");
    cx.update(|cx| reload_user_themes(None, cx));
    cx.update(|cx| {
      assert_eq!(
        ThemeCatalog::get(cx).palette("editable-dark").map(|palette| palette.background),
        Some(Rgba::rgb(4, 5, 6))
      );
      assert_eq!(Theme::global(cx).background, hsla(Rgba::rgb(4, 5, 6)));
    });

    std::fs::write(
      &path,
      r##"{"name":"Renamed","themes":[{"name":"Renamed Dark","appearance":"dark","style":{"editor.background":"#070809"}}]}"##,
    )
    .expect("renamed theme");
    cx.update(|cx| {
      cx.update_global::<AppSettings, _>(|settings, _| settings.0.theme.dark = "renamed-dark".to_owned());
      reload_user_themes(None, cx);
      assert_eq!(ThemeCatalog::get(cx).kind("editable-dark"), None);
      assert_eq!(ThemeCatalog::get(cx).kind("renamed-dark"), Some(ThemeKind::Dark));
      assert_eq!(Theme::global(cx).background, hsla(Rgba::rgb(7, 8, 9)));
    });

    std::fs::remove_file(&path).expect("remove theme");
    cx.update(|cx| reload_user_themes(None, cx));
    cx.update(|cx| {
      assert_eq!(ThemeCatalog::get(cx).kind("editable-dark"), None);
      assert_eq!(ThemeCatalog::get(cx).kind("renamed-dark"), None);
    });
  }

  fn set_fonts(ui: &str, code: &str, cx: &mut App) {
    cx.update_global::<AppSettings, _>(|settings, _| {
      settings.0.font.ui = Some(ui.to_owned());
      settings.0.font.code = Some(code.to_owned());
    });
  }

  #[gpui_kit::test]
  fn apply_theme_sets_saved_font_families(cx: &TestAppContext) {
    init_theme(cx);
    cx.update(|cx| {
      set_fonts("Helvetica", ".ZedMono", cx);
      let font_size = Theme::global(cx).font_size;
      let mono_font_size = Theme::global(cx).mono_font_size;
      apply_theme("one-dark", ThemeKind::Dark, None, cx);
      let theme = Theme::global(cx);
      assert_eq!(theme.font_family.as_ref(), "Helvetica");
      assert_eq!(theme.mono_font_family.as_ref(), ".ZedMono");
      assert_eq!(theme.font_size, font_size);
      assert_eq!(theme.mono_font_size, mono_font_size);
    });
  }

  #[gpui_kit::test]
  fn switching_color_theme_keeps_font_families(cx: &TestAppContext) {
    init_theme(cx);
    cx.update(|cx| {
      set_fonts("Helvetica", ".ZedMono", cx);
      apply_theme("one-dark", ThemeKind::Dark, None, cx);
      apply_theme("one-light", ThemeKind::Light, None, cx);
      let theme = Theme::global(cx);
      assert_eq!(theme.font_family.as_ref(), "Helvetica");
      assert_eq!(theme.mono_font_family.as_ref(), ".ZedMono");
    });
  }

  #[gpui_kit::test]
  fn system_ui_font_applies_for_ui_even_if_listed(cx: &TestAppContext) {
    init_theme(cx);
    cx.update(|cx| {
      set_fonts(".SystemUIFont", "Helvetica", cx);
      apply_theme("one-dark", ThemeKind::Dark, None, cx);
      let theme = Theme::global(cx);
      assert_eq!(theme.font_family.as_ref(), ".SystemUIFont");
      assert_eq!(theme.mono_font_family.as_ref(), "Helvetica");
    });
  }

  #[gpui_kit::test]
  fn a_missing_font_name_is_applied_and_leaves_the_file(cx: &TestAppContext) {
    let dir = tempfile::tempdir().expect("settings directory");
    let path = dir.path().join("settings.toml");
    let settings = Settings {
      font: FontSettings {
        ui: Some("NotARealFont".to_owned()),
        code: Some("AlsoFake".to_owned()),
      },
      ..Settings::default()
    };
    settings.save(&path).expect("write settings");
    let original = std::fs::read_to_string(&path).expect("read settings");

    cx.update(|cx| {
      gpui_kit::init(cx);
      cx.set_global(AppSettings(settings));
      cx.set_global(ThemeDirs::default());
      init(cx);
      let theme = Theme::global(cx);
      assert_eq!(theme.font_family.as_ref(), "NotARealFont");
      assert_eq!(theme.mono_font_family.as_ref(), "AlsoFake");
    });
    assert_eq!(std::fs::read_to_string(&path).expect("reread settings"), original);
  }
}
