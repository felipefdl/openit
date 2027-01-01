//! The application menus: the native bar on macOS, and the same items behind
//! the title row's menu button on Windows and Linux.

use std::path::{Path, PathBuf};

use gpui_kit::component::GlobalState;
use gpui_kit::component::input::{Copy, Cut, Paste, Redo, Replace, SelectAll, SelectNextOccurrence, Undo};
use gpui_kit::{App, BorrowAppContext as _, Menu, MenuItem, OsAction, SystemMenuType};
use openit_core::settings::{DiffLayout, MarkdownPreviewWidth, Settings, ThemeMode};

use crate::actions::{
  About, ActualSize, CheckForUpdates, ClearRecent, CloseWindow, CodeFont, ColorTheme, ConvertToMarkdown,
  CycleBackground, Export, Find, FlipHorizontal, FlipVertical, GoToFile, GoToHeading, GoToLine, GoToPage, HideApp,
  HideOthers, InstallCommandLineTools, MinimizeWindow, NewFromClipboard, NextProblem, OpenFile, OpenHelp, OpenRecent,
  OpenSettings, PdfPages, PreviousProblem, Quit, ReportIssue, RevealFile, RotateLeft, RotateRight, Save, SaveAs,
  SetDiffLayout, SetImageBackground, SetMarkdownPreviewWidth, SetThemeMode, ShowAllApps, ShowChanges,
  ToggleAlwaysShowStatusBar, ToggleAnimation, ToggleAutosave, ToggleFullScreen, ToggleMode, ToggleWrapCode, UiFont,
  ZoomIn, ZoomOut, ZoomToFit, ZoomWindow,
};
use crate::image_view::ImageBackground;

/// Build the application's menus for the current settings.
#[cfg(test)]
pub(crate) fn build(settings: &Settings) -> Vec<Menu> {
  build_with(settings, None, &[])
}

/// The menus with the check on View > Image Background set for
/// `current_background`, and `recent` under File > Open Recent.
fn build_with(settings: &Settings, current_background: Option<ImageBackground>, recent: &[PathBuf]) -> Vec<Menu> {
  vec![
    app_menu(),
    file_menu(settings, recent),
    edit_menu(),
    view_menu(settings, current_background),
    Menu::new("Tools").items([
      MenuItem::action("Rotate Left", RotateLeft),
      MenuItem::action("Rotate Right", RotateRight),
      MenuItem::separator(),
      MenuItem::action("Flip Horizontal", FlipHorizontal),
      MenuItem::action("Flip Vertical", FlipVertical),
    ]),
    window_menu(),
    Menu::new("Help").items([
      MenuItem::action("OpenIt Help", OpenHelp),
      MenuItem::action("Report an Issue", ReportIssue),
    ]),
  ]
}

/// The application menu, with the items macOS users expect there.
fn app_menu() -> Menu {
  let mut items = vec![
    MenuItem::action("About OpenIt", About),
    MenuItem::action("Check for Updates...", CheckForUpdates),
    MenuItem::separator(),
    MenuItem::action("Settings...", OpenSettings),
  ];
  if cfg!(target_os = "macos") {
    items.extend([
      MenuItem::action("Install Command Line Tools...", InstallCommandLineTools),
      MenuItem::separator(),
      MenuItem::os_submenu("Services", SystemMenuType::Services),
      MenuItem::separator(),
      MenuItem::action("Hide OpenIt", HideApp),
      MenuItem::action("Hide Others", HideOthers),
      MenuItem::action("Show All", ShowAllApps),
    ]);
  }
  items.extend([MenuItem::separator(), MenuItem::action("Quit OpenIt", Quit)]);
  Menu::new("OpenIt").items(items)
}

/// File name with a distinguishing folder for namesakes in a menu or window list.
pub(crate) fn file_label<'a>(path: &Path, paths: impl Iterator<Item = &'a Path>) -> String {
  let own = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy();
  let Some(folder) = path.parent() else {
    return own.into_owned();
  };
  let mut duplicate = false;
  for other in paths.filter(|other| *other != path && other.file_name() == path.file_name()) {
    if other.parent().and_then(Path::file_name) == folder.file_name() {
      return format!("{own} ({})", folder.display());
    }
    duplicate = true;
  }
  if duplicate {
    format!("{own} ({})", folder.file_name().unwrap_or(folder.as_os_str()).to_string_lossy())
  } else {
    own.into_owned()
  }
}

