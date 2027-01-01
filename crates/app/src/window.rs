//! Opening a document in its own window, and replacing the document in one.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use futures::FutureExt as _;
use futures::future::Shared;
use gpui_kit::component::TitleBar;
use gpui_kit::prelude::InteractiveElement as _;
use gpui_kit::{
  AnyWindowHandle, App, AppContext, Bounds, Entity, Global, Pixels, Render, SharedString, Subscription, Task,
  TitlebarOptions, Window, WindowBounds, WindowId, WindowOptions, point, px, size,
};
use openit_core::document::{load_image, load_pdf, load_text};
use openit_core::kind::{DocumentKind, detect, sniff_text};
use openit_core::recovery::{Draft, RecoveryStore};
use openit_core::session::SessionId;

use crate::document_view::DocumentView;
use crate::empty_view::EmptyView;
use crate::handoff::OpenOrigin;
use crate::image_view::ImageView;
use crate::pdf_view::PdfView;
use crate::session::Recovery;

/// How long a status bar keeps a confirmation.
pub(crate) const SAVED_NOTICE: std::time::Duration = std::time::Duration::from_secs(2);
pub(crate) const SAVE_PANEL_OPEN: &str = "The save panel for this document is already open.";

/// Root of each window. These actions must run in the window that received
/// the key, even when the platform's active-window list is stale.
pub(crate) fn window_frame() -> gpui_kit::Div {
  use crate::actions::{FocusNext, FocusPrevious, MinimizeWindow, ToggleFullScreen, ZoomWindow};

  gpui_kit::div()
    .on_action(crate::title_bar::open_menu)
    .on_action(|_: &FocusNext, window, cx| window.focus_next(cx))
    .on_action(|_: &FocusPrevious, window, cx| window.focus_prev(cx))
    .on_action(|_: &MinimizeWindow, window, _| window.minimize_window())
    .on_action(|_: &ZoomWindow, window, _| window.zoom_window())
    .on_action(|_: &ToggleFullScreen, window, _| window.toggle_fullscreen())
}

pub(crate) fn path_identity(path: PathBuf) -> PathBuf {
  let absolute = std::path::absolute(&path).unwrap_or(path);
  if absolute.exists() {
    fs::canonicalize(&absolute).unwrap_or(absolute)
  } else {
    absolute
  }
}

/// Run a panel after the dispatching window is free. App menus are also
/// usable on macOS when the last document has closed.
pub(crate) fn with_window(cx: &App, show: impl FnOnce(&mut Window, &mut App) + 'static) {
  let current = cx.active_window().or_else(|| cx.windows().into_iter().next());
  in_window(current, cx, show);
}

fn in_window(current: Option<AnyWindowHandle>, cx: &App, show: impl FnOnce(&mut Window, &mut App) + 'static) {
  cx.spawn(async move |cx| {
    let handle = match current.filter(|handle| cx.update(|cx| cx.windows().contains(handle))) {
      Some(handle) => Some(handle),
      None => cx.update(open_empty_window).await,
    };
    if let Some(handle) = handle
      && let Err(error) = handle.update(cx, |_, window, cx| show(window, cx))
    {
      tracing::error!(%error, "could not show the panel");
    }
  })
  .detach();
}

pub(crate) fn show_error(message: String, detail: String, cx: &App) {
  show_error_in(cx.active_window(), message, detail, cx);
}

pub(crate) fn show_error_in(requester: Option<AnyWindowHandle>, message: String, detail: String, cx: &App) {
  in_window(requester, cx, move |window, cx| {
    window.activate_window();
    let answer = window.prompt(gpui_kit::PromptLevel::Warning, &message, Some(&detail), &["Close"], cx);
    cx.spawn(async move |_| {
      if let Err(error) = answer.await {
        tracing::debug!(%error, "error panel closed");
      }
    })
    .detach();
  });
}

pub(crate) fn open_recent(path: PathBuf, cx: &App) {
  cx.spawn(async move |cx| {
    let (path, result) = cx
      .background_spawn(async move {
        let result = fs::metadata(&path);
        (path, result)
      })
      .await;
    cx.update(|cx| match result {
      Ok(_) => apply_open_request(vec![path], cx),
      Err(error) => {
        if error.kind() == std::io::ErrorKind::NotFound {
          crate::app_state::forget_recent(&path, cx);
        }
        show_error(format!("Cannot open {}", path.display()), error.to_string(), cx);
      },
    });
  })
  .detach();
}

/// Window state survives replacing the root, but never owns a document view.
#[derive(Default)]
struct Windows {
  resize: HashMap<WindowId, Entity<Subscription>>,
  documents: HashMap<WindowId, (PathBuf, bool)>,
  opening: Vec<Bounds<Pixels>>,
}

impl Global for Windows {}

pub(crate) fn closed(id: WindowId, cx: &mut App) {
  crate::title_bar::closed(id, cx);
  let windows = cx.default_global::<Windows>();
  windows.resize.remove(&id);
  if windows.documents.remove(&id).is_some() {
    refresh_titles(cx);
  }
}

pub(crate) fn reported_path<'a>(window: &Window, cx: &'a App) -> Option<&'a Path> {
  let windows = cx.try_global::<Windows>()?;
  windows
    .documents
    .get(&window.window_handle().window_id())
    .map(|(path, _)| path.as_path())
}

fn refresh_titles(cx: &mut App) {
  let windows = cx.global::<Windows>();
  let titles = cx
    .windows()
    .into_iter()
    .filter_map(|handle| {
      let (path, dirty) = windows.documents.get(&handle.window_id())?;
      let paths = windows.documents.values().map(|(path, _)| path.as_path());
      let title = marked_title(crate::menus::file_label(path, paths), *dirty);
      Some((handle, title))
    })
    .collect::<Vec<_>>();
  for (handle, title) in titles {
    let _ = handle.update(cx, |_, window, _| window.set_window_title(&title));
  }
}

fn marked_title(mut title: String, dirty: bool) -> String {
  if dirty && !cfg!(target_os = "macos") {
    title.push_str(" *");
  }
  title
}

fn document_title(path: Option<&Path>) -> SharedString {
  path
    .and_then(Path::file_name)
    .map_or_default(|name| name.to_string_lossy().into_owned())
    .into()
}

/// Tell the system which file a window shows and whether it holds unsaved
/// work: the window list's title, the file behind it, and the dot in the macOS
/// close button. Views call this when either changes, not on every frame.
pub(crate) fn report_document(path: Option<&Path>, dirty: bool, window: &mut Window, cx: &mut App) {
  let id = window.window_handle().window_id();
  let documents = &mut cx.default_global::<Windows>().documents;
  let (title, changed) = if let Some(path) = path {
    let changed = match documents.get_mut(&id) {
      Some((old_path, old_dirty)) if old_path == path => {
        *old_dirty = dirty;
        false
      },
      _ => {
        documents.insert(id, (path.to_path_buf(), dirty));
        true
      },
    };
    let paths = documents.values().map(|(path, _)| path.as_path());
    (crate::menus::file_label(path, paths), changed)
  } else {
    ("Untitled".to_owned(), documents.remove(&id).is_some())
  };
  if changed {
    cx.defer(refresh_titles);
  }
  window.set_window_title(&marked_title(title, dirty));
  window.set_document_path(path);
  window.set_window_edited(dirty);
}

/// How far each new window sits from the frontmost one, in both axes.
const CASCADE_STEP: f32 = 28.;

/// Where a window of `window_size` opens: stepped down and right from
/// `frontmost`. A step that would leave `display` wraps back to the display's
/// top-left corner.
fn cascaded_bounds(
  frontmost: Bounds<Pixels>,
  display: Bounds<Pixels>,
  window_size: gpui_kit::Size<Pixels>,
) -> Bounds<Pixels> {
  let step = px(CASCADE_STEP);
  let stepped = point(frontmost.origin.x + step, frontmost.origin.y + step);
  let fits = stepped.x >= display.origin.x
    && stepped.y >= display.origin.y
    && stepped.x + window_size.width <= display.right()
    && stepped.y + window_size.height <= display.bottom();
  let origin = if fits {
    stepped
  } else {
    point(
      (display.origin.x + step).min(display.right() - window_size.width),
      (display.origin.y + step).min(display.bottom() - window_size.height),
    )
  };
  Bounds { origin, size: window_size }
}

