//! Application actions. Bound to keys in `main.rs` and dispatched by menus.
#![expect(
  clippy::derive_partial_eq_without_eq,
  reason = "gpui-kit action macro omits Eq from its generated unit structs"
)]

use std::path::PathBuf;

use gpui_kit::{Action, actions};
use openit_core::settings::{DiffLayout, MarkdownPreviewWidth, ThemeMode};
use serde::Serialize;

/// Select the appearance mode used by the application.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Action)]
#[action(namespace = openit, no_json)]
pub struct SetThemeMode(pub ThemeMode);

/// Select the preset width used by the Markdown preview column.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Action)]
#[action(namespace = openit, no_json)]
pub struct SetMarkdownPreviewWidth {
  pub width: MarkdownPreviewWidth,
}

/// Select how the uncommitted-changes view lays out the two versions.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Action)]
#[action(namespace = openit, no_json)]
pub struct SetDiffLayout {
  pub layout: DiffLayout,
}

/// Select what fills the space behind an image.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Action)]
#[action(namespace = openit, no_json)]
pub struct SetImageBackground {
  pub background: crate::image_view::ImageBackground,
}

/// Open a file from the Open Recent list.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Action)]
#[action(namespace = openit, no_json)]
pub struct OpenRecent {
  pub path: PathBuf,
}

actions!(
  openit,
  [
    /// Write the current buffer to its path, asking for one when it has none.
    Save,
    /// Write the current text document to a path the user picks.
    SaveAs,
    /// Switch a Markdown document between Preview and Edit.
    ToggleMode,
    /// Show a text document's uncommitted git changes, or return to the document.
    ShowChanges,
    /// Open the color theme picker.
    ColorTheme,
    /// Open the UI font picker.
    UiFont,
    /// Open the code font picker.
    CodeFont,
    /// Pin the status bar visible, or let preview hide it again.
    ToggleAlwaysShowStatusBar,
    /// Wrap long lines in code, or let them run past the window edge.
    ToggleWrapCode,
    /// Turn saving after an editing pause on or off.
    ToggleAutosave,
    /// Open the settings file.
    OpenSettings,
    /// Show the file picker and open the chosen files, one window each.
    OpenFile,
    /// Forget the files in the Open Recent list.
    ClearRecent,
    /// Open the nearby-files picker.
    GoToFile,
    /// Show the document's file in the system's file manager.
    RevealFile,
    /// Open a new untitled document holding the clipboard text.
    NewFromClipboard,
    /// Close the current window, prompting before discarding unsaved changes.
    CloseWindow,
    /// Quit the application.
    Quit,
    /// Show the application's name, version, and license.
    About,
    /// Open the online documentation.
    OpenHelp,
    /// Open the issue tracker.
    ReportIssue,
    /// Hide the application (macOS).
    HideApp,
    /// Hide every other application (macOS).
    HideOthers,
    /// Show every hidden application (macOS).
    ShowAllApps,
    /// Minimize the window.
    MinimizeWindow,
    /// Zoom the window to fill the screen, or back.
    ZoomWindow,
    /// Enter or leave full screen.
    ToggleFullScreen,
    /// Open the title row's menu (Windows and Linux).
    OpenMenu,
    /// Move the keyboard focus to the next control.
    FocusNext,
    /// Move the keyboard focus to the previous control.
    FocusPrevious,
    /// Open the image export dialog.
    Export,
    /// Enlarge the document one step.
    ZoomIn,
    /// Shrink the document one step.
    ZoomOut,
    /// Fit the image or page to the window; text returns to its normal size.
    ZoomToFit,
    /// Show the image or page at its own size; text returns to its normal size.
    ActualSize,
    /// Move to the next image background.
    CycleBackground,
    /// Rotate the image a quarter turn counter-clockwise.
    RotateLeft,
    /// Rotate the image a quarter turn clockwise.
    RotateRight,
    /// Mirror the image left to right.
    FlipHorizontal,
    /// Mirror the image top to bottom.
    FlipVertical,
    /// Show the previous image in the folder, or pan left over a zoomed one.
    ImageLeft,
    /// Show the next image in the folder, or pan right over a zoomed one.
    ImageRight,
    /// Pan up over a zoomed image.
    ImageUp,
    /// Pan down over a zoomed image.
    ImageDown,
    /// Pause or resume an animated image.
    ToggleAnimation,
    /// Open the find bar.
    Find,
    /// Step to the next search match, or the next change in the diff.
    NextMatch,
    /// Step to the previous search match, or the previous change in the diff.
    PreviousMatch,
    /// Replace the current editor search match and step to the next.
    ReplaceMatch,
    /// Replace every editor search match.
    ReplaceAllMatches,
    /// Open the go-to-line prompt.
    GoToLine,
    /// Move to the next schema error.
    NextProblem,
    /// Move to the previous schema error.
    PreviousProblem,
    /// Open the list of headings.
    GoToHeading,
    /// Open the go-to-page prompt.
    GoToPage,
    /// Scroll a document being read up one step.
    ScrollLineUp,
    /// Scroll a document being read down one step.
    ScrollLineDown,
    /// Scroll a document being read up one screen.
    ScrollPageUp,
    /// Scroll a document being read down one screen.
    ScrollPageDown,
    /// Scroll a document being read to its start.
    ScrollToTop,
    /// Scroll a document being read to its end.
    ScrollToBottom,
    /// Scroll a page wider than the window to the left.
    ScrollLeft,
    /// Scroll a page wider than the window to the right.
    ScrollRight,
    /// Convert the PDF to Markdown, or move through the Markdown views.
    ConvertToMarkdown,
    /// Show the PDF pages again.
    PdfPages,
    /// Open the Updates modal and check GitHub Releases.
    CheckForUpdates,
    /// Open the command line tools install window.
    InstallCommandLineTools,
  ]
);