fn file_menu(settings: &Settings, recent: &[PathBuf]) -> Menu {
  let mut recent_items: Vec<MenuItem> = recent
    .iter()
    .map(|path| {
      MenuItem::action(
        file_label(path, recent.iter().map(PathBuf::as_path)),
        OpenRecent { path: path.clone() },
      )
    })
    .collect();
  if !recent_items.is_empty() {
    recent_items.push(MenuItem::separator());
  }
  recent_items.push(MenuItem::action("Clear Menu", ClearRecent).disabled(recent.is_empty()));
  let reveal = if cfg!(target_os = "macos") {
    "Reveal in Finder"
  } else {
    "Show in Folder"
  };
  Menu::new("File").items([
    MenuItem::action("New from Clipboard", NewFromClipboard),
    MenuItem::action("Open...", OpenFile),
    MenuItem::submenu(Menu::new("Open Recent").items(recent_items)),
    MenuItem::action("Go to File...", GoToFile),
    MenuItem::separator(),
    MenuItem::action("Close Window", CloseWindow),
    MenuItem::action("Save", Save),
    MenuItem::action("Save As...", SaveAs),
    MenuItem::action("Autosave", ToggleAutosave).checked(settings.autosave),
    MenuItem::separator(),
    MenuItem::action("Export...", Export),
    MenuItem::action("Convert to Markdown", ConvertToMarkdown),
    MenuItem::action(reveal, RevealFile),
  ])
}

fn edit_menu() -> Menu {
  Menu::new("Edit").items([
    MenuItem::os_action("Undo", Undo, OsAction::Undo),
    MenuItem::os_action("Redo", Redo, OsAction::Redo),
    MenuItem::separator(),
    MenuItem::os_action("Cut", Cut, OsAction::Cut),
    MenuItem::os_action("Copy", Copy, OsAction::Copy),
    MenuItem::os_action("Paste", Paste, OsAction::Paste),
    MenuItem::os_action("Select All", SelectAll, OsAction::SelectAll),
    MenuItem::separator(),
    MenuItem::action("Find...", Find),
    MenuItem::action("Find and Replace...", Replace),
    MenuItem::action("Select Next Occurrence", SelectNextOccurrence),
    MenuItem::separator(),
    MenuItem::action("Go to Heading...", GoToHeading),
    MenuItem::action("Go to Line...", GoToLine),
    MenuItem::action("Go to Page...", GoToPage),
    MenuItem::action("Next Problem", NextProblem),
    MenuItem::action("Previous Problem", PreviousProblem),
  ])
}

fn view_menu(settings: &Settings, current_background: Option<ImageBackground>) -> Menu {
  let mode = settings.theme.mode;
  let preview_width = Menu::new("Markdown Preview Width").items([
    MenuItem::action("Readable", SetMarkdownPreviewWidth { width: MarkdownPreviewWidth::Readable })
      .checked(settings.markdown_preview_width == MarkdownPreviewWidth::Readable),
    MenuItem::action("Wide", SetMarkdownPreviewWidth { width: MarkdownPreviewWidth::Wide })
      .checked(settings.markdown_preview_width == MarkdownPreviewWidth::Wide),
    MenuItem::action("Full Width", SetMarkdownPreviewWidth { width: MarkdownPreviewWidth::FullWidth })
      .checked(settings.markdown_preview_width == MarkdownPreviewWidth::FullWidth),
  ]);
  let diff_layout = Menu::new("Diff Layout").items([
    MenuItem::action("Automatic", SetDiffLayout { layout: DiffLayout::Auto })
      .checked(settings.diff_layout == DiffLayout::Auto),
    MenuItem::action("Side by Side", SetDiffLayout { layout: DiffLayout::SideBySide })
      .checked(settings.diff_layout == DiffLayout::SideBySide),
    MenuItem::action("Inline", SetDiffLayout { layout: DiffLayout::Inline })
      .checked(settings.diff_layout == DiffLayout::Inline),
  ]);
  let appearance = Menu::new("Appearance").items([
    MenuItem::action("System", SetThemeMode(ThemeMode::System)).checked(mode == ThemeMode::System),
    MenuItem::action("Light", SetThemeMode(ThemeMode::Light)).checked(mode == ThemeMode::Light),
    MenuItem::action("Dark", SetThemeMode(ThemeMode::Dark)).checked(mode == ThemeMode::Dark),
  ]);
  let font = Menu::new("Font").items([
    MenuItem::action("UI Font...", UiFont),
    MenuItem::action("Code Font...", CodeFont),
  ]);
  let background_item = |label: &'static str, background: ImageBackground| {
    MenuItem::action(label, SetImageBackground { background }).checked(current_background == Some(background))
  };
  let image_background = Menu::new("Image Background").items([
    background_item("Theme", ImageBackground::Theme),
    background_item("White", ImageBackground::White),
    background_item("Black", ImageBackground::Black),
    background_item("Checkerboard", ImageBackground::Checkerboard),
    MenuItem::separator(),
    MenuItem::action("Next Background", CycleBackground),
  ]);
  Menu::new("View").items([
    MenuItem::action("Toggle Preview / Edit", ToggleMode),
    MenuItem::action("Show Changes", ShowChanges),
    MenuItem::submenu(diff_layout),
    MenuItem::action("Always Show Status Bar", ToggleAlwaysShowStatusBar).checked(settings.always_show_status_bar),
    MenuItem::submenu(preview_width),
    MenuItem::action("Wrap Lines in Code", ToggleWrapCode).checked(settings.wrap_code),
    MenuItem::separator(),
    MenuItem::action("Zoom In", ZoomIn),
    MenuItem::action("Zoom Out", ZoomOut),
    MenuItem::action("Fit", ZoomToFit),
    MenuItem::action("Actual Size", ActualSize),
    MenuItem::separator(),
    MenuItem::action("PDF Pages", PdfPages),
    MenuItem::submenu(image_background),
    MenuItem::action("Pause or Play Animation", ToggleAnimation),
    MenuItem::separator(),
    MenuItem::submenu(appearance),
    MenuItem::action("Color Theme...", ColorTheme),
    MenuItem::submenu(font),
  ])
}

