//! The one store for what the application remembers between launches.

use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui_kit::{App, AppContext as _, BorrowAppContext as _, Global, Task};
use openit_core::app_state::{AppState, PdfPlace, WindowSize};

/// Scrolling and resizing report constantly; one write covers a burst.
const WRITE_DELAY: Duration = Duration::from_millis(500);

/// The remembered state and its pending write. Without a path nothing is
/// written, which is how tests run.
#[derive(Default)]
struct StateStore {
  path: Option<PathBuf>,
  state: AppState,
  write: Option<Task<()>>,
}

impl Global for StateStore {}

/// Load the remembered state from `path`.
pub(crate) fn init(path: Option<PathBuf>, cx: &mut App) {
  let state = path.as_deref().map_or_else(AppState::default, AppState::load);
  cx.set_global(StateStore { path, state, write: None });
}

fn update(cx: &mut App, change: impl FnOnce(&mut AppState)) {
  cx.update_default_global::<StateStore, _>(|store, cx| {
    let before = store.state.clone();
    change(&mut store.state);
    if store.state == before || store.path.is_none() {
      return;
    }
    store.write = Some(cx.spawn(async move |cx| {
      cx.background_executor().timer(WRITE_DELAY).await;
      let (path, state) = cx.read_global::<StateStore, _>(|store, _| (store.path.clone(), store.state.clone()));
      let Some(path) = path else { return };
      let saved = cx.background_spawn(async move { state.save(&path) }).await;
      if let Err(error) = saved {
        tracing::warn!(%error, "application state not saved");
      }
    }));
  });
}

/// Write now what a pending write still holds; called while quitting.
pub(crate) fn flush(cx: &mut App) {
  cx.update_default_global::<StateStore, _>(|store, _| {
    if store.write.take().is_some()
      && let Some(path) = &store.path
      && let Err(error) = store.state.save(path)
    {
      tracing::warn!(%error, "application state not saved");
    }
  });
}

/// Recent files, newest first.
pub(crate) fn recent(cx: &App) -> Vec<PathBuf> {
  cx.try_global::<StateStore>()
    .map_or_else(Vec::new, |store| store.state.recent().to_vec())
}

/// Put `path` at the front of the recent files, here and in the system's own list.
pub(crate) fn record_recent(path: &Path, cx: &mut App) {
  update(cx, |state| state.record_recent(path));
  cx.add_recent_document(path);
  refresh_recent(cx);
}

/// Drop only the entry that could not be reopened.
pub(crate) fn forget_recent(path: &Path, cx: &mut App) {
  update(cx, |state| state.forget_recent(path));
  refresh_recent(cx);
}

/// Forget every recent file.
pub(crate) fn clear_recent(cx: &mut App) {
  update(cx, AppState::clear_recent);
  refresh_recent(cx);
}

fn refresh_recent(cx: &mut App) {
  #[cfg(target_os = "windows")]
  {
    let entries = recent(cx).into_iter().map(|path| std::iter::once(path).collect()).collect();
    cx.update_jump_list(Vec::new(), entries).detach();
  }
  crate::menus::install(cx);
}

/// The size the last window had.
pub(crate) fn window_size(cx: &App) -> Option<WindowSize> {
  cx.try_global::<StateStore>().and_then(|store| store.state.window())
}

/// Remember the size for the next window.
pub(crate) fn set_window_size(size: WindowSize, cx: &mut App) {
  update(cx, |state| state.set_window(size));
}

/// Where the PDF at `path` was left.
pub(crate) fn pdf_place(path: &Path, cx: &App) -> Option<PdfPlace> {
  cx.try_global::<StateStore>().and_then(|store| store.state.pdf_place(path))
}

/// Remember where the PDF at `path` was left.
pub(crate) fn set_pdf_place(path: &Path, place: PdfPlace, cx: &mut App) {
  update(cx, |state| state.set_pdf_place(path, place));
}