/// The frontmost window's bounds and the display it is on.
fn frontmost_bounds(cx: &mut App) -> Option<(Bounds<Pixels>, Bounds<Pixels>)> {
  let handle = cx
    .window_stack()
    .and_then(|stack| stack.into_iter().next())
    .or_else(|| cx.active_window())
    .or_else(|| cx.windows().into_iter().last())?;
  handle
    .update(cx, |_, window, cx| {
      let display = window.display(cx)?;
      Some((window.bounds(), display.visible_bounds()))
    })
    .ok()
    .flatten()
}

/// Pending opens have not joined the platform's window stack yet. Reserve
/// their positions too, including when a cascade wraps to an occupied spot.
fn next_bounds(cx: &mut App) -> Bounds<Pixels> {
  let front = frontmost_bounds(cx);
  let display = front
    .map(|(_, display)| display)
    .or_else(|| cx.active_display().or_else(|| cx.primary_display()).map(|d| d.visible_bounds()));
  let saved = crate::app_state::window_size(cx);
  let desired = saved.map_or_else(
    || size(px(960.), px(720.)),
    |s| size(px(s.width.max(480.)), px(s.height.max(320.))),
  );
  let Some(display) = display else {
    return Bounds::centered(None, desired, cx);
  };
  let size = desired.min(&display.size);
  let mut occupied = cx
    .windows()
    .into_iter()
    .filter_map(|handle| handle.update(cx, |_, window, _| window.bounds()).ok())
    .collect::<Vec<_>>();
  let pending = &cx.default_global::<Windows>().opening;
  occupied.extend_from_slice(pending);
  let last = pending.last().copied().or_else(|| front.map(|(bounds, _)| bounds));
  let mut next = last.map_or_else(
    || {
      Bounds::new(
        point(display.center().x - size.width / 2., display.center().y - size.height / 2.),
        size,
      )
    },
    |bounds| cascaded_bounds(bounds, display, size),
  );
  for _ in 0..occupied.len() {
    if !occupied.contains(&next) {
      return next;
    }
    next = cascaded_bounds(next, display, size);
  }
  // A filled diagonal: try the top edge. Leave at least half of the
  // display for the document even when many windows open together.
  let count = u16::try_from(occupied.len()).unwrap_or(u16::MAX).max(1);
  let step = px(CASCADE_STEP).min(display.size.width / (2. * f32::from(count)));
  for index in 0..=count {
    if !occupied.contains(&next) {
      break;
    }
    let offset = step * f32::from(index);
    next.origin = point(display.origin.x + offset, display.origin.y);
    next.size.width = size.width.min(display.size.width - offset);
  }
  next
}

/// The document view draws the title bar (title, mode toggle, theme) beside the traffic lights.
fn document_window_options(title: SharedString, cx: &mut App) -> WindowOptions {
  let bounds = next_bounds(cx);
  WindowOptions {
    titlebar: Some(TitlebarOptions {
      title: Some(title),
      ..TitleBar::title_bar_options()
    }),
    window_bounds: Some(WindowBounds::Windowed(bounds)),
    window_min_size: Some(size(px(480.), px(320.)).min(&bounds.size)),
    ..TitleBar::window_options()
  }
}

/// Open a window whose root `build` makes. The task resolves to the window once
/// it exists, or `None` when it could not open (logged).
///
/// `App::open_window` only schedules the window, and dropping the task before
/// it resolves cancels the open: await it, or detach it when nothing waits.
pub(crate) fn open_root_window<V: Render>(
  options: WindowOptions,
  build: impl FnOnce(&mut Window, &mut App) -> Entity<V> + 'static,
  cx: &mut App,
) -> Task<Option<AnyWindowHandle>> {
  let opening = cx.open_window(options, build);
  cx.spawn(async move |_| match opening.await {
    Ok(handle) => Some(handle.into()),
    Err(error) => {
      tracing::error!(%error, "window open failed");
      None
    },
  })
}

/// Open a document window titled `title`, cascaded from the frontmost one.
fn open_document_root<V: Render>(
  title: SharedString,
  build: impl FnOnce(&mut Window, &mut App) -> Entity<V> + 'static,
  cx: &mut App,
) -> Task<Option<AnyWindowHandle>> {
  let options = document_window_options(title, cx);
  let bounds = options.window_bounds.unwrap_or_default().get_bounds();
  cx.default_global::<Windows>().opening.push(bounds);
  let opening = open_root_window(
    options,
    move |window, cx| {
      let id = window.window_handle().window_id();
      let mut previous = window.window_bounds().get_bounds().size;
      let observer = cx.new(|cx| {
        cx.observe_window_bounds(window, move |_, window, cx| {
          let current = window.window_bounds().get_bounds().size;
          if current != previous {
            previous = current;
            crate::app_state::set_window_size(
              openit_core::app_state::WindowSize {
                width: current.width.into(),
                height: current.height.into(),
              },
              cx,
            );
          }
        })
      });
      cx.default_global::<Windows>().resize.insert(id, observer);
      build(window, cx)
    },
    cx,
  );
  cx.spawn(async move |cx| {
    let opened = opening.await;
    cx.update(|cx| {
      cx.default_global::<Windows>().opening.retain(|pending| *pending != bounds);
      if let Some(handle) = opened
        && let Ok(Some(path)) = handle.update(cx, |_, window, cx| document_path(window, cx))
      {
        crate::app_state::record_recent(&path, cx);
      }
    });
    opened
  })
}

/// Read `path` and open it in a new window. A file no reader accepts goes to
/// the system's default application instead.
#[allow(
  clippy::needless_pass_by_ref_mut,
  reason = "GPUI schedules work from a mutable application callback"
)]
pub fn open_document_window(path: PathBuf, cx: &mut App) {
  let path = path_identity(path);
  if !focus_open_document(&path, None, cx) {
    open_document_window_at(path, None, OpenOrigin::User, cx);
  }
}

fn open_document_window_at(path: PathBuf, fragment: Option<String>, origin: OpenOrigin, cx: &mut App) {
  crate::handoff::started(cx);
  if detect(&path).is_image() {
    open_image_window(path, origin, cx);
    return;
  }
  if detect(&path).is_pdf() {
    open_pdf_window(path, origin, cx);
    return;
  }
  let load_path = path.clone();
  let requester = cx.active_window();
  cx.spawn(async move |cx| {
    let result = cx.background_spawn(async move { load_text(&load_path) }).await;
    match result {
      Ok(loaded) => {
        cx.update(|cx| {
          if focus_open_document(&path, fragment.as_deref(), cx) {
            return Task::ready(None);
          }
          open_document_root(
            document_title(Some(&path)),
            move |window, cx| cx.new(|cx| DocumentView::open_at(path, loaded, fragment, window, cx)),
            cx,
          )
        })
        .await;
        cx.update(crate::handoff::settled);
      },
      Err(error) => cx.update(|cx| origin.failed(&path, &error, requester, cx)),
    }
  })
  .detach();
}

/// Replace the document in `window` with `path`.
///
/// The current path is left alone. A path already open elsewhere focuses that
/// window. A dirty document is prompted first; Cancel keeps the buffer.
#[allow(
  clippy::needless_pass_by_ref_mut,
  reason = "GPUI schedules work from a mutable application callback"
)]
pub fn replace_document(path: PathBuf, window: &mut Window, cx: &mut App) {
  let path = path_identity(path);
  let handle = window.window_handle();
  cx.spawn(async move |cx| {
    cx.update(|cx| replace_document_inner(path, handle, cx));
  })
  .detach();
}
fn replace_document_inner(path: PathBuf, handle: AnyWindowHandle, cx: &mut App) {
  if focus_open_document(&path, None, cx) {
    return;
  }
  let _ = handle.update(cx, |_, window, cx| confirm_leave_root(path, window, cx));
}
fn document_path(window: &Window, cx: &App) -> Option<PathBuf> {
  if let Some(view) = window.root::<DocumentView>().flatten() {
    return nonempty_path(view.read(cx).path().to_path_buf()).map(path_identity);
  }
  if let Some(view) = window.root::<ImageView>().flatten() {
    return nonempty_path(view.read(cx).path().to_path_buf()).map(path_identity);
  }
  if let Some(view) = window.root::<PdfView>().flatten() {
    return nonempty_path(view.read(cx).path().to_path_buf()).map(path_identity);
  }
  None
}