fn window_menu() -> Menu {
  let mut items = vec![
    MenuItem::action("Minimize", MinimizeWindow),
    MenuItem::action("Zoom", ZoomWindow),
  ];
  // macOS adds Enter Full Screen to the View menu by itself.
  if !cfg!(target_os = "macos") {
    items.push(MenuItem::action("Full Screen", ToggleFullScreen));
  }
  Menu::new("Window").items(items)
}

/// The background the frontmost image window shows, for the checkmark in
/// View > Image Background. `None` until an image window reports one.
#[derive(Default)]
pub(crate) struct ActiveImageBackground(pub(crate) Option<ImageBackground>);

impl gpui_kit::Global for ActiveImageBackground {}

/// Record the background of the frontmost image window and refresh the check in
/// View > Image Background when it changed.
pub(crate) fn set_active_image_background(background: ImageBackground, cx: &mut App) {
  let changed = cx.update_default_global::<ActiveImageBackground, _>(|active, _| {
    let changed = active.0 != Some(background);
    active.0 = Some(background);
    changed
  });
  if changed {
    install(cx);
  }
}

/// Install the menus for the current settings and recent files.
pub fn install(cx: &mut App) {
  let Some(settings) = cx.try_global::<crate::settings::AppSettings>() else {
    return;
  };
  let background = cx.try_global::<ActiveImageBackground>().and_then(|active| active.0);
  let recent = crate::app_state::recent(cx);
  let menus = build_with(&settings.0, background, &recent);
  // The menu button in the title row reads this copy where the system draws no menu bar.
  let owned = build_with(&settings.0, background, &recent)
    .into_iter()
    .map(Menu::owned)
    .collect();
  cx.set_menus(menus);
  GlobalState::global_mut(cx).set_app_menus(owned);
}

#[cfg(test)]
mod tests {
  use std::path::{Path, PathBuf};

  use gpui_kit::MenuItem;
  use openit_core::settings::Settings;

  #[test]
  fn recent_files_sharing_a_name_show_their_folder() {
    let recent = ["/work/a/README.md", "/work/b/README.md", "/work/b/notes.txt"].map(PathBuf::from);
    let label = |path: &str| super::file_label(Path::new(path), recent.iter().map(PathBuf::as_path));
    assert_eq!(label("/work/b/README.md"), "README.md (b)");
    assert_eq!(label("/work/b/notes.txt"), "notes.txt");
  }

  #[test]
  fn image_background_menu_checks_only_the_background_in_use() {
    use crate::image_view::ImageBackground;

    let checked: Vec<_> = super::build_with(&Settings::default(), Some(ImageBackground::Black), &[])
      .into_iter()
      .filter(|menu| menu.name == "View")
      .flat_map(|menu| menu.items)
      .find_map(|item| match item {
        MenuItem::Submenu(menu) if menu.name == "Image Background" => Some(menu.items),
        _ => None,
      })
      .expect("the View menu offers Image Background")
      .into_iter()
      .filter_map(|item| match item {
        MenuItem::Action { name, checked: true, .. } => Some(name),
        _ => None,
      })
      .collect();
    assert_eq!(checked, ["Black"]);
  }
}