fn nonempty_path(path: PathBuf) -> Option<PathBuf> {
  (!path.as_os_str().is_empty()).then_some(path)
}

/// Activate the owner of a canonical path, including either surface of a PDF window.
pub(crate) fn focus_open_document(path: &Path, fragment: Option<&str>, cx: &mut App) -> bool {
  for handle in cx.windows() {
    let activated = handle.update(cx, |_, window, cx| {
      let mut document = window.root::<DocumentView>().flatten();
      if let Some(pdf) = window.root::<PdfView>().flatten() {
        let embedded = pdf.read(cx).markdown().cloned();
        if let Some(markdown) = embedded.filter(|doc| path_identity(doc.read(cx).path().to_owned()) == path) {
          pdf.update(cx, |view, cx| view.focus_markdown(&markdown, window, cx));
          document = Some(markdown);
        } else if document_path(window, cx).as_deref() == Some(path) {
          pdf.update(cx, |view, cx| view.show_pdf(&crate::actions::PdfPages, window, cx));
        } else {
          return false;
        }
      } else if document_path(window, cx).as_deref() != Some(path) {
        return false;
      }
      window.activate_window();
      if let Some((fragment, document)) = fragment.zip(document) {
        document.update(cx, |view, cx| view.go_to_fragment(fragment.to_owned(), window, cx));
      }
      true
    });
    if matches!(activated, Ok(true)) {
      crate::app_state::record_recent(path, cx);
      return true;
    }
  }
  false
}

/// Activate the application and open each path, or focus the window that already holds it.
///
/// An empty list opens or focuses one empty window. The first path fills an
/// empty window in place when one exists; remaining paths open new windows.
#[allow(
  clippy::needless_pass_by_ref_mut,
  reason = "GPUI schedules work from a mutable application callback"
)]
pub fn apply_open_request(paths: Vec<PathBuf>, cx: &mut App) {
  crate::handoff::started(cx);
  match apply_open_request_inner(paths, cx) {
    // Settle once the empty window exists, so the handoff never counts it missing.
    Some(opening) => cx
      .spawn(async move |cx| {
        opening.await;
        cx.update(crate::handoff::settled);
      })
      .detach(),
    None => crate::handoff::settled(cx),
  }
}

/// The opening of a new empty window, when the request needs one.
#[allow(
  clippy::needless_pass_by_ref_mut,
  reason = "GPUI schedules work from a mutable application callback"
)]
fn apply_open_request_inner(paths: Vec<PathBuf>, cx: &mut App) -> Option<Task<Option<AnyWindowHandle>>> {
  cx.activate(true);
  if paths.is_empty() {
    return focus_or_open_empty(cx);
  }
  let mut paths = paths.into_iter();
  if let Some(first) = paths.next() {
    open_document_at(first, None, OpenOrigin::User, cx);
  }
  for path in paths {
    open_document_window(path, cx);
  }
  None
}

/// Open a clicked file link through the same route as File > Open.
pub(crate) fn open_document_at(path: PathBuf, fragment: Option<String>, origin: OpenOrigin, cx: &mut App) {
  let path = path_identity(path);
  if focus_open_document(&path, fragment.as_deref(), cx) {
    return;
  }
  if let Some(empty) = empty_window(cx) {
    load_and_replace(path, fragment, origin, empty, cx);
    return;
  }
  open_document_window_at(path, fragment, origin, cx);
}

fn empty_window(cx: &mut App) -> Option<AnyWindowHandle> {
  for handle in cx.windows() {
    let is_empty = handle
      .update(cx, |_, window, _| window.root::<EmptyView>().flatten().is_some())
      .unwrap_or(false);
    if is_empty {
      return Some(handle);
    }
  }
  None
}

fn focus_or_open_empty(cx: &mut App) -> Option<Task<Option<AnyWindowHandle>>> {
  if let Some(handle) = empty_window(cx) {
    let _ = handle.update(cx, |_, window, _| window.activate_window());
    return None;
  }
  Some(open_empty_window(cx))
}

/// The empty window being opened, shared so a request made before it exists
/// waits for it instead of opening another. Cleared once the open finishes.
#[derive(Default)]
struct PendingEmptyWindow(Option<Shared<Task<Option<AnyWindowHandle>>>>);

impl Global for PendingEmptyWindow {}

/// Open one empty window titled OpenIt, or join the one already opening.
///
/// The task resolves to the window once it exists, or `None` when it could not
/// open. The open itself runs to completion whether or not the task is awaited.
pub fn open_empty_window(cx: &mut App) -> Task<Option<AnyWindowHandle>> {
  let joined = cx.try_global::<PendingEmptyWindow>().and_then(|pending| pending.0.clone());
  let pending = joined.unwrap_or_else(|| start_empty_window(cx));
  cx.spawn(async move |_| pending.await)
}

fn start_empty_window(cx: &mut App) -> Shared<Task<Option<AnyWindowHandle>>> {
  let opening = open_document_root("OpenIt".into(), |window, cx| cx.new(|cx| EmptyView::new(window, cx)), cx);
  let pending = cx
    .spawn(async move |cx| {
      let handle = opening.await;
      cx.update(|cx| cx.default_global::<PendingEmptyWindow>().0 = None);
      handle
    })
    .shared();
  cx.default_global::<PendingEmptyWindow>().0 = Some(pending.clone());
  pending
}

/// Dock or launcher reopen: open an empty window only when none are open.
///
/// Tests call this seam. The test platform panics on `App::on_reopen`.
#[allow(
  clippy::needless_pass_by_ref_mut,
  reason = "GPUI schedules work from a mutable application callback"
)]
pub fn on_reopen(cx: &mut App) {
  if cx.windows().is_empty() {
    open_empty_window(cx).detach();
  }
}

fn confirm_leave_root(path: PathBuf, window: &mut Window, cx: &mut App) {
  let replace_path = path.clone();
  let on_ready = move |window: &mut Window, cx: &mut App| {
    load_and_replace(replace_path, None, OpenOrigin::User, window.window_handle(), cx);
  };
  if let Some(view) = window.root::<DocumentView>().flatten() {
    view.update(cx, |view, cx| view.confirm_leave(window, cx, on_ready));
    return;
  }
  if let Some(view) = window.root::<PdfView>().flatten() {
    view.update(cx, |view, cx| view.confirm_leave(window, cx, on_ready));
    return;
  }
  load_and_replace(path, None, OpenOrigin::User, window.window_handle(), cx);
}

/// An image can be turned while the new file is loading. Ask about edits
/// only once its replacement is ready, without another asynchronous gap.
fn finish_replacement(window: &mut Window, cx: &mut App, replace: impl FnOnce(&mut Window, &mut App) + 'static) {
  if let Some(view) = window.root::<ImageView>().flatten() {
    view.update(cx, |view, cx| view.confirm_leave(window, cx, replace));
    return;
  }
  if let Some(view) = window.root::<DocumentView>().flatten() {
    view.update(cx, |view, cx| view.end_session_without_draft(cx));
  } else if let Some(view) = window.root::<PdfView>().flatten() {
    view.update(cx, |view, cx| view.end_session_without_draft(cx));
  }
  replace(window, cx);
}

fn load_and_replace(
  path: PathBuf,
  fragment: Option<String>,
  origin: OpenOrigin,
  handle: AnyWindowHandle,
  cx: &mut App,
) {
  crate::handoff::started(cx);
  if detect(&path).is_image() {
    replace_with_image(path, origin, handle, cx);
    return;
  }
  if detect(&path).is_pdf() {
    replace_with_pdf(path, origin, handle, cx);
    return;
  }
  let load_path = path.clone();
  cx.spawn(async move |cx| {
    let result = cx.background_spawn(async move { load_text(&load_path) }).await;
    let update_result = cx.update(|cx| match result {
      Ok(loaded) => {
        if focus_open_document(&path, fragment.as_deref(), cx) {
          crate::handoff::settled(cx);
          return Ok(());
        }
        let opened = cx.update_window(handle, |_, window, cx| {
          finish_replacement(window, cx, move |window, cx| {
            crate::app_state::record_recent(&path, cx);
            window.replace_root(cx, |window, cx| DocumentView::open_at(path, loaded, fragment, window, cx));
          });
        });
        crate::handoff::settled(cx);
        opened
      },
      Err(error) => {
        origin.failed(&path, &error, Some(handle), cx);
        Ok(())
      },
    });
    if let Err(error) = update_result {
      tracing::error!(%error, "document replace failed");
    }
  })
  .detach();
}

fn replace_with_image(path: PathBuf, origin: OpenOrigin, handle: AnyWindowHandle, cx: &App) {
  let load_path = path.clone();
  cx.spawn(async move |cx| {
    let result = cx
      .background_spawn(async move {
        let loaded = load_image(&load_path)?;
        let decoded = Some(decode_for(&loaded, load_path.parent()));
        Ok::<_, openit_core::Error>((loaded, decoded))
      })
      .await;
    let update_result = cx.update(|cx| match result {
      Ok((loaded, decoded)) => {
        let opened = cx.update_window(handle, |_, window, cx| {
          install_image(path, loaded, decoded, window, cx);
        });
        crate::handoff::settled(cx);
        opened
      },
      Err(error) => {
        origin.failed(&path, &error, Some(handle), cx);
        Ok(())
      },
    });
    if let Err(error) = update_result {
      tracing::error!(%error, "document replace failed");
    }
  })
  .detach();
}

fn install_image(
  path: PathBuf,
  loaded: openit_core::document::LoadedImage,
  decoded: Option<Result<crate::image_decode::DocumentImage, String>>,
  window: &mut Window,
  cx: &mut App,
) {
  finish_replacement(window, cx, move |window, cx| {
    crate::app_state::record_recent(&path, cx);
    window.replace_root(cx, |window, cx| {
      ImageView::open(path, loaded, decoded, SessionId::new(), window, cx)
    });
  });
}

/// Arrow navigation has already decoded a usable candidate. Keep the same
/// single-document rule as Go to File, without reading the image twice.
pub(crate) fn show_adjacent_image(
  path: PathBuf,
  loaded: openit_core::document::LoadedImage,
  decoded: crate::image_decode::DocumentImage,
  handle: AnyWindowHandle,
  cx: &mut App,
) {
  let path = path_identity(path);
  if focus_open_document(&path, None, cx) {
    return;
  }
  let _ = handle.update(cx, |_, window, cx| install_image(path, loaded, Some(Ok(decoded)), window, cx));
}

fn replace_with_pdf(path: PathBuf, origin: OpenOrigin, handle: AnyWindowHandle, cx: &App) {
  let load_path = path.clone();
  cx.spawn(async move |cx| {
    let result = cx.background_spawn(async move { load_pdf(&load_path) }).await;
    let update_result = cx.update(|cx| match result {
      Ok(loaded) => {
        let opened = cx.update_window(handle, |_, window, cx| {
          finish_replacement(window, cx, move |window, cx| {
            crate::app_state::record_recent(&path, cx);
            window.replace_root(cx, |window, cx| PdfView::open(path, loaded, window, cx));
          });
        });
        crate::handoff::settled(cx);
        opened
      },
      Err(error) => {
        origin.failed(&path, &error, Some(handle), cx);
        Ok(())
      },
    });
    if let Err(error) = update_result {
      tracing::error!(%error, "document replace failed");
    }
  })
  .detach();
}

/// Read an image and open it in the image viewer.
#[allow(
  clippy::needless_pass_by_ref_mut,
  reason = "GPUI schedules work from a mutable application callback"
)]
fn open_image_window(path: PathBuf, origin: OpenOrigin, cx: &mut App) {
  let requester = cx.active_window();
  let load_path = path.clone();
  cx.spawn(async move |cx| {
    let result = cx
      .background_spawn(async move {
        let loaded = load_image(&load_path)?;
        // Decode before the window opens so its first frame shows the image.
        let decoded = Some(decode_for(&loaded, load_path.parent()));
        Ok::<_, openit_core::Error>((loaded, decoded))
      })
      .await;
    match result {
      Ok((loaded, decoded)) => {
        cx.update(|cx| {
          open_document_root(
            document_title(Some(&path)),
            move |window, cx| cx.new(|cx| ImageView::open(path, loaded, decoded, SessionId::new(), window, cx)),
            cx,
          )
        })
        .await;
        cx.update(crate::handoff::settled);
      },
      Err(error) => cx.update(|cx| origin.failed(&path, &error, requester, cx)),
    }
  })
  .detach();
}

/// Read a PDF and open it in the reader. Parsing happens inside the view, so a
/// long document shows its window at once.
#[allow(
  clippy::needless_pass_by_ref_mut,
  reason = "GPUI schedules work from a mutable application callback"
)]
fn open_pdf_window(path: PathBuf, origin: OpenOrigin, cx: &mut App) {
  let requester = cx.active_window();
  let load_path = path.clone();
  cx.spawn(async move |cx| {
    let result = cx.background_spawn(async move { load_pdf(&load_path) }).await;
    match result {
      Ok(loaded) => {
        cx.update(|cx| {
          open_document_root(
            document_title(Some(&path)),
            move |window, cx| cx.new(|cx| PdfView::open(path, loaded, window, cx)),
            cx,
          )
        })
        .await;
        cx.update(crate::handoff::settled);
      },
      Err(error) => cx.update(|cx| origin.failed(&path, &error, requester, cx)),
    }
  })
  .detach();
}

/// Decode an image document so the window's first frame shows the image, or
/// the reason it cannot.
pub(crate) fn decode_for(
  loaded: &openit_core::document::LoadedImage,
  base_dir: Option<&Path>,
) -> Result<crate::image_decode::DocumentImage, String> {
  if loaded.format == openit_core::document::ImageFormat::Svg {
    crate::svg::decode_document(&loaded.bytes, openit_core::raster::Transform::IDENTITY, base_dir)
  } else {
    crate::image_decode::decode_document(&loaded.bytes, loaded.format, openit_core::raster::Transform::IDENTITY)
  }
}

/// Open a clipboard image as an untitled document. Non-PNG clipboard formats
/// are converted so an untitled image always saves as PNG.
#[allow(
  clippy::needless_pass_by_ref_mut,
  reason = "GPUI schedules work from a mutable application callback"
)]
pub fn open_clipboard_image_window(image: gpui_kit::Image, cx: &mut App) {
  let requester = cx.active_window();
  cx.spawn(async move |cx| {
    let converted = cx
      .background_spawn(async move { openit_core::raster::to_png(&image.bytes) })
      .await;
    let (bytes, width, height) = match converted {
      Ok(converted) => converted,
      Err(error) => {
        cx.update(|cx| show_error_in(requester, "Cannot open the clipboard image".into(), error.to_string(), cx));
        return;
      },
    };
    if let Some(empty) = cx.update(empty_window) {
      let replaced = cx.update(|cx| {
        cx.update_window(empty, |_, window, cx| {
          window.replace_root(cx, |window, cx| ImageView::from_clipboard(bytes, (width, height), window, cx));
        })
      });
      if let Err(error) = replaced {
        tracing::error!(%error, "the empty window could not be filled");
      }
      return;
    }
    cx.update(|cx| {
      open_document_root(
        "Untitled".into(),
        move |window, cx| cx.new(|cx| ImageView::from_clipboard(bytes, (width, height), window, cx)),
        cx,
      )
    })
    .await;
  })
  .detach();
}

/// Open a recovered draft, filling an empty window when one exists. The file is
/// not read. A new window comes back as its opening, which resolves once it exists.
fn open_draft(mut draft: Draft, cx: &mut App) -> Option<Task<Option<AnyWindowHandle>>> {
  if let Some(path) = draft.path.as_mut() {
    *path = path_identity(path.clone());
  }
  let title = document_title(draft.path.as_deref());
  if let Some(empty) = empty_window(cx) {
    let _ = empty.update(cx, |_, window, cx| restore_draft(draft, window, cx));
    return None;
  }
  if draft.image.is_none() {
    let kind = draft.path.as_deref().map_or(DocumentKind::Text { language: None }, detect);
    return Some(open_document_root(
      title,
      move |window, cx| cx.new(|cx| DocumentView::restore(draft, kind, window, cx)),
      cx,
    ));
  }
  let Some(store) = cx.global::<Recovery>().0.clone() else {
    tracing::error!("no recovery store; the image draft cannot be reopened");
    return None;
  };
  match store.read_blob(draft.session) {
    Ok(bytes) => Some(open_document_root(
      title,
      move |window, cx| cx.new(|cx| ImageView::restore(draft, bytes, window, cx)),
      cx,
    )),
    Err(error) => {
      tracing::error!(%error, "image draft pixels could not be read");
      None
    },
  }
}

fn restore_draft(draft: Draft, window: &mut Window, cx: &mut App) {
  if draft.image.is_some() {
    let Some(store) = cx.global::<Recovery>().0.clone() else {
      tracing::error!("no recovery store; the image draft cannot be reopened");
      return;
    };
    match store.read_blob(draft.session) {
      Ok(bytes) => {
        if let Some(path) = draft.path.as_deref() {
          crate::app_state::record_recent(path, cx);
        }
        window.replace_root(cx, |window, cx| ImageView::restore(draft, bytes, window, cx));
      },
      Err(error) => tracing::error!(%error, "image draft pixels could not be read"),
    }
    return;
  }
  let kind = draft.path.as_deref().map_or(DocumentKind::Text { language: None }, detect);
  if let Some(path) = draft.path.as_deref() {
    crate::app_state::record_recent(path, cx);
  }
  window.replace_root(cx, |window, cx| DocumentView::restore(draft, kind, window, cx));
}

/// Open untitled text, filling an empty window when one exists.
#[allow(
  clippy::needless_pass_by_ref_mut,
  reason = "GPUI schedules work from a mutable application callback"
)]
pub fn open_untitled_text(text: String, cx: &mut App) {
  let kind = sniff_text(&text);
  let draft = Draft {
    session: SessionId::new(),
    path: None,
    disk: None,
    text,
    cursor: 0,
    image: None,
    schema: None,
  };
  if let Some(empty) = empty_window(cx) {
    let _ = empty.update(cx, |_, window, cx| {
      window.replace_root(cx, |window, cx| DocumentView::from_clipboard(draft, kind, window, cx));
    });
    return;
  }
  open_document_root(
    "Untitled".into(),
    move |window, cx| cx.new(|cx| DocumentView::from_clipboard(draft, kind, window, cx)),
    cx,
  )
  .detach();
}

/// With no command-line paths, open an empty window immediately, then restore
/// drafts into it once it exists. With paths, restore drafts first and skip
/// paths that already have a recovered draft.
#[allow(
  clippy::needless_pass_by_ref_mut,
  reason = "GPUI schedules work from a mutable application callback"
)]
pub fn open_startup_windows(store: &RecoveryStore, paths: Vec<PathBuf>, cx: &mut App) {
  let store = store.clone();
  let paths = paths.into_iter().map(path_identity).collect::<Vec<_>>();
  // Held until every startup window is dispatched, so a handoff cannot decide
  // the launch is empty while drafts are still being listed.
  crate::handoff::started(cx);
  let empty = paths.is_empty().then(|| open_empty_window(cx));
  let listing = cx.background_spawn(async move { store.list() });
  cx.spawn(async move |cx| {
    // The first draft fills the empty window, so it must exist before drafts restore.
    let mut shown = match empty {
      Some(empty) => empty.await.is_some(),
      None => false,
    };
    let mut identities = HashSet::new();
    match listing.await {
      Ok(drafts) => {
        for draft in drafts {
          let identity = draft.path.as_ref().map(|path| path_identity(path.clone()));
          if let Some(identity) = identity
            && !identities.insert(identity)
          {
            continue;
          }
          // Awaited so the handoff settles below only once the restored windows exist.
          if let Some(opening) = cx.update(|cx| open_draft(draft, cx)) {
            opening.await;
          }
          shown = true;
        }
      },
      Err(error) => tracing::error!(%error, "could not list drafts"),
    }
    cx.update(|cx| {
      for path in paths {
        if identities.insert(path.clone()) {
          open_document_window(path, cx);
          shown = true;
        }
      }
    });
    if !shown {
      cx.update(open_empty_window).await;
    }
    cx.update(|cx| {
      crate::handoff::settled(cx);
      crate::open_urls::startup_ready(cx);
    });
  })
  .detach();
}

#[allow(
  clippy::needless_pass_by_ref_mut,
  reason = "gpui_kit::test supplies a mutable test context"
)]
#[cfg(test)]
mod tests {
  use std::fs;
  use std::path::PathBuf;
  use std::sync::{Arc, Mutex, PoisonError};

  use gpui_kit::{TestAppContext, WindowHandle};
  use openit_core::document::load_text;
  use openit_core::recovery::{Draft, RecoveryStore};

  use crate::document_view::DocumentView;
  use crate::empty_view::EmptyView;
  use crate::image_view::ImageView;
  use crate::pdf_view::PdfView;
  use openit_core::session::SessionId;
  use openit_core::settings::Settings;

  use super::{
    apply_open_request, on_reopen, open_document_window, open_empty_window, open_startup_windows, replace_document,
  };

  fn init_app(cx: &TestAppContext) -> Arc<Mutex<Vec<PathBuf>>> {
    cx.update(|cx| {
      gpui_kit::init(cx);
      cx.set_global(crate::settings::AppSettings(Settings::default()));
      cx.set_global(crate::theme::ThemeDirs::default());
      crate::theme::init(cx);
      crate::handoff::record_openings(cx)
    })
  }

  fn close_last_window(cx: &mut TestAppContext) {
    cx.update(|cx| {
      let Some(handle) = cx.windows().into_iter().next() else {
        panic!("expected a window to close");
      };
      let _ = handle.update(cx, |_, window, _| window.remove_window());
    });
  }

  fn handed_off(recorded: &Arc<Mutex<Vec<PathBuf>>>) -> Vec<PathBuf> {
    recorded.lock().unwrap_or_else(PoisonError::into_inner).clone()
  }

  fn open_empty(cx: &mut TestAppContext) {
    cx.update(|cx| open_empty_window(cx).detach());
    cx.run_until_parked();
  }

  #[gpui_kit::test]
  fn editing_uses_tab_for_indent_but_find_lets_focus_move(cx: &mut TestAppContext) {
    init_app(cx);
    cx.update(crate::bind_keys);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.rs");
    fs::write(&path, "fn example() {}").unwrap();
    cx.update(|cx| open_document_window(path, cx));
    cx.run_until_parked();
    let handle = cx.windows()[0];
    let mut visual = gpui_kit::VisualTestContext::from_window(handle, cx);
    let focus = |cx: &mut gpui_kit::VisualTestContext| cx.update(|window, cx| window.focused(cx).unwrap());
    let editor = focus(&mut visual);
    visual.simulate_keystrokes("tab");
    assert_eq!(focus(&mut visual), editor);
    assert!(visual.update(|window, cx| window.root::<DocumentView>().flatten().unwrap().read(cx).is_dirty()));
    visual.dispatch_action(crate::actions::Find);
    visual.run_until_parked();
    let field = focus(&mut visual);
    assert_ne!(field, editor);
    visual.simulate_keystrokes("tab");
    assert_ne!(focus(&mut visual), field);
    visual.simulate_keystrokes("shift-tab");
    assert_eq!(focus(&mut visual), field);
  }

  #[gpui_kit::test]
  fn space_and_enter_on_the_focused_markdown_title_open_go_to_file(cx: &mut TestAppContext) {
    use gpui_kit::test::TestWindowExt as _;
    init_app(cx);
    cx.update(crate::bind_keys);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("preview.md");
    fs::write(&path, "# Heading\n\nLong paragraph.\n".repeat(200)).unwrap();
    cx.update(|cx| open_document_window(path, cx));
    cx.run_until_parked();
    let mut visual = gpui_kit::VisualTestContext::from_window(cx.windows()[0], cx);
    for key in ["space", "enter"] {
      visual.simulate_keystrokes(if crate::title_bar::MENU_BUTTON {
        "tab tab"
      } else {
        "tab"
      });
      visual.update(gpui_kit::test::TestWindowExt::render_frame);
      let keystroke = gpui_kit::Keystroke::parse(key).unwrap();
      visual.simulate_event(gpui_kit::KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
        prefer_character_input: false,
      });
      visual.simulate_event(gpui_kit::KeyUpEvent { keystroke });
      visual.run_until_parked();
      visual.update(|window, cx| {
        window.render_frame(cx);
        assert!(window.context_stack().iter().any(|context| context.contains("Dialog")), "{key}");
      });
      visual.simulate_keystrokes("escape");
    }
  }

  #[gpui_kit::test]
  fn settings_action_creates_a_complete_editable_file_and_never_replaces_it(cx: &mut TestAppContext) {
    init_app(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config/settings.toml");
    let active = Settings {
      wrap_code: true,
      text_scale: 125,
      ..Settings::default()
    };
    cx.update(|cx| {
      cx.set_global(crate::settings::SettingsStore::new(Some(path.clone())));
      cx.set_global(crate::settings::AppSettings(active.clone()));
      crate::attach_shell_actions(cx);
      cx.dispatch_action(&crate::actions::OpenSettings);
    });
    cx.run_until_parked();
    assert_eq!(Settings::load(&path).unwrap(), active);
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("ui = \"\"") && text.contains("code = \"\"") && text.contains("[schemas]"));
    let handle = cx.windows()[0];
    assert_eq!(
      handle.update(cx, |_, window, cx| super::document_path(window, cx)).unwrap(),
      Some(path.canonicalize().unwrap())
    );
    let broken = "[theme\n";
    fs::write(&path, broken).unwrap();
    cx.dispatch_action(handle, crate::actions::OpenSettings);
    cx.run_until_parked();
    assert_eq!(cx.windows(), vec![handle]);
    assert_eq!(fs::read_to_string(path).unwrap(), broken);
  }

  #[gpui_kit::test]
  fn about_only_opens_the_project_when_the_link_is_chosen(cx: &mut TestAppContext) {
    init_app(cx);
    cx.update(crate::attach_shell_actions);
    open_empty(cx);
    cx.dispatch_action(cx.windows()[0], crate::actions::About);
    cx.run_until_parked();
    assert!(cx.has_pending_prompt());
    assert!(cx.opened_url().is_none());
    cx.simulate_prompt_answer("Open Project Page");
    cx.run_until_parked();
    assert_eq!(cx.opened_url().as_deref(), Some(env!("CARGO_PKG_REPOSITORY")));
  }

  #[gpui_kit::test]
  fn namesakes_get_folders_until_one_window_closes(cx: &mut TestAppContext) {
    init_app(cx);
    cx.update(crate::install_last_window_quit);
    let dir = tempfile::tempdir().unwrap();
    for name in ["one", "two"] {
      let folder = dir.path().join(name);
      fs::create_dir(&folder).unwrap();
      let path = folder.join("notes.txt");
      fs::write(&path, name).unwrap();
      cx.update(|cx| open_document_window(path, cx));
      cx.run_until_parked();
    }
    let titles = |cx: &TestAppContext| {
      let mut titles = cx
        .windows()
        .into_iter()
        .map(|handle| gpui_kit::VisualTestContext::from_window(handle, cx).window_title().unwrap())
        .collect::<Vec<_>>();
      titles.sort();
      titles
    };
    assert_eq!(titles(cx), ["notes.txt (one)", "notes.txt (two)"]);
    close_last_window(cx);
    cx.run_until_parked();
    assert_eq!(titles(cx), ["notes.txt"]);
  }

  #[gpui_kit::test]
  fn clipboard_windows_keep_the_resized_dimensions_but_not_the_position(cx: &mut TestAppContext) {
    use gpui_kit::{ClipboardItem, px, size};

    init_app(cx);
    cx.update(|cx| {
      cx.set_global(crate::settings::SettingsStore::new(None));
      crate::attach_app_handlers(cx);
    });
    cx.write_to_clipboard(ClipboardItem::new_string("clipboard text".to_owned()));
    cx.update(|cx| cx.dispatch_action(&crate::actions::NewFromClipboard));
    cx.run_until_parked();
    let first = cx.windows()[0];
    let resized = size(px(540.), px(420.));
    cx.simulate_window_resize(first, resized);
    cx.dispatch_action(first, crate::actions::NewFromClipboard);
    cx.run_until_parked();
    let second = cx.windows().into_iter().find(|window| *window != first).unwrap();
    let original = first.update(cx, |_, window, _| window.bounds()).unwrap();
    let opened = second.update(cx, |_, window, _| window.bounds()).unwrap();
    assert_eq!(opened.size, resized);
    assert_ne!(opened.origin, original.origin);
  }

  #[gpui_kit::test]
  fn simultaneous_opens_fit_the_display_and_full_screen_targets_only_its_window(cx: &mut TestAppContext) {
    init_app(cx);
    let display = cx.update(|cx| {
      crate::app_state::set_window_size(openit_core::app_state::WindowSize { width: 20_000., height: 20_000. }, cx);
      super::open_untitled_text("first".to_owned(), cx);
      super::open_untitled_text("second".to_owned(), cx);
      cx.primary_display().unwrap().visible_bounds()
    });
    cx.run_until_parked();
    let [first, second] = cx.windows().try_into().unwrap();
    let bounds = |handle: gpui_kit::AnyWindowHandle, cx: &mut TestAppContext| {
      handle.update(cx, |_, window, _| window.bounds()).unwrap()
    };
    let a = bounds(first, cx);
    let b = bounds(second, cx);
    assert_ne!(a.origin, b.origin);
    for window in [a, b] {
      assert!(window.right() <= display.right() && window.bottom() <= display.bottom());
      assert!(window.origin.x >= display.origin.x && window.origin.y >= display.origin.y);
    }
    second.update(cx, |_, window, _| window.activate_window()).unwrap();
    cx.dispatch_action(first, crate::actions::ToggleFullScreen);
    cx.run_until_parked();
    assert!(first.update(cx, |_, window, _| window.is_fullscreen()).unwrap());
    assert!(!second.update(cx, |_, window, _| window.is_fullscreen()).unwrap());
  }

  #[gpui_kit::test]
  fn missing_recent_is_reported_and_only_that_file_is_removed(cx: &mut TestAppContext) {
    init_app(cx);
    cx.update(crate::attach_shell_actions);
    open_empty(cx);
    let dir = tempfile::tempdir().unwrap();
    let keep = dir.path().join("kept.txt");
    let missing = dir.path().join("gone.txt");
    fs::write(&keep, "kept").unwrap();
    cx.update(|cx| {
      crate::app_state::record_recent(&keep, cx);
      crate::app_state::record_recent(&missing, cx);
    });
    let handle = cx.windows()[0];
    cx.dispatch_action(handle, crate::actions::OpenRecent { path: missing });
    cx.run_until_parked();
    assert!(cx.pending_prompt().unwrap().0.contains("gone.txt"));
    assert_eq!(cx.update(|cx| crate::app_state::recent(cx)), [keep]);
    cx.simulate_prompt_answer("Close");
    cx.dispatch_action(handle, crate::actions::ClearRecent);
    cx.run_until_parked();
    assert_eq!(cx.update(|cx| crate::app_state::recent(cx)), Vec::<PathBuf>::new());
  }

  #[gpui_kit::test]
  fn open_document_window_loads_in_the_background_and_opens_one_window(cx: &mut TestAppContext) {
    init_app(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.txt");
    fs::write(&path, "text").unwrap();

    cx.update(|cx| open_document_window(path, cx));
    assert_eq!(cx.windows().len(), 0);

    cx.run_until_parked();

    assert_eq!(cx.windows().len(), 1);
  }

  #[gpui_kit::test]
  fn launching_with_only_a_missing_file_shows_the_reason_in_an_empty_window(cx: &mut TestAppContext) {
    let recorded = init_app(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing.txt");

    let store = RecoveryStore::open(dir.path().join("drafts")).unwrap();
    cx.update(|cx| open_startup_windows(&store, vec![path], cx));
    cx.run_until_parked();

    assert_eq!(cx.windows().len(), 1);
    assert!(cx.windows()[0].downcast::<crate::empty_view::EmptyView>().is_some());
    assert!(cx.pending_prompt().unwrap().0.contains("missing.txt"));
    assert!(handed_off(&recorded).is_empty(), "{:?}", handed_off(&recorded));
  }

  #[gpui_kit::test]
  fn opening_a_folder_does_not_replace_the_empty_window_or_hand_it_off(cx: &mut TestAppContext) {
    let recorded = init_app(cx);
    open_empty(cx);
    let handle = cx.windows()[0];
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("not-a-file");
    fs::create_dir(&folder).unwrap();
    cx.update(|cx| apply_open_request(vec![folder], cx));
    cx.run_until_parked();
    assert_eq!(cx.windows(), [handle]);
    let (title, detail) = cx.pending_prompt().unwrap();
    assert!(title.contains("not-a-file") && detail.contains("folder"));
    assert!(handed_off(&recorded).is_empty(), "{:?}", handed_off(&recorded));
  }

  #[gpui_kit::test]
  fn a_file_with_no_reader_goes_to_the_system_opener(cx: &mut TestAppContext) {
    let recorded = init_app(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bundle.dmg");
    fs::write(&path, "not a document").unwrap();

    cx.update(|cx| open_document_window(path.clone(), cx));
    cx.run_until_parked();

    assert_eq!(cx.windows().len(), 0);
    assert_eq!(handed_off(&recorded), vec![fs::canonicalize(&path).unwrap()]);
  }

  #[gpui_kit::test]
  fn a_pdf_opens_in_the_reader(cx: &mut TestAppContext) {
    let recorded = init_app(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.pdf");
    fs::write(&path, openit_core::pdf::test_support::tiny_pdf_pages(&["one", "two"])).unwrap();

    cx.update(|cx| open_document_window(path, cx));
    cx.run_until_parked();

    assert_eq!(cx.windows().len(), 1);
    assert!(
      cx.windows()
        .first()
        .and_then(gpui_kit::AnyWindowHandle::downcast::<PdfView>)
        .is_some(),
      "a PDF opens in the PDF reader"
    );
    assert!(handed_off(&recorded).is_empty(), "{:?}", handed_off(&recorded));
  }

  #[gpui_kit::test]
  fn bytes_that_are_not_text_go_to_the_system_opener(cx: &mut TestAppContext) {
    let recorded = init_app(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.log");
    fs::write(&path, [0xff, 0xfe, 0x00, 0x01]).unwrap();

    cx.update(|cx| open_document_window(path.clone(), cx));
    cx.run_until_parked();

    assert_eq!(cx.windows().len(), 0);
    assert_eq!(handed_off(&recorded), vec![fs::canonicalize(&path).unwrap()]);
  }

  #[gpui_kit::test]
  fn the_system_opener_does_not_get_the_same_file_twice(cx: &mut TestAppContext) {
    let recorded = init_app(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.zip");
    fs::write(&path, "PK").unwrap();

    cx.update(|cx| open_document_window(path.clone(), cx));
    cx.run_until_parked();
    cx.update(|cx| open_document_window(path.clone(), cx));
    cx.run_until_parked();

    assert_eq!(handed_off(&recorded).len(), 1, "the shell handing it back must not loop");
    assert!(cx.pending_prompt().unwrap().0.contains("archive.zip"));
  }
  #[gpui_kit::test]
  fn drafts_open_before_cli_paths_and_deduplicate(cx: &mut TestAppContext) {
    init_app(cx);
    let dir = tempfile::tempdir().unwrap();
    let draft_path = dir.path().join("draft.txt");
    let cli_path = dir.path().join("cli.txt");
    fs::write(&draft_path, "on disk").unwrap();
    fs::write(&cli_path, "cli").unwrap();
    let store = RecoveryStore::open(dir.path().join("drafts")).unwrap();
    store
      .checkpoint(&Draft {
        session: SessionId::new(),
        path: Some(draft_path.clone()),
        disk: Some(openit_core::watch::Fingerprint::of(&draft_path).unwrap()),
        text: "recovered".to_owned(),
        cursor: 0,
        image: None,
        schema: None,
      })
      .unwrap();

    cx.update(|cx| open_startup_windows(&store, vec![draft_path, cli_path], cx));
    assert_eq!(
      cx.windows().len(),
      0,
      "draft listing runs off the UI thread when paths are given"
    );

    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 2, "the unique command-line path opens after recovery");
  }

  #[gpui_kit::test]
  fn startup_dedups_duplicate_cli_paths(cx: &mut TestAppContext) {
    init_app(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.txt");
    fs::write(&path, "text").unwrap();
    let store = RecoveryStore::open(dir.path().join("drafts")).unwrap();

    cx.update(|cx| open_startup_windows(&store, vec![path.clone(), path], cx));
    assert_eq!(cx.windows().len(), 0);
    cx.run_until_parked();

    assert_eq!(cx.windows().len(), 1);
  }

  #[gpui_kit::test]
  fn startup_lists_drafts_off_the_ui_thread(cx: &mut TestAppContext) {
    init_app(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.txt");
    fs::write(&path, "text").unwrap();
    let store = RecoveryStore::open(dir.path().join("drafts")).unwrap();
    store
      .checkpoint(&Draft {
        session: SessionId::new(),
        path: Some(path.clone()),
        disk: Some(openit_core::watch::Fingerprint::of(&path).unwrap()),
        text: "recovered".to_owned(),
        cursor: 0,
        image: None,
        schema: None,
      })
      .unwrap();

    cx.update(|cx| open_startup_windows(&store, Vec::new(), cx));
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1);
    cx.update(|cx| {
      let handle = cx.windows().into_iter().next().expect("one window");
      assert!(
        handle
          .update(cx, |_, window, _| window.root::<DocumentView>().flatten().is_some())
          .unwrap_or(false),
        "the empty window is filled with the recovered draft"
      );
    });
  }

  fn write_png(dir: &std::path::Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    image::RgbaImage::from_pixel(8, 8, image::Rgba([10, 20, 30, 255]))
      .save(&path)
      .unwrap();
    path
  }

  #[gpui_kit::test]
  fn turning_the_image_during_a_replacement_load_requires_a_decision(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = crate::document_view::tests::install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "pic.png");
    let next = doc.path().join("next.md");
    fs::write(&next, "next").unwrap();
    let loaded = openit_core::document::load_image(&path).unwrap();
    let (view, cx) = cx.add_window_view(|window, cx| ImageView::open(path, loaded, None, SessionId::new(), window, cx));
    cx.run_until_parked();
    cx.update(|window, cx| {
      super::confirm_leave_root(next, window, cx);
      window.dispatch_action(Box::new(crate::actions::RotateRight), cx);
    });
    cx.run_until_parked();
    assert!(cx.has_pending_prompt());
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert!(cx.update(|window, _| window.root::<ImageView>().flatten() == Some(view.clone())));
    assert!(view.read_with(cx, |view, _| view.is_dirty()));
  }

  #[gpui_kit::test]
  fn replacing_markdown_with_a_png_swaps_the_root_view(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, store) = crate::document_view::tests::install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let markdown = doc.path().join("notes.md");
    fs::write(&markdown, "# Hi\n").unwrap();
    let png = write_png(doc.path(), "pic.png");
    let loaded = load_text(&markdown).unwrap();
    let (view, cx) =
      cx.add_window_view(|window, cx| DocumentView::open(markdown, loaded, SessionId::new(), window, cx));
    let outgoing = view.read_with(cx, |view, _| view.session.session);

    cx.update(|window, cx| replace_document(png, window, cx));
    cx.run_until_parked();

    assert_eq!(cx.windows().len(), 1);
    assert!(
      cx.update(|window, _| window.root::<ImageView>().flatten().is_some()),
      "a PNG replace installs an image view"
    );
    assert_eq!(cx.window_title().as_deref(), Some("pic.png"));
    assert!(
      store.list().unwrap().iter().all(|draft| draft.session != outgoing),
      "the outgoing session leaves no recovery entry"
    );
  }

  #[gpui_kit::test]
  fn replacing_with_the_current_path_changes_nothing(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = crate::document_view::tests::install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path = doc.path().join("notes.md");
    fs::write(&path, "hello\n").unwrap();
    let loaded = load_text(&path).unwrap();
    let (view, cx) =
      cx.add_window_view(|window, cx| DocumentView::open(path.clone(), loaded, SessionId::new(), window, cx));
    let before = view.read_with(cx, |view, cx| (view.snapshot(cx).unwrap().text.to_string(), view.revision()));

    cx.update(|window, cx| replace_document(path, window, cx));
    cx.run_until_parked();

    assert_eq!(cx.windows().len(), 1);
    assert!(
      cx.update(|window, _| window.root::<DocumentView>().flatten().is_some()),
      "the document view stays put"
    );
    view.read_with(cx, |view, cx| {
      assert_eq!(view.snapshot(cx).unwrap().text.to_string(), before.0);
      assert_eq!(view.revision(), before.1);
    });
  }

  #[gpui_kit::test]
  fn replacing_with_a_path_open_elsewhere_focuses_that_window(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = crate::document_view::tests::install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path_a = doc.path().join("a.md");
    let path_b = doc.path().join("b.md");
    fs::write(&path_a, "aaa\n").unwrap();
    fs::write(&path_b, "bbb\n").unwrap();
    let loaded_a = load_text(&path_a).unwrap();
    let loaded_b = load_text(&path_b).unwrap();
    let a: WindowHandle<DocumentView> =
      cx.add_window(|window, cx| DocumentView::open(path_a, loaded_a, SessionId::new(), window, cx));
    let b: WindowHandle<DocumentView> =
      cx.add_window(|window, cx| DocumentView::open(path_b.clone(), loaded_b, SessionId::new(), window, cx));
    cx.run_until_parked();

    a.update(cx, |_, window, _| window.activate_window()).unwrap();
    a.update(cx, |_, window, cx| replace_document(path_b, window, cx)).unwrap();
    cx.run_until_parked();

    assert_eq!(cx.update(|cx| cx.active_window()), Some(b.into()));
    assert_eq!(cx.windows().len(), 2);
    a.update(cx, |view, _, cx| {
      assert_eq!(view.title(), "a.md");
      assert_eq!(view.snapshot(cx).unwrap().text.to_string(), "aaa\n");
    })
    .unwrap();
  }

  #[gpui_kit::test]
  fn replacing_a_dirty_document_prompts_and_cancel_keeps_the_buffer(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = crate::document_view::tests::install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path = doc.path().join("notes.txt");
    let other = doc.path().join("other.txt");
    fs::write(&path, "old\n").unwrap();
    fs::write(&other, "other\n").unwrap();
    let loaded = load_text(&path).unwrap();
    let (view, cx) = cx.add_window_view(|window, cx| DocumentView::open(path, loaded, SessionId::new(), window, cx));
    cx.simulate_input("x");
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.is_dirty()));

    cx.update(|window, cx| replace_document(other, window, cx));
    cx.run_until_parked();
    assert!(cx.has_pending_prompt());
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();

    view.read_with(cx, |view, cx| {
      assert!(view.is_dirty());
      assert!(view.snapshot(cx).unwrap().text.to_string().starts_with('x'));
    });
    assert_eq!(cx.windows().len(), 1);
    assert!(cx.update(|window, _| window.root::<DocumentView>().flatten().is_some()));
  }
  #[gpui_kit::test]
  fn an_open_request_opens_a_window_and_a_repeat_focuses_it(cx: &mut TestAppContext) {
    init_app(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.txt");
    fs::write(&path, "hello").unwrap();

    cx.update(|cx| apply_open_request(vec![path.clone()], cx));
    cx.run_until_parked();
    let first = cx.windows().into_iter().next();
    assert!(first.is_some(), "the first request opens a window");

    cx.update(|cx| apply_open_request(vec![path], cx));
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1);
    assert_eq!(cx.update(|cx| cx.active_window()), first);
  }

  #[gpui_kit::test]
  fn startup_with_no_paths_and_no_drafts_opens_one_empty_window(cx: &mut TestAppContext) {
    init_app(cx);
    let dir = tempfile::tempdir().unwrap();
    let store = RecoveryStore::open(dir.path().join("drafts")).unwrap();

    cx.update(|cx| open_startup_windows(&store, Vec::new(), cx));
    cx.run_until_parked();

    assert_eq!(cx.windows().len(), 1);
    assert!(
      cx.windows()
        .first()
        .and_then(gpui_kit::AnyWindowHandle::downcast::<EmptyView>)
        .is_some(),
      "a launch with no paths and no drafts yields one EmptyView"
    );
  }

  #[gpui_kit::test]
  fn an_open_request_fills_the_empty_window_and_a_second_opens_another(cx: &mut TestAppContext) {
    init_app(cx);
    open_empty(cx);
    let empty = cx.windows().into_iter().next().expect("one empty window");
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("a.txt");
    let second = dir.path().join("b.txt");
    fs::write(&first, "a").unwrap();
    fs::write(&second, "b").unwrap();
    let recent = [second.canonicalize().unwrap(), first.canonicalize().unwrap()];

    cx.update(|cx| apply_open_request(vec![first], cx));
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1);
    assert_eq!(cx.windows()[0], empty, "filling keeps the same window handle");
    assert!(
      empty
        .update(cx, |_, window, _| window.root::<DocumentView>().flatten().is_some())
        .unwrap(),
      "the empty root becomes a DocumentView"
    );

    cx.update(|cx| apply_open_request(vec![second], cx));
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 2, "a second request opens a new window");
    assert_eq!(cx.update(|cx| crate::app_state::recent(cx)), recent);
  }

  #[gpui_kit::test]
  fn reopen_with_zero_windows_opens_one_empty(cx: &mut TestAppContext) {
    init_app(cx);
    assert!(cx.windows().is_empty(), "{:?}", cx.windows());
    cx.update(on_reopen);
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1);
    assert!(
      cx.windows()
        .first()
        .and_then(gpui_kit::AnyWindowHandle::downcast::<EmptyView>)
        .is_some(),
      "reopen with zero windows opens EmptyView"
    );

    cx.update(on_reopen);
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1, "reopen with a window open does nothing");
  }

  #[gpui_kit::test]
  fn two_reopens_before_the_window_exists_open_one_window(cx: &mut TestAppContext) {
    init_app(cx);
    cx.update(on_reopen);
    cx.update(on_reopen);
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1, "the second reopen joins the pending open");

    close_last_window(cx);
    cx.run_until_parked();
    cx.update(on_reopen);
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1, "a finished open does not block the next one");
  }

  #[gpui_kit::test]
  fn closing_the_last_window_follows_the_platform(cx: &mut TestAppContext) {
    init_app(cx);
    cx.update(crate::install_last_window_quit);
    open_empty(cx);
    assert_eq!(cx.windows().len(), 1);

    close_last_window(cx);
    cx.run_until_parked();

    assert!(cx.windows().is_empty(), "{:?}", cx.windows());
    let quit = cx.update(|cx| cx.global::<crate::QuitCommitted>().0);
    assert_eq!(quit, !cfg!(target_os = "macos"));
    if !quit {
      cx.update(on_reopen);
      cx.run_until_parked();
      assert_eq!(cx.windows().len(), 1, "dock reopen still opens an empty window");
    }
  }

  #[gpui_kit::test]
  fn closing_the_last_window_while_an_open_is_in_flight_does_not_quit(cx: &mut TestAppContext) {
    init_app(cx);
    cx.update(crate::install_last_window_quit);
    open_empty(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.txt");
    fs::write(&path, "text").unwrap();

    cx.update(|cx| open_document_window(path, cx));
    assert_eq!(cx.windows().len(), 1, "the document has not opened yet");
    close_last_window(cx);
    assert!(cx.windows().is_empty(), "{:?}", cx.windows());
    assert!(!cx.update(|cx| cx.global::<crate::QuitCommitted>().0));

    cx.run_until_parked();

    assert_eq!(cx.windows().len(), 1, "the in-flight open still produces a window");
    assert!(!cx.update(|cx| cx.global::<crate::QuitCommitted>().0));
  }

  #[test]
  fn a_new_window_steps_from_the_frontmost_and_wraps_at_the_display_edge() {
    use gpui_kit::{Bounds, point, px, size};

    let display = Bounds::new(point(px(0.), px(0.)), size(px(1600.), px(1000.)));
    let window = size(px(960.), px(720.));

    let first = Bounds::new(point(px(320.), px(140.)), window);
    let stepped = super::cascaded_bounds(first, display, window);
    assert_eq!(stepped.origin, point(px(348.), px(168.)));

    let last = Bounds::new(point(px(640.), px(270.)), window);
    let wrapped = super::cascaded_bounds(last, display, window);
    assert_eq!(wrapped.origin, point(px(28.), px(28.)), "no room to step: back to the corner");
  }
}
