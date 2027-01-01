//! The PDF document surface: continuous pages, zoom, page navigation, and the
//! password prompt.

mod navigation;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use crate::drop::{apply_external_paths, external_paths_ring};
use gpui_kit::base::{Scrollbar, ScrollbarHandle};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Copy, Escape, SelectAll};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _};
use gpui_kit::prelude::{FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _};
use gpui_kit::{
  AnyElement, AnyWindowHandle, App, AppContext as _, BorrowAppContext as _, Bounds, ContentMask, Context, Corners,
  Entity, ExternalPaths, FocusHandle, IntoElement, MouseButton, ParentElement as _, PinchEvent, Pixels, Point, Render,
  ScrollDelta, ScrollEvent, Size, Styled as _, Subscription, Task, Window, canvas, div, px, size,
};
use openit_core::app_state::PdfPlace;
use openit_core::document::{Loaded, LoadedPdf, Revision, load_pdf, load_text};
use openit_core::pdf::{DisplayRect, PageGeometry, PdfDocument, PdfOpenError, open_pdf, render_page};
use openit_core::pdf_markdown::{Conversion, ConvertOutcome, ConvertRequest, convert_to_markdown};
use openit_core::pdf_text;
use openit_core::pdf_text::{Match, TextLayer, TextPos};
use openit_core::save::save_bytes;
use openit_core::watch::{FileWatch, Fingerprint};

use crate::actions::{
  ActualSize, CloseWindow, CodeFont, ColorTheme, ConvertToMarkdown, Find, GoToFile, GoToPage, NextMatch, PdfPages,
  PreviousMatch, RevealFile, ScrollLeft, ScrollLineDown, ScrollLineUp, ScrollPageDown, ScrollPageUp, ScrollRight,
  ScrollToBottom, ScrollToTop, ToggleMode, UiFont, ZoomIn, ZoomOut, ZoomToFit,
};
use crate::document_view::{DocumentView, PAGE_OVERLAP, SCROLL_LINE};
use crate::find_bar::{FindBar, FindBarEvent};
use crate::font_picker::{FontPicker, FontPickerEvent, FontSlot};
use crate::heading_picker::HeadingPicker;
use crate::image_decode;
use crate::nearby_picker::{NearbyPicker, NearbyPickerEvent};
use crate::pdf_prompts::{GoToPage as GoToPagePrompt, GoToPageEvent, PasswordPrompt, PasswordPromptEvent};
use crate::session::PendingCleanups;
use crate::theme_picker::{ThemePicker, ThemePickerEvent};
use crate::title_bar::{file_name, title_bar, toolbar_button};
use crate::updater::dialog::{UpdateEvent, UpdateView};

/// Space above, below, and between pages, in window pixels.
const PAGE_GAP: f32 = 16.0;
/// Zoom bounds, so a wheel flick cannot leave a page invisible or fill memory.
const MIN_SCALE: f32 = 0.1;
const MAX_SCALE: f32 = 8.0;
/// One zoom step.
const ZOOM_STEP: f32 = 1.25;
/// Rendered pages kept per window, in bytes of BGRA.
const MAX_CACHE_BYTES: usize = 256 * 1024 * 1024;
/// Pages rendered ahead of and behind the visible ones.
const PREFETCH: usize = 1;
/// In-flight `render_page` jobs kept at once.
const MAX_RENDER_JOBS: usize = 4;

/// How the pages are sized.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Zoom {
  /// The widest page fills the window.
  FitWidth,
  /// One PDF point per this many window pixels.
  Scale(f32),
}

/// Where the document stands.
enum Load {
  /// Parsing off the UI thread.
  Opening,
  /// Waiting for a password; `wrong` after a rejected attempt.
  Locked { wrong: bool },
  /// Ready to read.
  Ready(Arc<PdfDocument>),
  /// Nothing to show but the reason.
  Failed(String),
}

/// GPUI offsets grow negative to the right and down, opposite to the reader's position.
#[derive(Clone, Default)]
struct PageScroll(Rc<PageScrollInner>);

#[derive(Default)]
struct PageScrollInner {
  viewport: Cell<Bounds<Pixels>>,
  content: Cell<Size<Pixels>>,
  position: Cell<Point<Pixels>>,
  inset: Cell<Pixels>,
}

impl PageScroll {
  fn requested(&self) -> Point<Pixels> {
    self.0.position.get()
  }

  /// Publish the geometry the thumb is sized against.
  fn publish(&self, viewport: Bounds<Pixels>, content: Size<Pixels>, inset: Pixels) {
    self.0.inset.set(inset);
    self.0.viewport.set(viewport);
    self.0.content.set(size(content.width, content.height + inset));
  }

  /// Publish where the reader is now, so the next frame does not read a
  /// position the reader has already left.
  fn set_position(&self, position: Point<Pixels>) {
    self.0.position.set(position);
  }
}

impl ScrollbarHandle for PageScroll {
  fn viewport_bounds(&self) -> Bounds<Pixels> {
    self.0.viewport.get()
  }

  fn offset(&self) -> Point<Pixels> {
    let position = self.requested();
    Point {
      x: -position.x,
      y: -position.y - self.0.inset.get(),
    }
  }

  fn set_offset(&self, offset: Point<Pixels>) {
    self.set_position(Point {
      x: -offset.x,
      y: -offset.y - self.0.inset.get(),
    });
  }

  fn content_size(&self) -> Size<Pixels> {
    self.0.content.get()
  }
}

/// Which of the window's three views is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
  /// The pages themselves.
  Pdf,
  /// The generated Markdown, in one of its two modes.
  Markdown,
}

/// The file choice belongs to the window, not to the PDF revision being parsed.
enum MarkdownRequest {
  Choosing { _task: Task<()> },
  ConvertAfterOpen,
}

/// A conversion in flight.
struct ConvertJob {
  #[allow(dead_code, reason = "dropping the task cancels the UI half of the job")]
  task: Task<()>,
  cancelled: Arc<std::sync::atomic::AtomicBool>,
  progress: Option<(u32, u32)>,
}

/// How far the text layer has come.
enum Text {
  /// Waiting for the document to parse.
  Pending,
  /// Reading the runs off the UI thread.
  Indexing,
  /// Every run, ready for search and selection.
  Ready(Arc<TextLayer>),
  /// The runs could not be read.
  Failed(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Search {
  Typing,
  Ready,
  Reload,
}

/// The overlay floating over the pages, at most one at a time.
enum Prompt {
  Heading(Entity<HeadingPicker>),
  /// The protected-document password field.
  Password(Entity<PasswordPrompt>),
  /// The go-to-page field.
  GoToPage(Entity<GoToPagePrompt>),
  /// The theme picker.
  Theme(Entity<ThemePicker>),
  /// The font picker.
  Font(Entity<FontPicker>),
  /// The nearby-files picker.
  Nearby(Entity<NearbyPicker>),
  /// The in-app updates dialog.
  Updates(Entity<UpdateView>),
}

impl Prompt {
  fn element(&self) -> AnyElement {
    match self {
      Self::Heading(view) => view.clone().into_any_element(),
      Self::Password(view) => view.clone().into_any_element(),
      Self::GoToPage(view) => view.clone().into_any_element(),
      Self::Theme(view) => view.clone().into_any_element(),
      Self::Font(view) => view.clone().into_any_element(),
      Self::Nearby(view) => view.clone().into_any_element(),
      Self::Updates(view) => view.clone().into_any_element(),
    }
  }
}

/// Releasing a selection or reloading drops the task that follows the pointer past a page edge.
enum Pointer {
  Paper,
  Text,
  Selecting { anchor: TextPos, _scroll: Task<()> },
}

/// One PDF document in its own window.
pub struct PdfView {
  path: PathBuf,
  bytes: Arc<Vec<u8>>,
  disk: Fingerprint,
  password: Option<String>,
  load: Load,
  open_task: Option<Task<()>>,
  /// Bumped only on reload. Page renders also check their device scale key.
  generation: u64,
  zoom: Zoom,
  position: Point<Pixels>,
  /// Restored once both document and viewport have arrived.
  restore: Option<PdfPlace>,
  viewport: Rc<Cell<Option<Bounds<Pixels>>>>,
  scroll: PageScroll,
  cache: PageCache,
  render_tasks: HashMap<(usize, u32), Task<()>>,
  render_scale_key: Option<u32>,
  layout_cache: RefCell<Option<CachedLayout>>,
  overlay_cache: Option<Rc<OverlayCache>>,
  text: Text,
  text_task: Option<Task<()>>,
  find: Option<Entity<FindBar>>,
  find_subscription: Option<Subscription>,
  markdown_subscription: Option<Subscription>,
  matches: Arc<[Match]>,
  current_match: Option<usize>,
  search_task: Option<Task<()>>,
  reload_query: Option<String>,
  /// Keep a revealed hit as the search origin through subsequent keystrokes.
  search_origin: Option<usize>,
  selection: Option<(TextPos, TextPos)>,
  pointer: Pointer,
  markdown_request: Option<MarkdownRequest>,
  convert: Option<ConvertJob>,
  notice: Option<String>,
  view: View,
  /// The generated Markdown document, once it exists on disk.
  markdown: Option<Entity<DocumentView>>,
  /// The quit collector asks without an app context. Updated by the document observer.
  markdown_dirty: bool,
  prompt: Option<Prompt>,
  prompt_subscription: Option<Subscription>,
  closing: bool,
  close_decided: bool,
  watch_task: Option<Task<()>>,
  reload_task: Option<Task<()>>,
  #[allow(dead_code, reason = "the handle keeps the platform watcher alive")]
  watch: Option<FileWatch>,
  #[cfg(test)]
  watch_sender: Option<async_channel::Sender<()>>,
  window_handle: AnyWindowHandle,
  focus: FocusHandle,
  #[allow(dead_code, reason = "the subscription keeps the appearance observer alive")]
  appearance_observation: Option<Subscription>,
}

impl PdfView {
  /// Open a PDF document read from disk. Parsing runs off the UI thread, so
  /// the window appears at once and fills in when the pages are known.
  pub fn open(path: PathBuf, loaded: LoadedPdf, window: &mut Window, cx: &mut Context<Self>) -> Self {
    let restore = crate::app_state::pdf_place(&path, cx);
    let zoom = restore
      .and_then(|place| place.scale)
      .filter(|scale| scale.is_finite())
      .map_or(Zoom::FitWidth, |scale| Zoom::Scale(scale.clamp(MIN_SCALE, MAX_SCALE)));
    crate::window::report_document(Some(&path), false, window, cx);
    let mut view = Self {
      path,
      bytes: loaded.bytes,
      disk: loaded.disk,
      password: None,
      load: Load::Opening,
      open_task: None,
      generation: 0,
      zoom,
      position: Point::default(),
      restore,
      viewport: Rc::new(Cell::new(None)),
      scroll: PageScroll::default(),
      cache: PageCache::default(),
      render_tasks: HashMap::new(),
      render_scale_key: None,
      layout_cache: RefCell::new(None),
      overlay_cache: None,
      text: Text::Pending,
      text_task: None,
      find: None,
      find_subscription: None,
      markdown_subscription: None,
      matches: Arc::from([]),
      current_match: None,
      search_task: None,
      reload_query: None,
      search_origin: None,
      selection: None,
      pointer: Pointer::Paper,
      markdown_request: None,
      convert: None,
      notice: None,
      view: View::Pdf,
      markdown: None,
      markdown_dirty: false,
      prompt: None,
      prompt_subscription: None,
      closing: false,
      close_decided: false,
      watch_task: None,
      reload_task: None,
      watch: None,
      #[cfg(test)]
      watch_sender: None,
      window_handle: window.window_handle(),
      focus: cx.focus_handle(),
      appearance_observation: Some(crate::theme::observe_appearance(window)),
    };
    window.focus(&view.focus, cx);
    Self::install_close_guard(window, cx);
    view.start_open(window, cx);
    view.start_watch(window, cx);
    view
  }

  /// The file name, for the title bar.
  pub fn title(&self) -> String {
    self
      .path
      .file_name()
      .map_or_else(|| "Untitled".to_owned(), |name| name.to_string_lossy().into_owned())
  }
  pub(crate) fn path(&self) -> &Path {
    &self.path
  }

  /// Prompt if generated Markdown is dirty, then `on_ready`. Cancel leaves the buffer.
  pub(crate) fn confirm_leave(
    &self,
    window: &mut Window,
    cx: &mut Context<Self>,
    on_ready: impl FnOnce(&mut Window, &mut App) + 'static,
  ) {
    if let Some(markdown) = self.markdown.clone() {
      markdown.update(cx, |document, cx| document.confirm_leave(window, cx, on_ready));
      return;
    }
    on_ready(window, cx);
  }

  pub(crate) fn end_session_without_draft(&self, cx: &mut Context<Self>) {
    if let Some(markdown) = self.markdown.clone() {
      markdown.update(cx, |document, cx| document.end_session_without_draft(cx));
    }
  }

  /// The parsed document, once it is ready.
  const fn document(&self) -> Option<&Arc<PdfDocument>> {
    match &self.load {
      Load::Ready(document) => Some(document),
      _ => None,
    }
  }

  /// How many pages the document has.
  pub fn page_count(&self) -> Option<usize> {
    self.document().map(|document| document.page_count())
  }

  /// The page filling the middle of the window.
  pub fn current_page(&self) -> Option<usize> {
    let (layout, viewport) = self.layout()?;
    Some(current_page(&layout, self.position.y, viewport.size.height))
  }

  /// The left side of the status bar.
  pub fn status_text(&self) -> Option<String> {
    let count = self.page_count()?;
    let page = self.current_page().unwrap_or(0).saturating_add(1);
    Some(format!("Page {page} of {count}"))
  }

  /// The right side of the status bar.
  pub fn zoom_percent(&self) -> Option<u32> {
    self.document().map(|_| percent(self.scale()))
  }

  /// The message shown in place of the pages, when the document cannot be read.
  pub const fn failure(&self) -> Option<&str> {
    match &self.load {
      Load::Failed(reason) => Some(reason.as_str()),
      _ => None,
    }
  }

  /// Whether the window is waiting for a password.
  pub const fn is_locked(&self) -> bool {
    matches!(self.load, Load::Locked { .. })
  }

  /// Parse the document, prompting for a password when it needs one.
  fn start_open(&mut self, window: &Window, cx: &Context<Self>) {
    let bytes = Arc::clone(&self.bytes);
    let password = self.password.clone();
    let generation = self.generation;
    self.open_task = Some(cx.spawn_in(window, async move |view, cx| {
      let opened = cx.background_spawn(async move { open_pdf(bytes, password.as_deref()) }).await;
      let _ = view.update_in(cx, |view, window, cx| {
        if view.generation != generation {
          return;
        }
        match opened {
          Ok(document) => {
            view.load = Load::Ready(Arc::new(document));
            if view.prompt.is_some() {
              view.close_prompt(window, cx);
            }
            if view.generation > 0 {
              view.set_scroll(view.position, cx);
            }
            view.start_indexing(window, cx);
            if matches!(view.markdown_request, Some(MarkdownRequest::ConvertAfterOpen)) {
              view.markdown_request = None;
              view.generate_markdown(window, cx);
            }
          },
          Err(PdfOpenError::NeedsPassword) => {
            view.load = Load::Locked { wrong: false };
            view.open_password_prompt(window, cx);
          },
          Err(PdfOpenError::WrongPassword) => {
            view.load = Load::Locked { wrong: true };
            view.open_password_prompt(window, cx);
          },
          Err(error) => {
            view.load = Load::Failed(error.to_string());
            view.close_prompt(window, cx);
          },
        }
        if !matches!(view.load, Load::Ready(_)) {
          if view.find.is_some() {
            view.search(String::new(), Search::Reload, window, cx);
          }
          if matches!(view.load, Load::Failed(_))
            && matches!(view.markdown_request, Some(MarkdownRequest::ConvertAfterOpen))
          {
            view.markdown_request = None;
          }
        }
        cx.notify();
      });
    }));
  }

  /// Try `password` on a protected document.
  pub fn submit_password(&mut self, password: String, window: &Window, cx: &mut Context<Self>) {
    self.password = Some(password);
    self.load = Load::Opening;
    self.cache.clear();
    self.render_tasks.clear();
    self.render_scale_key = None;
    self.layout_cache.replace(None);
    self.overlay_cache = None;
    self.start_open(window, cx);
    cx.notify();
  }

  fn open_password_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    let wrong = matches!(self.load, Load::Locked { wrong: true });
    if let Some(Prompt::Password(prompt)) = &self.prompt
      && !wrong
    {
      prompt.update(cx, |prompt, cx| prompt.focus(window, cx));
      return;
    }
    self.finish_preview(window, cx);
    let prompt = cx.new(|cx| PasswordPrompt::new(wrong, window, cx));
    self.prompt_subscription = Some(cx.subscribe_in(
      &prompt,
      window,
      move |view, _, event: &PasswordPromptEvent, window, cx| match event {
        PasswordPromptEvent::Submit(password) => {
          view.prompt = None;
          view.prompt_subscription = None;
          view.submit_password(password.clone(), window, cx);
        },
        PasswordPromptEvent::Cancel => {
          // Keep the document locked: the window offers to ask again.
          view.load = Load::Locked { wrong: false };
          view.close_prompt(window, cx);
        },
      },
    ));
    self.prompt = Some(Prompt::Password(prompt));
    cx.notify();
  }

  fn open_go_to_page(&mut self, _: &GoToPage, window: &mut Window, cx: &mut Context<Self>) {
    if let Some(Prompt::GoToPage(prompt)) = &self.prompt {
      prompt.update(cx, |prompt, cx| prompt.focus(window, cx));
      return;
    }
    let Some(count) = self.page_count() else {
      return;
    };
    self.finish_preview(window, cx);
    let prompt = cx.new(|cx| GoToPagePrompt::new(self.current_page().unwrap_or(0), count, window, cx));
    self.prompt_subscription =
      Some(
        cx.subscribe_in(&prompt, window, move |view, _, event: &GoToPageEvent, window, cx| {
          if let GoToPageEvent::Jump(page) = event {
            view.scroll_to_page(*page, cx);
          }
          view.close_prompt(window, cx);
        }),
      );
    self.prompt = Some(Prompt::GoToPage(prompt));
    cx.notify();
  }

  fn open_theme_picker(&mut self, _: &ColorTheme, window: &mut Window, cx: &mut Context<Self>) {
    if let Some(Prompt::Theme(_)) = &self.prompt {
      return;
    }
    self.finish_preview(window, cx);
    let picker = cx.new(|cx| ThemePicker::new(window, cx));
    self.prompt_subscription =
      Some(
        cx.subscribe_in(&picker, window, move |view, _, event: &ThemePickerEvent, window, cx| {
          if matches!(event, ThemePickerEvent::Close) {
            view.close_prompt(window, cx);
          }
        }),
      );
    self.prompt = Some(Prompt::Theme(picker));
    cx.notify();
  }

  fn open_ui_font_picker(&mut self, _: &UiFont, window: &mut Window, cx: &mut Context<Self>) {
    self.open_font_picker(FontSlot::Ui, window, cx);
  }

  fn open_code_font_picker(&mut self, _: &CodeFont, window: &mut Window, cx: &mut Context<Self>) {
    self.open_font_picker(FontSlot::Code, window, cx);
  }

  fn open_font_picker(&mut self, slot: FontSlot, window: &mut Window, cx: &mut Context<Self>) {
    if let Some(Prompt::Font(picker)) = &self.prompt
      && picker.read(cx).slot() == slot
    {
      picker.update(cx, |picker, cx| picker.focus(window, cx));
      return;
    }
    self.finish_preview(window, cx);
    let picker = cx.new(|cx| FontPicker::new(slot, window, cx));
    self.prompt_subscription =
      Some(
        cx.subscribe_in(&picker, window, move |view, _, event: &FontPickerEvent, window, cx| {
          if matches!(event, FontPickerEvent::Close) {
            view.close_prompt(window, cx);
          }
        }),
      );
    self.prompt = Some(Prompt::Font(picker));
    cx.notify();
  }

  fn open_nearby_picker(&mut self, _: &GoToFile, window: &mut Window, cx: &mut Context<Self>) {
    if let Some(Prompt::Nearby(_)) = &self.prompt {
      return;
    }
    self.finish_preview(window, cx);
    let picker = cx.new(|cx| NearbyPicker::new(Some(&self.path), window, cx));
    self.prompt_subscription =
      Some(
        cx.subscribe_in(&picker, window, move |view, _, event: &NearbyPickerEvent, window, cx| {
          if matches!(event, NearbyPickerEvent::Close) {
            view.close_prompt(window, cx);
          }
        }),
      );
    self.prompt = Some(Prompt::Nearby(picker));
    cx.notify();
  }

  fn finish_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    self.clear_notice(cx);
    match &self.prompt {
      Some(Prompt::Theme(picker)) => picker.update(cx, |picker, cx| picker.finish(window, cx)),
      Some(Prompt::Font(picker)) => picker.update(cx, |picker, cx| picker.finish(window, cx)),
      _ => {},
    }
  }

  pub(crate) fn open_updates(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    if let Some(Prompt::Updates(view)) = &self.prompt {
      view.update(cx, |view, cx| view.focus(window, cx));
      return;
    }
    self.finish_preview(window, cx);
    if let Some(markdown) = &self.markdown {
      markdown.update(cx, |document, cx| document.dismiss_overlay(window, cx));
    }
    let view = cx.new(|cx| UpdateView::new(window, cx));
    self.prompt_subscription = Some(cx.subscribe_in(&view, window, |this, _, _: &UpdateEvent, window, cx| {
      this.close_prompt(window, cx);
    }));
    self.prompt = Some(Prompt::Updates(view));
    cx.notify();
  }

  fn close_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    self.finish_preview(window, cx);
    self.prompt = None;
    self.prompt_subscription = None;
    if let Some(document) = self.markdown.clone().filter(|_| self.shows_markdown()) {
      document.update(cx, |document, cx| document.focus_surface(window, cx));
    } else {
      window.focus(&self.focus, cx);
    }
    cx.notify();
  }

  /// The scale in effect, resolving `FitWidth` against the current viewport.
  fn scale(&self) -> f32 {
    match self.zoom {
      Zoom::Scale(scale) => scale,
      Zoom::FitWidth => {
        let Some((document, viewport)) = self.document().zip(self.viewport.get()) else {
          return 1.0;
        };
        fit_width_scale(document.pages(), viewport.size.width)
      },
    }
  }

  /// Every page's place at the scale and viewport in effect.
  fn layout(&self) -> Option<(Layout, Bounds<Pixels>)> {
    let document = self.document()?;
    let viewport = self.viewport.get()?;
    let page_count = document.page_count();
    let scale = self.scale();
    let key = scale.to_bits();
    let viewport_width = viewport.size.width;
    if let Some(cached) = self.layout_cache.borrow().as_ref()
      && cached.page_count == page_count
      && cached.scale_key == key
      && cached.viewport_width == viewport_width
    {
      return Some((cached.layout.clone(), viewport));
    }
    let laid = layout(document.pages(), scale, viewport.size.width);
    self.layout_cache.replace(Some(CachedLayout {
      page_count,
      scale_key: key,
      viewport_width,
      layout: laid.clone(),
    }));
    Some((laid, viewport))
  }

  /// Leave room above the first page to reveal even its first line under the results.
  fn find_inset(&self) -> Pixels {
    if self.find.is_none() || self.matches.is_empty() {
      return px(0.);
    }
    let height = px(crate::find_bar::panel_height(self.matches.len()) + 16.);
    self
      .viewport
      .get()
      .map_or(height, |viewport| height.min(viewport.size.height * 0.8))
  }

  fn set_scroll(&mut self, requested: Point<Pixels>, cx: &mut Context<Self>) {
    let Some((layout, viewport)) = self.layout() else {
      return;
    };
    let position = layout.clamp(requested, viewport.size, self.find_inset());
    self.scroll.set_position(position);
    if self.position != position {
      self.search_origin = None;
      self.notice = None;
      let vertical_change = self.position.y != position.y;
      self.position = position;
      if vertical_change {
        self.remember_place(&layout, cx);
      }
      cx.notify();
    }
  }

  fn remember_place(&self, layout: &Layout, cx: &mut App) {
    let page = layout.page_at(self.position.y);
    let Some(bounds) = layout.pages.get(page) else {
      return;
    };
    let offset = (f32::from(self.position.y - bounds.origin.y) / f32::from(bounds.size.height)).clamp(0., 1.);
    let scale = match self.zoom {
      Zoom::FitWidth => None,
      Zoom::Scale(scale) => Some(scale),
    };
    crate::app_state::set_pdf_place(&self.path, PdfPlace { page, offset, scale }, cx);
  }

  /// Restore only after layout. Re-clamp on resize as well as after a thumb drag.
  fn follow_scrollbar(&mut self, cx: &mut Context<Self>) {
    let mut requested = self.scroll.requested();
    if self.restore.is_some() {
      let Some((layout, _)) = self.layout() else {
        return;
      };
      if let Some(place) = self.restore.take()
        && let Some(page) = layout.pages.get(place.page).or_else(|| layout.pages.last())
      {
        requested.y = if place.offset.is_finite() && place.offset > 0. {
          page.origin.y + page.size.height * place.offset.min(1.)
        } else {
          page.origin.y - px(PAGE_GAP)
        };
      }
    } else if requested == self.position
      && self.viewport.get() == Some(self.scroll.viewport_bounds())
      && self.scroll.0.inset.get() == self.find_inset()
    {
      return;
    }
    self.set_scroll(requested, cx);
  }

  fn scroll_vertical(&mut self, y: Pixels, cx: &mut Context<Self>) {
    self.set_scroll(Point { y, ..self.position }, cx);
  }

  /// Scroll so `page` sits at the top of the window.
  pub fn scroll_to_page(&mut self, page: usize, cx: &mut Context<Self>) {
    let Some((layout, _)) = self.layout() else {
      return;
    };
    let Some(bounds) = layout.pages.get(page) else {
      return;
    };
    self.scroll_vertical(bounds.origin.y - px(PAGE_GAP), cx);
  }

  /// Read every text run in the background, so search and selection have
  /// something to work with.
  fn start_indexing(&mut self, window: &Window, cx: &Context<Self>) {
    let Some(page_count) = self.page_count() else {
      return;
    };
    self.text = Text::Indexing;
    let path = self.path.clone();
    let bytes = Arc::clone(&self.bytes);
    let password = self.password.clone();
    let generation = self.generation;
    self.text_task = Some(cx.spawn_in(window, async move |view, cx| {
      let read = cx
        .background_spawn(async move { pdf_text::text_layer(&path, &bytes, password.as_deref(), page_count) })
        .await;
      let _ = view.update_in(cx, |view, window, cx| {
        if view.generation != generation {
          return;
        }
        match read {
          Ok(layer) => view.text = Text::Ready(Arc::new(layer)),
          Err(error) => view.text = Text::Failed(error.to_string()),
        }
        if let Some(find) = &view.find {
          let query = find.read(cx).query(cx);
          if view.reload_query.take().as_ref() == Some(&query) {
            view.search(query, Search::Reload, window, cx);
          } else {
            view.run_search(query, window, cx);
          }
        }
        cx.notify();
      });
    }));
  }

  /// The text layer, once it is read.
  const fn layer(&self) -> Option<&Arc<TextLayer>> {
    match &self.text {
      Text::Ready(layer) => Some(layer),
      _ => None,
    }
  }

  /// Whether the text layer is still being read.
  pub const fn is_indexing(&self) -> bool {
    matches!(self.text, Text::Indexing)
  }

  /// Why the text layer could not be read, when it could not.
  pub const fn text_failure(&self) -> Option<&str> {
    match &self.text {
      Text::Failed(reason) => Some(reason.as_str()),
      _ => None,
    }
  }

  /// Every match of the current query.
  #[cfg(test)]
  pub(crate) fn matches(&self) -> &[Match] {
    self.matches.as_ref()
  }

  /// Which match the reader is on.
  #[cfg(test)]
  pub(crate) const fn current_match(&self) -> Option<usize> {
    self.current_match
  }

  /// The selected text, when a selection exists.
  pub fn selected_text(&self) -> Option<String> {
    let (layer, (start, end)) = self.layer().zip(self.selection)?;
    Some(pdf_text::text_between(layer, start, end))
  }

  /// The boxes of every match, keyed by page, in displayed points.
  fn match_rects(&self, visible: Range<usize>) -> Overlays {
    let skip = self.current_match;
    let start = self.matches.partition_point(|hit| hit.start.page < visible.start);
    let end = self.matches.partition_point(|hit| hit.start.page < visible.end);
    self.overlay_rects(
      self
        .matches
        .get(start..end)
        .unwrap_or_default()
        .iter()
        .enumerate()
        .filter(|(index, _)| Some(index.saturating_add(start)) != skip)
        .map(|(_, hit)| (hit.start, hit.end)),
      visible,
    )
  }

  /// The boxes of the match the reader is on.
  fn current_match_rects(&self, visible: Range<usize>) -> Overlays {
    self.overlay_rects(
      self
        .current_match
        .and_then(|index| self.matches.get(index))
        .map(|hit| (hit.start, hit.end))
        .into_iter(),
      visible,
    )
  }

  /// The boxes of the selection.
  fn selection_rects(&self, visible: Range<usize>) -> Overlays {
    self.overlay_rects(self.selection.into_iter(), visible)
  }

  /// Cached overlay boxes for the pages currently in view.
  fn overlays_for(&mut self, visible: Range<usize>) -> Rc<OverlayCache> {
    let reuse = self.overlay_cache.as_ref().is_some_and(|cache| {
      Arc::ptr_eq(&cache.matches, &self.matches)
        && cache.current == self.current_match
        && cache.selection == self.selection
        && cache.visible == visible
    });
    if reuse && let Some(cache) = &self.overlay_cache {
      return Rc::clone(cache);
    }
    let match_overlays = self.match_rects(visible.clone());
    let current_overlays = self.current_match_rects(visible.clone());
    let selection_overlays = self.selection_rects(visible.clone());
    let overlays = Rc::new(OverlayCache {
      matches: Arc::clone(&self.matches),
      current: self.current_match,
      selection: self.selection,
      visible,
      match_overlays,
      current_overlays,
      selection_overlays,
    });
    self.overlay_cache = Some(Rc::clone(&overlays));
    overlays
  }

  /// Map item-frame ranges into displayed boxes per visible page.
  fn overlay_rects(&self, ranges: impl Iterator<Item = (TextPos, TextPos)>, visible: Range<usize>) -> Overlays {
    let mut overlays: Overlays = HashMap::new();
    let Some((layer, document)) = self.layer().zip(self.document()) else {
      return overlays;
    };
    for (start, end) in ranges {
      if end.page < visible.start || start.page >= visible.end {
        continue;
      }
      for (page, rect) in pdf_text::rects_between(layer, start, end) {
        if !visible.contains(&page) {
          continue;
        }
        let Some(geometry) = document.pages().get(page) else {
          continue;
        };
        overlays.entry(page).or_default().push(geometry.to_display(rect));
      }
    }
    overlays
  }

  /// Whether a conversion is running.
  pub const fn is_converting(&self) -> bool {
    self.convert.is_some() || self.markdown_request.is_some()
  }

  /// The short message the status bar shows after a conversion.
  pub fn notice(&self) -> Option<&str> {
    self.notice.as_deref()
  }

  /// Whether the window is showing the generated Markdown.
  pub const fn shows_markdown(&self) -> bool {
    matches!(self.view, View::Markdown)
  }

  /// The generated Markdown document, once it exists.
  pub(crate) const fn markdown(&self) -> Option<&Entity<DocumentView>> {
    self.markdown.as_ref()
  }

  /// The name the title bar shows: the PDF, or the Markdown when that view is up.
  fn window_title(&self, cx: &App) -> String {
    self
      .markdown
      .as_ref()
      .filter(|_| self.shows_markdown())
      .map_or_else(|| self.title(), |document| document.read(cx).title())
  }

  /// The Markdown button's icon, tooltip, and shortcut for the state it is in:
  /// the pen generates, the open book edits, the eye returns to the preview.
  fn markdown_button(&self, cx: &App) -> (Icon, &'static str, Option<&'static str>) {
    if self.is_converting() {
      return (
        Icon::empty().path("icons/notebook-pen.svg"),
        "Generating… (click to cancel)",
        None,
      );
    }
    let Some(document) = self.markdown.as_ref() else {
      return (
        Icon::empty().path("icons/notebook-pen.svg"),
        "Convert to Markdown",
        Some("secondary-shift-m"),
      );
    };
    // Like the Markdown window's own toggle: the icon is where a click goes.
    if self.shows_markdown() && document.read(cx).is_editing() {
      (
        Icon::new(gpui_kit::component::IconName::Eye),
        "Preview",
        Some("secondary-shift-e"),
      )
    } else if self.shows_markdown() {
      (Icon::empty().path("icons/pencil.svg"), "Edit", Some("secondary-shift-e"))
    } else {
      (
        Icon::empty().path("icons/book-open-text.svg"),
        "Show the Markdown",
        Some("secondary-shift-m"),
      )
    }
  }

  /// Show the pages again.
  pub(crate) fn show_pdf(&mut self, _: &PdfPages, window: &mut Window, cx: &mut Context<Self>) {
    self.clear_notice(cx);
    if self.shows_markdown() {
      self.view = View::Pdf;
      crate::window::report_document(Some(&self.path), false, window, cx);
    }
    window.focus(&self.focus, cx);
    cx.notify();
  }

  /// The Markdown button: generate the document, then move between its preview
  /// and its editor.
  fn show_markdown(&mut self, _: &ConvertToMarkdown, window: &mut Window, cx: &mut Context<Self>) {
    if self.markdown_request.take().is_some() {
      cx.notify();
      return;
    }
    if let Some(job) = self.convert.take() {
      job.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
      cx.notify();
      return;
    }
    let Some(markdown) = self.markdown.clone() else {
      self.request_markdown(window, cx);
      return;
    };
    if self.view == View::Markdown {
      markdown.update(cx, |document, cx| document.toggle_mode(&ToggleMode, window, cx));
    } else {
      self.focus_markdown(&markdown, window, cx);
    }
  }

  pub(crate) fn focus_markdown(
    &mut self,
    markdown: &Entity<DocumentView>,
    window: &mut Window,
    cx: &mut Context<Self>,
  ) {
    if self.find.is_some() {
      self.close_find(window, cx);
    }
    let switching = !self.shows_markdown();
    self.view = View::Markdown;
    markdown.update(cx, |document, cx| {
      if switching {
        crate::window::report_document(Some(document.path()), document.is_dirty(), window, cx);
      }
      document.focus_surface(window, cx);
    });
    cx.notify();
  }

  fn request_markdown(&mut self, window: &Window, cx: &mut Context<Self>) {
    if self.document().is_none() {
      return;
    }
    self.notice = None;
    let path = self.path.with_extension("md");
    let task = cx.spawn_in(window, async move |view, cx| {
      let choice = markdown_choice(path, cx).await;
      let loaded = if let MarkdownChoice::Open(path) = &choice
        && !cx
          .update(|_, cx| crate::window::focus_open_document(path, None, cx))
          .unwrap_or(false)
      {
        let path = path.clone();
        Some(cx.background_spawn(async move { load_text(&path) }).await)
      } else {
        None
      };
      let _ = view.update_in(cx, |view, window, cx| {
        view.markdown_request = None;
        match choice {
          MarkdownChoice::Open(path) => {
            // An editor may also have opened while the file was being read.
            if let Some(loaded) = loaded
              && !crate::window::focus_open_document(&path, None, cx)
            {
              match loaded {
                Ok(loaded) => {
                  view.open_markdown(path, loaded, window, cx);
                },
                Err(error) => view.notice = Some(format!("Could not open {}: {error}", path.display())),
              }
            }
          },
          MarkdownChoice::Convert => match view.load {
            Load::Ready(_) => view.generate_markdown(window, cx),
            Load::Opening | Load::Locked { .. } => view.markdown_request = Some(MarkdownRequest::ConvertAfterOpen),
            Load::Failed(_) => {},
          },
          MarkdownChoice::Cancel => {},
        }
        cx.notify();
      });
    });
    self.markdown_request = Some(MarkdownRequest::Choosing { _task: task });
    cx.notify();
  }

  /// Generate the Markdown, write it beside the PDF, and show it.
  fn generate_markdown(&mut self, window: &Window, cx: &mut Context<Self>) {
    let Some(document) = self.document().map(Arc::clone) else {
      return;
    };
    let stem = self
      .path
      .file_stem()
      .map_or_else(|| "Untitled".to_owned(), |stem| stem.to_string_lossy().into_owned());
    let folder = self
      .path
      .parent()
      .map_or_else(|| PathBuf::from("."), std::path::Path::to_path_buf);
    let path = self.path.clone();
    let bytes = Arc::clone(&self.bytes);
    let password = self.password.clone();
    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let generation = self.generation;
    let (sender, receiver) = async_channel::unbounded::<(u32, u32)>();
    let flag = Arc::clone(&cancelled);
    let task = cx.spawn_in(window, async move |view, cx| {
      let progress_task = report_progress(view.clone(), receiver, cx);
      let generated = cx
        .background_spawn(async move {
          let request = ConvertRequest {
            document: &document,
            path: &path,
            bytes: &bytes,
            password: password.as_deref(),
            stem: &stem,
          };
          let outcome = convert_to_markdown(
            &request,
            &mut |done, total| {
              let _ = sender.try_send((done, total));
            },
            &flag,
          )?;
          match outcome {
            ConvertOutcome::NoText => Ok(None),
            ConvertOutcome::Converted(conversion) => write_markdown(&folder, &stem, &conversion).map(Some),
          }
        })
        .await;
      drop(progress_task);
      let _ = view.update_in(cx, |view, window, cx| {
        view.convert = None;
        if view.generation != generation {
          return;
        }
        match generated {
          Ok(Some(written)) => view.adopt_markdown(written, window, cx),
          Ok(None) => view.notice = Some("This PDF has no text to convert.".to_owned()),
          Err(error) => {
            let reason = error.to_string();
            if reason != "Conversion cancelled" {
              view.notice = Some(format!("{} could not be converted: {reason}", view.title()));
            }
          },
        }
        cx.notify();
      });
    });
    self.convert = Some(ConvertJob { task, cancelled, progress: None });
    self.notice = None;
    cx.notify();
  }

  /// Open the file the generation wrote and show it.
  fn adopt_markdown(&mut self, written: Written, window: &mut Window, cx: &mut Context<Self>) {
    let name = written.path.file_name().unwrap_or_default().to_string_lossy();
    let location = if written.in_temp_folder {
      " in the temporary folder. Could not save beside the PDF."
    } else {
      ""
    };
    let notice = match written.skipped_pages {
      0 => format!("Saved {name}{location}"),
      1 => format!("Saved {name}{location} · 1 page skipped (no text)"),
      count => format!("Saved {name}{location} · {count} pages skipped (no text)"),
    };
    let reveal = written.in_temp_folder.then(|| written.path.clone());
    let document = self.open_markdown(written.path, written.loaded, window, cx);
    document.update(cx, |document, cx| {
      if reveal.is_some() || written.skipped_pages > 0 {
        document.show_notice(notice.into(), reveal, cx);
      } else {
        document.show_confirmation(notice.into(), cx);
      }
    });
  }

  /// Both a new conversion and a previous one become an ordinary editable document.
  fn open_markdown(
    &mut self,
    path: PathBuf,
    loaded: Loaded,
    window: &mut Window,
    cx: &mut Context<Self>,
  ) -> Entity<DocumentView> {
    if self.find.is_some() {
      self.close_find(window, cx);
    }
    let mut last_path = path.clone();
    let document = cx.new(|cx| DocumentView::open_embedded(path, loaded, window, cx));
    crate::window::report_document(Some(&last_path), false, window, cx);
    self.markdown_subscription = Some(cx.observe_in(&document, window, move |view, document, window, cx| {
      let document = document.read(cx);
      let path_changed = document.path() != last_path;
      if path_changed || document.is_dirty() != view.markdown_dirty {
        if path_changed {
          document.path().clone_into(&mut last_path);
        }
        view.markdown_dirty = document.is_dirty();
        if view.shows_markdown() {
          crate::window::report_document(Some(&last_path), view.markdown_dirty, window, cx);
        }
      }
      cx.notify();
    }));
    self.markdown = Some(document.clone());
    self.view = View::Markdown;
    cx.notify();
    document
  }

  fn clear_notice(&mut self, cx: &mut Context<Self>) {
    if self.notice.take().is_some() {
      cx.notify();
    }
  }

  fn open_find(&mut self, _: &Find, window: &mut Window, cx: &mut Context<Self>) {
    self.clear_notice(cx);
    if let Some(find) = &self.find {
      find.update(cx, |find, cx| find.focus(window, cx));
      return;
    }
    let bar = cx.new(|cx| FindBar::new(window, cx));
    self.find_subscription =
      Some(
        cx.subscribe_in(&bar, window, move |view, _, event: &FindBarEvent, window, cx| match event {
          FindBarEvent::QueryChanged(query) => view.search(query.clone(), Search::Typing, window, cx),
          FindBarEvent::Pick(index) => view.set_current_match(Some(*index), cx),
          FindBarEvent::Close => view.close_find(window, cx),
          // Case and replace are the editor's; a PDF bar never shows them.
          FindBarEvent::CaseToggled
          | FindBarEvent::ReplaceToggled
          | FindBarEvent::Replace(_)
          | FindBarEvent::ReplaceAll(_) => {},
        }),
      );
    self.find = Some(bar);
    self.run_search(String::new(), window, cx);
    cx.notify();
  }

  fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    self.find = None;
    self.find_subscription = None;
    self.search_origin = None;
    self.matches = Arc::from([]);
    self.current_match = None;
    self.reload_query = None;
    if self.position.y < px(0.) {
      self.scroll_vertical(px(0.), cx);
    }
    self.search_task = None;
    self.overlay_cache = None;
    window.focus(&self.focus, cx);
    cx.notify();
  }

  /// Search the text layer for `query`, off the UI thread.
  fn run_search(&mut self, query: String, window: &Window, cx: &mut Context<Self>) {
    self.search(query, Search::Ready, window, cx);
  }

  fn search(&mut self, query: String, mode: Search, window: &Window, cx: &mut Context<Self>) {
    self.search_task = None;
    if query.trim().is_empty() || mode == Search::Reload {
      self.search_origin = None;
    }
    self.matches = Arc::from([]);
    self.current_match = None;
    self.overlay_cache = None;
    let (notice, layer) = match &self.text {
      _ if self.is_locked() => (Some("Unlock the PDF to search"), None),
      _ if self.failure().is_some() => (Some("Could not open the PDF"), None),
      Text::Pending | Text::Indexing => (Some("Indexing..."), None),
      Text::Failed(_) => (Some("Could not read PDF text"), None),
      Text::Ready(layer) if layer.is_empty() => (Some("This PDF has no text"), None),
      Text::Ready(_) if query.trim().is_empty() => (None, None),
      Text::Ready(layer) => (Some("Searching..."), Some(Arc::clone(layer))),
    };
    if let Some(find) = &self.find {
      find.update(cx, |find, cx| {
        find.set_results(Arc::clone(&self.matches), None, cx);
        find.set_notice(notice.map(Into::into), cx);
      });
    }
    cx.notify();
    let Some(layer) = layer else {
      return;
    };
    let page = self.search_origin.or_else(|| self.current_page()).unwrap_or_default();
    let generation = self.generation;
    self.search_task = Some(cx.spawn_in(window, async move |view, cx| {
      if mode == Search::Typing {
        cx.background_executor()
          .timer(std::time::Duration::from_millis(crate::find_bar::DEBOUNCE_MS))
          .await;
      }
      let hits = cx.background_spawn(async move { pdf_text::search(&layer, &query) }).await;
      let _ = view.update(cx, |view, cx| {
        if view.generation != generation {
          return;
        }
        let after = hits.partition_point(|hit| hit.start.page < page);
        let first = (!hits.is_empty()).then_some(if after < hits.len() { after } else { 0 });
        view.matches = Arc::from(hits);
        view.overlay_cache = None;
        view.update_match(first, mode != Search::Reload, cx);
      });
    }));
  }

  /// Make `index` the current match, scroll it into view, and tell the bar.
  fn set_current_match(&mut self, index: Option<usize>, cx: &mut Context<Self>) {
    self.update_match(index, true, cx);
  }

  fn update_match(&mut self, index: Option<usize>, reveal: bool, cx: &mut Context<Self>) {
    self.current_match = index.filter(|index| *index < self.matches.len());
    if reveal
      && let Some(start) = self
        .current_match
        .and_then(|index| self.matches.get(index))
        .map(|hit| hit.start)
    {
      self.scroll_into_view(start, cx);
      self.search_origin = Some(start.page);
    }
    if let Some(find) = self.find.clone() {
      let matches = Arc::clone(&self.matches);
      let current = self.current_match;
      find.update(cx, |find, cx| find.set_results(matches, current, cx));
    }
    cx.notify();
  }

  /// Step forward or back through the matches, wrapping at both ends.
  fn step_match(&mut self, delta: isize, cx: &mut Context<Self>) {
    if self.matches.is_empty() {
      return;
    }
    let total = self.matches.len();
    let current = self.current_match.unwrap_or(0);
    let next = if delta >= 0 {
      current.saturating_add(1) % total
    } else if current == 0 {
      total.saturating_sub(1)
    } else {
      current.saturating_sub(1)
    };
    self.set_current_match(Some(next), cx);
  }

  fn next_match(&mut self, _: &NextMatch, window: &mut Window, cx: &mut Context<Self>) {
    if self.matches.is_empty() {
      self.open_find(&Find, window, cx);
      return;
    }
    self.step_match(1, cx);
  }

  fn previous_match(&mut self, _: &PreviousMatch, window: &mut Window, cx: &mut Context<Self>) {
    if self.matches.is_empty() {
      self.open_find(&Find, window, cx);
      return;
    }
    self.step_match(-1, cx);
  }

  /// Scroll so the character at `position` sits a third of the way down the
  /// window, clear of the find bar.
  fn scroll_into_view(&mut self, position: TextPos, cx: &mut Context<Self>) {
    let Some((layout, viewport)) = self.layout() else {
      return;
    };
    let Some(document) = self.document() else {
      return;
    };
    let Some(rect) = self.layer().and_then(|layer| pdf_text::char_rect(layer, position)) else {
      return;
    };
    let Some(geometry) = document.pages().get(position.page).copied() else {
      return;
    };
    let Some(bounds) = layout.pages.get(position.page) else {
      return;
    };
    let shown = geometry.to_display(rect);
    let top = bounds.origin.y + px(shown.y * self.scale());
    let top_margin = self.find_inset().max(viewport.size.height / 3.);
    let left = bounds.origin.x + px(shown.x * self.scale());
    let right = left + px(shown.width * self.scale());
    let x = if left < self.position.x || right > self.position.x + viewport.size.width {
      left - viewport.size.width / 3.
    } else {
      self.position.x
    };
    self.set_scroll(Point { x, y: top - top_margin }, cx);
  }

  fn select_all(&mut self, _: &SelectAll, _window: &mut Window, cx: &mut Context<Self>) {
    self.clear_notice(cx);
    let Some(range) = self.layer().and_then(|layer| pdf_text::document_range(layer)) else {
      return;
    };
    self.selection = Some(range);
    cx.notify();
  }

  fn copy(&mut self, _: &Copy, _window: &mut Window, cx: &mut Context<Self>) {
    self.clear_notice(cx);
    let Some(text) = self.selected_text().filter(|text| !text.is_empty()) else {
      return;
    };
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text));
  }

  /// The text layer, for tests.
  #[cfg(test)]
  pub(crate) fn text_layer(&self) -> Option<Arc<TextLayer>> {
    self.layer().map(Arc::clone)
  }

  /// Select the word under a point in the item frame of `page`.
  #[cfg(test)]
  pub(crate) fn select_word_at(&mut self, page: usize, x: f32, y: f32, cx: &mut Context<Self>) {
    let Some(layer) = self.layer().map(Arc::clone) else {
      return;
    };
    let Some(position) = pdf_text::position_at(&layer, page, x, y) else {
      return;
    };
    let (start, end) = pdf_text::word_at(&layer, position);
    self.selection = Some((start, end));
    cx.notify();
  }

  /// Whether a point belongs to the scrollbar's gutter rather than the pages,
  /// so a drag on the thumb never starts a text selection.
  fn in_scrollbar(&self, point: Point<Pixels>) -> bool {
    self.viewport.get().is_some_and(|viewport| {
      let content = self.scroll.content_size();
      (content.width > viewport.size.width && point.y >= viewport.bottom() - Scrollbar::width())
        || (content.height > viewport.size.height && point.x >= viewport.right() - Scrollbar::width())
    })
  }

  fn page_point(&self, point: Point<Pixels>) -> Option<(usize, f32, f32)> {
    let (layout, viewport) = self.layout()?;
    let document = self.document()?;
    let scale = self.scale();
    let x = point.x - viewport.origin.x + self.position.x;
    let y = point.y - viewport.origin.y + self.position.y;
    let page = layout.page_at(y);
    let bounds = layout.pages.get(page)?;
    let geometry = document.pages().get(page).copied()?;
    let display_x = f32::from(x - bounds.origin.x) / scale;
    let display_y = f32::from(y - bounds.origin.y) / scale;
    let (item_x, item_y) = geometry.to_page(display_x, display_y);
    Some((page, item_x, item_y))
  }

  fn position_at_point(&self, point: Point<Pixels>) -> Option<TextPos> {
    let (page, x, y) = self.page_point(point)?;
    pdf_text::position_at(self.layer()?, page, x, y)
  }

  fn over_text_at(&self, point: Point<Pixels>) -> bool {
    let Some((page, x, y)) = self.page_point(point) else {
      return false;
    };
    self.layer().and_then(|layer| layer.pages.get(page)).is_some_and(|page| {
      page.lines.iter().flat_map(|line| &line.runs).any(|run| {
        let rect = run.rect;
        x >= rect.x && x <= rect.x + rect.width && y >= rect.y && y <= rect.y + rect.height
      })
    })
  }

  fn on_mouse_down(&mut self, event: &gpui_kit::MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
    if self.in_scrollbar(event.position) {
      return;
    }
    window.focus(&self.focus, cx);
    let Some(position) = self.position_at_point(event.position) else {
      self.selection = None;
      self.pointer = Pointer::Paper;
      cx.notify();
      return;
    };
    if event.click_count >= 2 {
      let Some(layer) = self.layer().map(Arc::clone) else {
        return;
      };
      let (start, end) = pdf_text::word_at(&layer, position);
      self.selection = Some((start, end));
      self.pointer = Pointer::Text;
      cx.notify();
      return;
    }
    // Mouse move events stop at the surface edge. Sample the window position
    // while held so scrolling continues even if the pointer stops moving.
    let scroll = cx.spawn_in(window, async move |view, cx| {
      loop {
        cx.background_executor().timer(std::time::Duration::from_millis(16)).await;
        if view
          .update_in(cx, |view, window, cx| view.scroll_drag(window.mouse_position(), cx))
          .is_err()
        {
          break;
        }
      }
    });
    let anchor = if event.modifiers.shift
      && let Some((anchor, _)) = self.selection
    {
      self.selection = Some(pdf_text::ordered(anchor, position));
      anchor
    } else {
      self.selection = None;
      position
    };
    self.pointer = Pointer::Selecting { anchor, _scroll: scroll };
    cx.notify();
  }

  fn scroll_drag(&mut self, point: Point<Pixels>, cx: &mut Context<Self>) {
    let Some(viewport) = self.viewport.get() else {
      return;
    };
    let edge_step = |pos: Pixels, min: Pixels, max: Pixels| {
      let edge = px(16.);
      let speed = px(32.);
      ((pos - max + edge).max(px(0.)) - (min + edge - pos).max(px(0.))).clamp(-speed, speed)
    };
    let delta = Point {
      x: edge_step(point.x, viewport.left(), viewport.right()),
      y: edge_step(point.y, viewport.top(), viewport.bottom()),
    };
    if delta != Point::default() {
      self.set_scroll(self.position + delta, cx);
      self.extend_selection(
        Point {
          x: point.x.clamp(viewport.left(), viewport.right()),
          y: point.y.clamp(viewport.top(), viewport.bottom()),
        },
        cx,
      );
    }
  }

  fn extend_selection(&mut self, point: Point<Pixels>, cx: &mut Context<Self>) {
    if let Pointer::Selecting { anchor, .. } = self.pointer
      && let Some(position) = self.position_at_point(point)
    {
      let range = pdf_text::ordered(anchor, position);
      if self.selection != Some(range) {
        self.selection = Some(range);
        cx.notify();
      }
    }
  }

  fn on_mouse_move(&mut self, event: &gpui_kit::MouseMoveEvent, _window: &mut Window, cx: &mut Context<Self>) {
    if event.dragging() {
      self.extend_selection(event.position, cx);
      return;
    }
    self.update_pointer(event.position, cx);
  }

  fn update_pointer(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
    let over_text = !self.in_scrollbar(position) && self.over_text_at(position);
    if over_text != matches!(self.pointer, Pointer::Text) || matches!(self.pointer, Pointer::Selecting { .. }) {
      self.pointer = if over_text {
        Pointer::Text
      } else {
        Pointer::Paper
      };
      cx.notify();
    }
  }

  fn on_mouse_up(&mut self, event: &gpui_kit::MouseUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
    if matches!(self.pointer, Pointer::Selecting { .. }) {
      self.update_pointer(event.position, cx);
    }
  }

  /// Change the scale, keeping the document point under `anchor` (or the
  /// middle of the window) where it is.
  fn rescale(&mut self, zoom: Zoom, anchor: Option<Point<Pixels>>, cx: &mut Context<Self>) {
    self.clear_notice(cx);
    let zoom = match zoom {
      Zoom::FitWidth => Zoom::FitWidth,
      Zoom::Scale(scale) => Zoom::Scale(scale.clamp(MIN_SCALE, MAX_SCALE)),
    };
    if zoom == self.zoom {
      return;
    }
    let previous = self.scale();
    let before = self.layout();
    self.zoom = zoom;
    if let Some((before, viewport)) = before
      && let Some((after, _)) = self.layout()
    {
      // Only the page scales. The gutters, gaps and viewport origin don't.
      let offset = anchor.unwrap_or_else(|| viewport.center()) - viewport.origin;
      let point = self.position + offset;
      let page = before.page_at(point.y);
      if let Some((old, new)) = before.pages.get(page).zip(after.pages.get(page)) {
        let ratio = self.scale() / previous;
        let relative = point - old.origin;
        let target = new.origin
          + Point {
            x: relative.x * ratio,
            y: relative.y * ratio,
          }
          - offset;
        let old_y = self.position.y;
        self.set_scroll(target, cx);
        if self.position.y == old_y {
          self.remember_place(&after, cx);
        }
      }
    } else {
      // Zoom can arrive before parsing or the first layout. Keep any page
      // waiting to be restored, and remember the user's scale immediately.
      let scale = match zoom {
        Zoom::FitWidth => None,
        Zoom::Scale(scale) => Some(scale),
      };
      let place = self.restore.unwrap_or(PdfPlace { page: 0, offset: 0., scale });
      crate::app_state::set_pdf_place(&self.path, PdfPlace { scale, ..place }, cx);
    }
    cx.notify();
  }

  /// Set an explicit scale, keeping the document point under `anchor` in place.
  fn set_scale(&mut self, scale: f32, anchor: Option<Point<Pixels>>, cx: &mut Context<Self>) {
    self.rescale(Zoom::Scale(scale), anchor, cx);
  }

  fn zoom_step(&mut self, factor: f32, anchor: Option<Point<Pixels>>, cx: &mut Context<Self>) {
    self.set_scale(crate::zoom::step(self.scale(), factor), anchor, cx);
  }

  fn zoom_in(&mut self, _: &ZoomIn, _window: &mut Window, cx: &mut Context<Self>) {
    self.zoom_step(ZOOM_STEP, None, cx);
  }

  fn zoom_out(&mut self, _: &ZoomOut, _window: &mut Window, cx: &mut Context<Self>) {
    self.zoom_step(1. / ZOOM_STEP, None, cx);
  }

  fn zoom_to_fit(&mut self, _: &ZoomToFit, _window: &mut Window, cx: &mut Context<Self>) {
    self.rescale(Zoom::FitWidth, None, cx);
  }

  fn actual_size(&mut self, _: &ActualSize, _window: &mut Window, cx: &mut Context<Self>) {
    self.set_scale(1.0, None, cx);
  }

  fn scroll_screen(&mut self, direction: f32, cx: &mut Context<Self>) {
    if let Some(viewport) = self.viewport.get() {
      let screen = (viewport.size.height - px(PAGE_OVERLAP)).max(px(SCROLL_LINE));
      self.scroll_vertical(self.position.y + screen * direction, cx);
    }
  }

  fn scroll_line(&mut self, x: f32, y: f32, cx: &mut Context<Self>) {
    self.set_scroll(
      self.position
        + Point {
          x: px(SCROLL_LINE * x),
          y: px(SCROLL_LINE * y),
        },
      cx,
    );
  }

  fn on_scroll(&mut self, event: &ScrollEvent, _window: &mut Window, cx: &mut Context<Self>) {
    let delta = match event.delta {
      ScrollDelta::Pixels(point) => point,
      ScrollDelta::Lines(point) => Point {
        x: px(point.x * 20.),
        y: px(point.y * 20.),
      },
    };
    if event.modifiers.secondary(cx) {
      let step = 1. + f32::from(delta.y) / 200.;
      self.zoom_step(step.clamp(0.5, 2.0), Some(event.position), cx);
      return;
    }
    // Some platforms already turn Shift+wheel into an x delta.
    let delta = if event.modifiers.shift && delta.x == px(0.) {
      Point { x: delta.y, y: px(0.) }
    } else {
      delta
    };
    self.set_scroll(self.position - delta, cx);
  }

  fn on_pinch(&mut self, event: &PinchEvent, _window: &mut Window, cx: &mut Context<Self>) {
    self.set_scale(self.scale() * (1. + event.delta), Some(event.position), cx);
  }

  /// Render the visible pages, and one page before and after them.
  fn schedule_renders(&mut self, window: &Window, cx: &Context<Self>) {
    let Some(document) = self.document().map(Arc::clone) else {
      return;
    };
    let Some((layout, viewport)) = self.layout() else {
      return;
    };
    let visible = visible_pages(&layout, self.position.y, viewport.size.height);
    let first = visible.start.saturating_sub(PREFETCH);
    let last = visible.end.saturating_add(PREFETCH).min(document.page_count());
    let device_scale = window.scale_factor();
    let scale = self.scale() * device_scale;
    let key = scale_key(scale);
    if self.render_scale_key != Some(key) {
      self.cache.retain_scales(key, self.render_scale_key);
      self.render_tasks.retain(|(_, task_key), _| *task_key == key);
      self.render_scale_key = Some(key);
    }
    let generation = self.generation;
    // Visible pages are queued before the prefetch ones, so they land first.
    let order = visible.clone().chain((first..last).filter(|page| !visible.contains(page)));
    for page in order {
      if self.cache.has(page, key) || self.render_tasks.contains_key(&(page, key)) {
        continue;
      }
      if self.render_tasks.len() >= MAX_RENDER_JOBS {
        break;
      }
      let document = Arc::clone(&document);
      let handle = self.window_handle;
      let task = cx.spawn(async move |view, cx| {
        let rendered = cx.background_spawn(async move { render_page(&document, page, scale) }).await;
        let applied = view.update(cx, |view, _| {
          view.render_tasks.remove(&(page, key));
          if view.generation != generation || view.render_scale_key != Some(key) {
            return false;
          }
          match rendered {
            Ok(bitmap) => {
              let bytes = bitmap.rgba.len();
              if let Some(image) = to_render_image(bitmap) {
                view.cache.insert(page, key, image, bytes);
                true
              } else {
                tracing::warn!(page, "a rendered page could not be packed for painting");
                false
              }
            },
            Err(error) => {
              tracing::warn!(%error, page, "rendering a page failed");
              false
            },
          }
        });
        // A background result does not schedule a frame by itself.
        if applied.unwrap_or(false)
          && let Err(error) = cx.update_window(handle, |_, window, _| window.refresh())
        {
          tracing::debug!(%error, "the window closed before a page could be painted");
        }
      });
      self.render_tasks.insert((page, key), task);
    }
  }

  fn render_title_row(&self, cx: &Context<Self>) -> impl IntoElement {
    let title = file_name(
      self.window_title(cx),
      self
        .markdown
        .as_ref()
        .filter(|_| self.shows_markdown())
        .is_some_and(|document| document.read(cx).is_dirty()),
      cx,
      cx.listener(|view, _, window, cx| view.open_nearby_picker(&GoToFile, window, cx)),
    );
    let actions = div()
      .flex()
      .items_center()
      .gap_2()
      // Clicks on these belong to the buttons: without this the title bar sees
      // them and macOS zooms the window on the second one.
      .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
      .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
      .when(self.shows_markdown(), |actions| {
        actions.child(toolbar_button(
          "pdf-pages",
          Icon::empty().path("icons/presentation.svg"),
          "PDF Pages",
          Some("secondary-shift-p"),
          cx,
          cx.listener(|view, _, window, cx| view.show_pdf(&PdfPages, window, cx)),
        ))
      })
      .when(self.document().is_some(), |actions| {
        let (icon, tip, shortcut) = self.markdown_button(cx);
        actions.child(toolbar_button(
          "markdown-views",
          icon,
          tip,
          shortcut,
          cx,
          cx.listener(|view, _, window, cx| view.show_markdown(&ConvertToMarkdown, window, cx)),
        ))
      });
    title_bar(cx).child(
      div()
        .flex()
        .items_center()
        .gap_3()
        .w_full()
        .h_full()
        .pr_2()
        .child(title)
        .child(actions),
    )
  }

  fn render_status_bar(&self, cx: &Context<Self>) -> Option<impl IntoElement> {
    if self.shows_markdown() {
      // The Markdown document draws its own status bar.
      return None;
    }
    let theme = cx.theme();
    Some(
      div()
        // Its own row under the pages, so the last line of a page is never
        // covered.
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap_4()
        .h_6()
        .px_3()
        .bg(theme.background)
        .text_xs()
        .text_color(theme.muted_foreground)
        .when_some(self.status_text(), |bar, text| {
          bar.child(
            Button::new("pdf-status-page")
              .ghost()
              .xsmall()
              .tab_stop(true)
              .accessibility_label(format!("Go to Page: {text}"))
              .label(text)
              .on_click(cx.listener(|view, _, window, cx| view.open_go_to_page(&GoToPage, window, cx))),
          )
        })
        .when(matches!(self.load, Load::Opening), |bar| bar.child("Opening…"))
        .when(self.is_indexing(), |bar| bar.child("Indexing…"))
        .when_some(self.convert.as_ref().map(|job| job.progress), |bar, progress| {
          bar.child(match progress {
            None => "Converting…".to_owned(),
            Some((done, total)) => format!("Converting… page {done} of {total}"),
          })
        })
        .when_some(self.notice().map(str::to_owned), gpui_kit::ParentElement::child)
        .when_some(self.text_failure().map(str::to_owned), |bar, reason| {
          bar.child(div().text_color(theme.warning).child(format!("No text layer: {reason}")))
        })
        .when_some(self.failure().map(str::to_owned), |bar, reason| {
          bar.child(div().text_color(theme.danger).child(reason))
        })
        .child(div().flex_1())
        .children(self.zoom_percent().map(|percent| {
          crate::zoom::menu(percent, "Fit Width", &self.focus, cx, |view, cx| view.set_scale(2., None, cx))
        }))
        .child(div().child("PDF")),
    )
  }

  /// What stands in for the pages when there are none to show.
  fn blocking_message(&self) -> Option<String> {
    self
      .failure()
      .map(|reason| format!("{}: {reason}", self.title()))
      .or_else(|| self.is_locked().then(|| format!("{} is password protected", self.title())))
  }

  /// The message that stands in for the pages, with a way back in when the
  /// document is only waiting for its password.
  fn render_blocking(&self, message: String, cx: &Context<Self>) -> AnyElement {
    let theme = cx.theme();
    let locked = self.is_locked() && self.prompt.is_none();
    div()
      .flex_1()
      .flex()
      .flex_col()
      .items_center()
      .justify_center()
      .gap_3()
      .p_8()
      .text_sm()
      .text_color(theme.muted_foreground)
      .child(message)
      .when(locked, |body| {
        body.child(
          Button::new("pdf-enter-password")
            .label("Enter Password…")
            .small()
            .on_click(cx.listener(|view, _, window, cx| view.open_password_prompt(window, cx))),
        )
      })
      .into_any_element()
  }

  fn render_body(&mut self, window: &Window, cx: &Context<Self>) -> AnyElement {
    if let Some(document) = self.markdown.clone().filter(|_| self.shows_markdown()) {
      return div().flex().flex_col().flex_1().min_h_0().child(document).into_any_element();
    }
    if let Some(message) = self.blocking_message() {
      return self.render_blocking(message, cx);
    }
    self.schedule_renders(window, cx);
    let theme = cx.theme();
    // The scrollbar reads the reader's position, and a drag on its thumb writes
    // back into the same cell for the next frame.
    let scroll = self.scroll.clone();
    let laid_out = self.layout();
    if let Some((layout, viewport)) = &laid_out {
      scroll.publish(*viewport, size(layout.total_width, layout.total_height), self.find_inset());
    }
    let visible = laid_out.as_ref().map_or(0..0, |(layout, viewport)| {
      visible_pages(layout, self.position.y, viewport.size.height)
    });
    let links = self.link_regions(visible.clone(), cx);
    let overlays = self.overlays_for(visible);
    let (background, paper, shadow) = (theme.background, gpui_kit::white(), theme.foreground.opacity(0.18));
    let viewport = Rc::clone(&self.viewport);
    let plan = PlanSource {
      document: self.document().cloned(),
      layout: laid_out.map(|(layout, _)| layout),
      scale: self.scale(),
      resolves_fit: matches!(self.zoom, Zoom::FitWidth),
      position: self.position,
      images: self.cache.snapshot(scale_key(self.scale() * window.scale_factor())),
    };
    let overlay_colors = OverlayColors {
      selection: theme.selection,
      match_found: theme.warning.opacity(0.22),
      current_match: theme.warning.opacity(0.55),
    };
    // Until the first page lays out, say what is happening instead of showing
    // an empty surface.
    let opening = matches!(self.load, Load::Opening).then(|| format!("Opening {}…", self.title()));
    let muted = theme.muted_foreground;
    div()
      .id("pdf-surface")
      .role(gpui_kit::Role::PdfRoot)
      .aria_label(format!("PDF pages: {}", self.title()))
      .when(!matches!(self.pointer, Pointer::Paper), gpui_kit::Styled::cursor_text)
      .relative()
      .flex_1()
      .min_h_0()
      .overflow_hidden()
      .on_scroll(cx.listener(Self::on_scroll))
      .on_pinch(cx.listener(Self::on_pinch))
      .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
      .on_mouse_move(cx.listener(Self::on_mouse_move))
      .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
      .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
      .child(
        canvas(
          move |bounds, _window, _cx| {
            let changed = viewport.replace(Some(bounds)) != Some(bounds);
            (plan.paint_plan(bounds), changed)
          },
          move |bounds, (plan, viewport_changed): (Vec<PagePaint>, bool), window, _cx| {
            if viewport_changed {
              window.refresh();
            }
            window.with_content_mask(Some(ContentMask { bounds }), |window| {
              window.paint_quad(gpui_kit::fill(bounds, background));
              for page in plan {
                paint_page(window, &page, paper, shadow, &overlay_colors, &overlays);
              }
            });
          },
        )
        .absolute()
        .inset_0(),
      )
      .children(links)
      .child(
        div()
          .absolute()
          .inset_0()
          .child(Scrollbar::new(&scroll).id("pdf-scrollbar").viewport_from_layout()),
      )
      .when_some(opening, |surface, message| {
        surface.child(
          div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .text_sm()
            .text_color(muted)
            .child(message),
        )
      })
      .into_any_element()
  }

  /// A window close from the platform runs through the same path.
  fn install_close_guard(window: &Window, cx: &Context<Self>) {
    // The platform can retain this callback after closing the window. Don't retain the document with it.
    let entity = cx.entity().downgrade();
    window.on_window_should_close(cx, move |window, cx| {
      entity
        .update(cx, |view, cx| {
          let quitting = cx.try_global::<crate::QuitCommitted>().is_some_and(|quit| quit.0);
          if view.closing && (quitting || view.close_decided) {
            true
          } else {
            view.request_close(window, cx);
            false
          }
        })
        .unwrap_or(true)
    });
  }

  pub(crate) const fn needs_close_decision(&self) -> bool {
    self.markdown_dirty
  }

  /// Closing or quitting from either surface resolves the embedded document first.
  pub(crate) fn request_close_decision(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Task<bool> {
    if let Some(document) = self.markdown.clone() {
      let decision = document.update(cx, |document, cx| document.request_close_decision(window, cx));
      // The quit gate drains root views, not embedded ones. A Save decision
      // starts a write; don't report success before its outcome is known.
      return cx.spawn(async move |view, cx| {
        if !decision.await {
          return false;
        }
        document.update(cx, |document, cx| document.chain_drained(cx)).await;
        let decided = document.read_with(cx, |document, _| document.close_decided() || !document.is_dirty());
        if decided {
          let _ = view.update(cx, |view, _| view.close_decided = true);
        }
        decided
      });
    }
    self.closing = true;
    self.close_decided = true;
    self.render_tasks.clear();
    self.cache.clear();
    let handle = self.window_handle;
    let cleanup = cx.spawn(async move |_, cx| {
      let _ = cx.update_window(handle, |_, window, _| window.remove_window());
    });
    cx.update_default_global::<PendingCleanups, _>(|pending, _| pending.0.push(cleanup));
    Task::ready(true)
  }

  fn request_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    self.request_close_decision(window, cx).detach();
  }

  fn close(&mut self, _: &CloseWindow, window: &mut Window, cx: &mut Context<Self>) {
    self.request_close(window, cx);
  }

  /// Watch the source file so the window follows edits made elsewhere.
  fn start_watch(&mut self, window: &Window, cx: &Context<Self>) {
    let (sender, receiver) = async_channel::bounded::<()>(1);
    #[cfg(test)]
    {
      self.watch_sender = Some(sender);
    }
    #[cfg(not(test))]
    {
      match FileWatch::new(&self.path, move || {
        let _ = sender.try_send(());
      }) {
        Ok(watch) => self.watch = Some(watch),
        Err(error) => {
          tracing::warn!(%error, "file watch unavailable");
          return;
        },
      }
    }
    self.watch_task = Some(cx.spawn_in(window, async move |view, cx| {
      while cx
        .background_spawn({
          let receiver = receiver.clone();
          async move { receiver.recv().await }
        })
        .await
        .is_ok()
      {
        cx.background_executor().timer(std::time::Duration::from_millis(150)).await;
        while receiver.try_recv().is_ok() {}
        if view.update_in(cx, Self::on_disk_change).is_err() {
          break;
        }
      }
    }));
  }

  /// Reload after the file changed underneath the window.
  fn on_disk_change(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    if self.closing {
      return;
    }
    let path = self.path.clone();
    self.reload_task = Some(cx.spawn_in(window, async move |view, cx| {
      let result = cx.background_spawn(async move { load_pdf(&path) }).await;
      let _ = view.update_in(cx, |view, window, cx| {
        match result {
          Ok(loaded) => {
            if view.closing {
              return;
            }
            view.bytes = loaded.bytes;
            view.disk = loaded.disk;
            view.notice = None;
            view.generation = view.generation.saturating_add(1);
            if let Some(job) = view.convert.take() {
              job.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            view.cache.clear();
            view.render_tasks.clear();
            view.render_scale_key = None;
            view.layout_cache.replace(None);
            view.overlay_cache = None;
            view.load = Load::Opening;
            view.text = Text::Pending;
            view.text_task = None;
            view.selection = None;
            view.pointer = Pointer::Paper;
            view.reload_query = view.find.as_ref().map(|find| find.read(cx).query(cx));
            view.search(String::new(), Search::Reload, window, cx);
            view.start_open(window, cx);
          },
          Err(error) => tracing::warn!(%error, "reload after an external change failed"),
        }
        cx.notify();
      });
    }));
  }

  /// Drive the watch pump from a test without a platform watcher.
  #[cfg(test)]
  pub(crate) fn notify_disk_change_for_test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    Self::on_disk_change(self, window, cx);
  }

  // By this point the embedded document has resolved any unsaved edits.

  /// Start closing; returns whether the window was already closing.
  pub const fn begin_quit(&mut self) -> bool {
    let already = self.closing;
    self.closing = true;
    already
  }

  /// Undo `begin_quit` when the gate refuses to quit.
  pub const fn abort_quit(&mut self) {
    self.closing = false;
    self.close_decided = false;
  }

  /// Whether the close decision is already durable.
  pub const fn close_decided(&self) -> bool {
    self.close_decided
  }

  /// The embedded document drains its save in the close decision.
  pub const fn close_after_save() -> bool {
    false
  }

  /// No PDF checkpoint is needed after the embedded document resolves its edits.
  pub fn flush_checkpoint() -> Task<Result<(), String>> {
    Task::ready(Ok(()))
  }

  /// Rendering is discardable, so the window is always quiet enough to close.
  pub fn chain_drained(&mut self) -> Task<()> {
    self.render_tasks.clear();
    Task::ready(())
  }
}

impl Render for PdfView {
  fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
    self.follow_scrollbar(cx);
    let body = self.render_body(window, cx);
    let theme = cx.theme();
    crate::window::window_frame()
      .key_context("PdfView")
      .when(self.notice.is_some(), |frame| {
        frame
          .capture_any_mouse_down(cx.listener(|view, _, _, cx| view.clear_notice(cx)))
          .capture_key_down(cx.listener(|view, _, _, cx| view.clear_notice(cx)))
      })
      .when(!self.shows_markdown(), |pages| {
        pages
          .on_action(cx.listener(Self::zoom_in))
          .on_action(cx.listener(Self::zoom_out))
          .on_action(cx.listener(Self::zoom_to_fit))
          .on_action(cx.listener(Self::actual_size))
          .on_action(cx.listener(Self::open_go_to_page))
          .on_action(cx.listener(Self::open_find))
          .on_action(cx.listener(Self::next_match))
          .on_action(cx.listener(Self::previous_match))
          .on_action(cx.listener(|view, _: &ScrollLeft, _, cx| view.scroll_line(-1., 0., cx)))
          .on_action(cx.listener(|view, _: &ScrollRight, _, cx| view.scroll_line(1., 0., cx)))
          .on_action(cx.listener(|view, _: &ScrollLineUp, _, cx| view.scroll_line(0., -1., cx)))
          .on_action(cx.listener(|view, _: &ScrollLineDown, _, cx| view.scroll_line(0., 1., cx)))
          .on_action(cx.listener(|view, _: &ScrollPageUp, _, cx| view.scroll_screen(-1., cx)))
          .on_action(cx.listener(|view, _: &ScrollPageDown, _, cx| view.scroll_screen(1., cx)))
          .on_action(cx.listener(|view, _: &ScrollToTop, _, cx| view.scroll_vertical(px(0.), cx)))
          .on_action(cx.listener(|view, _: &ScrollToBottom, _, cx| view.scroll_vertical(Pixels::MAX, cx)))
          .on_action(cx.listener(|view, _: &RevealFile, _, cx| cx.reveal_path(&view.path)))
          .on_action(cx.listener(Self::open_headings))
          .on_action(cx.listener(Self::select_all))
          .on_action(cx.listener(Self::copy))
          .on_action(cx.listener(|view, _: &Escape, window, cx| {
            if view.find.is_some() {
              view.close_find(window, cx);
            } else {
              cx.propagate();
            }
          }))
      })
      .on_action(cx.listener(Self::show_markdown))
      .on_action(cx.listener(Self::show_pdf))
      .on_action(cx.listener(Self::open_theme_picker))
      .on_action(cx.listener(Self::open_ui_font_picker))
      .on_action(cx.listener(Self::open_code_font_picker))
      .on_action(cx.listener(Self::open_nearby_picker))
      .on_action(cx.listener(Self::close))
      .on_drop(cx.listener(|_, paths: &ExternalPaths, _, cx| apply_external_paths(paths, cx)))
      .drag_over::<ExternalPaths>(|style, _, _, cx| external_paths_ring(style, cx))
      .relative()
      .flex()
      .flex_col()
      .size_full()
      .bg(theme.background)
      .font_family(theme.font_family.clone())
      .text_color(theme.foreground)
      .child(self.render_title_row(cx))
      .children(crate::settings::warning(cx))
      .child(
        div()
          .track_focus(&self.focus)
          .when(!self.shows_markdown(), |pages| pages.key_context("PdfPages"))
          .relative()
          .flex()
          .flex_col()
          .flex_1()
          .min_h_0()
          .child(body)
          // The reveal inset keeps the current hit below the results.
          .children(
            self
              .find
              .clone()
              .map(|find| div().absolute().top_0().left_0().right_0().child(find)),
          ),
      )
      .children(self.render_status_bar(cx))
      .children(self.prompt.as_ref().map(Prompt::element))
  }
}

/// Rendered pages, evicted least-recently used under a byte budget.
#[derive(Default)]
struct PageCache {
  entries: HashMap<(usize, u32), CachedPage>,
  order: VecDeque<(usize, u32)>,
  bytes: usize,
}

struct CachedPage {
  image: Arc<gpui_kit::RenderImage>,
  bytes: usize,
}

impl PageCache {
  fn has(&self, page: usize, key: u32) -> bool {
    self.entries.contains_key(&(page, key))
  }

  fn touch(&mut self, page: usize, key: u32) {
    let entry = (page, key);
    if let Some(index) = self.order.iter().position(|item| *item == entry) {
      self.order.remove(index);
      self.order.push_back(entry);
    }
  }

  fn insert(&mut self, page: usize, key: u32, image: Arc<gpui_kit::RenderImage>, bytes: usize) {
    if let Some(previous) = self.entries.insert((page, key), CachedPage { image, bytes }) {
      self.bytes = self.bytes.saturating_sub(previous.bytes);
      self.order.retain(|entry| *entry != (page, key));
    }
    self.order.push_back((page, key));
    self.bytes = self.bytes.saturating_add(bytes);
    while self.bytes > MAX_CACHE_BYTES && self.order.len() > 1 {
      let Some(oldest) = self.order.pop_front() else {
        break;
      };
      if let Some(entry) = self.entries.remove(&oldest) {
        self.bytes = self.bytes.saturating_sub(entry.bytes);
      }
    }
  }

  /// Keep only the current scale and the previous one used as a placeholder.
  fn retain_scales(&mut self, current: u32, previous: Option<u32>) {
    self.order.retain(|entry| {
      let keep = entry.1 == current || previous == Some(entry.1);
      if !keep && let Some(cached) = self.entries.remove(entry) {
        self.bytes = self.bytes.saturating_sub(cached.bytes);
      }
      keep
    });
  }

  /// The image for every cached page: the one rendered at `key` when it exists,
  /// otherwise any other scale, which the painter stretches until the right one
  /// arrives.
  fn snapshot(&mut self, key: u32) -> HashMap<usize, Arc<gpui_kit::RenderImage>> {
    let mut best: HashMap<usize, (bool, u32, Arc<gpui_kit::RenderImage>)> = HashMap::new();
    for ((page, entry_key), entry) in &self.entries {
      let exact = *entry_key == key;
      let replace = best.get(page).is_none_or(|(was_exact, _, _)| exact && !was_exact);
      if replace {
        best.insert(*page, (exact, *entry_key, Arc::clone(&entry.image)));
      }
    }
    let out: HashMap<usize, Arc<gpui_kit::RenderImage>> =
      best.iter().map(|(page, (_, _, image))| (*page, Arc::clone(image))).collect();
    for (page, (_, entry_key, _)) in best {
      self.touch(page, entry_key);
    }
    out
  }

  fn clear(&mut self) {
    self.entries.clear();
    self.order.clear();
    self.bytes = 0;
  }
}

/// A scale rounded to a cache key, so float noise cannot miss the cache.
fn scale_key(scale: f32) -> u32 {
  round_to_u32(scale * 1000.)
}

/// Where every page sits, in window pixels relative to the top of the document.
#[derive(Clone)]
pub(crate) struct Layout {
  pub(crate) pages: Rc<[Bounds<Pixels>]>,
  total_width: Pixels,
  pub(crate) total_height: Pixels,
}

impl Layout {
  fn page_at(&self, y: Pixels) -> usize {
    self
      .pages
      .partition_point(|page| page.bottom() <= y)
      .min(self.pages.len().saturating_sub(1))
  }

  fn clamp(&self, requested: Point<Pixels>, viewport: Size<Pixels>, inset: Pixels) -> Point<Pixels> {
    Point {
      x: requested.x.clamp(px(0.), (self.total_width - viewport.width).max(px(0.))),
      y: requested.y.clamp(-inset, (self.total_height - viewport.height).max(px(0.))),
    }
  }
}

/// A stacked layout kept until page count, scale, or viewport width change.
struct CachedLayout {
  page_count: usize,
  scale_key: u32,
  viewport_width: Pixels,
  layout: Layout,
}

/// Page-relative boxes remain valid across zooms on the same visible pages.
struct OverlayCache {
  matches: Arc<[Match]>,
  current: Option<usize>,
  selection: Option<(TextPos, TextPos)>,
  visible: Range<usize>,
  match_overlays: Overlays,
  current_overlays: Overlays,
  selection_overlays: Overlays,
}

/// Stack the pages with a gap above, below, and between, each centered.
pub(crate) fn layout(pages: &[PageGeometry], scale: f32, viewport_width: Pixels) -> Layout {
  let gap = px(PAGE_GAP);
  let mut widest = px(0.);
  let mut sizes = Vec::with_capacity(pages.len());
  for page in pages {
    let (width, height) = page.display_size();
    let drawn = size(px(width * scale), px(height * scale));
    widest = widest.max(drawn.width);
    sizes.push(drawn);
  }
  let content_width = viewport_width.max(widest + gap + gap);
  let mut y = gap;
  let mut bounds = Vec::with_capacity(sizes.len());
  for drawn in sizes {
    bounds.push(Bounds {
      origin: Point { x: (content_width - drawn.width) / 2., y },
      size: drawn,
    });
    y += drawn.height + gap;
  }
  Layout {
    pages: bounds.into(),
    total_width: content_width,
    total_height: y,
  }
}

/// The scale at which the widest page fills the window.
pub(crate) fn fit_width_scale(pages: &[PageGeometry], viewport_width: Pixels) -> f32 {
  let widest = pages.iter().map(|page| page.display_size().0).fold(0.0_f32, f32::max).max(1.0);
  let available = 2.0_f32.mul_add(-PAGE_GAP, f32::from(viewport_width));
  (available / widest).clamp(MIN_SCALE, MAX_SCALE)
}

/// The pages touching the window.
pub(crate) fn visible_pages(layout: &Layout, scroll_y: Pixels, viewport_height: Pixels) -> Range<usize> {
  let top = scroll_y;
  let bottom = scroll_y + viewport_height;
  let mut first = None;
  let mut last = 0;
  for (index, bounds) in layout.pages.iter().enumerate() {
    let page_top = bounds.origin.y;
    let page_bottom = bounds.origin.y + bounds.size.height;
    if page_bottom < top || page_top > bottom {
      continue;
    }
    if first.is_none() {
      first = Some(index);
    }
    last = index;
  }
  let first = first.unwrap_or(0);
  first..last.saturating_add(1)
}

/// The page covering the middle of the window.
pub(crate) fn current_page(layout: &Layout, scroll_y: Pixels, viewport_height: Pixels) -> usize {
  let middle = scroll_y + viewport_height / 2.;
  let mut best = 0;
  let mut best_distance = Pixels::MAX;
  for (index, bounds) in layout.pages.iter().enumerate() {
    let top = bounds.origin.y;
    let bottom = top + bounds.size.height;
    let distance = if middle < top {
      top - middle
    } else if middle > bottom {
      middle - bottom
    } else {
      px(0.)
    };
    if distance < best_distance {
      best_distance = distance;
      best = index;
    }
  }
  best
}

/// Boxes to paint over one page, in displayed points.
type Overlays = HashMap<usize, Vec<DisplayRect>>;

/// The view state one painted frame reads, captured before layout.
struct PlanSource {
  document: Option<Arc<PdfDocument>>,
  layout: Option<Layout>,
  scale: f32,
  resolves_fit: bool,
  position: Point<Pixels>,
  images: HashMap<usize, Arc<gpui_kit::RenderImage>>,
}

impl PlanSource {
  fn paint_plan(&self, viewport: Bounds<Pixels>) -> Vec<PagePaint> {
    let Some(document) = &self.document else {
      return Vec::new();
    };
    let scale = if self.resolves_fit {
      fit_width_scale(document.pages(), viewport.size.width)
    } else {
      self.scale
    };
    let laid = if let Some(cached) = &self.layout
      && (scale - self.scale).abs() < f32::EPSILON
    {
      cached.clone()
    } else {
      layout(document.pages(), scale, viewport.size.width)
    };
    let visible = visible_pages(&laid, self.position.y, viewport.size.height);
    let mut plan = Vec::new();
    for page in visible {
      let Some(bounds) = laid.pages.get(page) else {
        continue;
      };
      let origin = viewport.origin + bounds.origin - self.position;
      plan.push(PagePaint {
        bounds: Bounds { origin, size: bounds.size },
        image: self.images.get(&page).map(Arc::clone),
        index: page,
        scale,
      });
    }
    plan
  }
}

/// What the overlay boxes are painted in.
#[derive(Clone, Copy)]
struct OverlayColors {
  selection: gpui_kit::Hsla,
  match_found: gpui_kit::Hsla,
  current_match: gpui_kit::Hsla,
}

/// Paint one page: its shadow, its paper, its pixels, and the boxes over them.
fn paint_page(
  window: &mut Window,
  page: &PagePaint,
  paper: gpui_kit::Hsla,
  shadow: gpui_kit::Hsla,
  colors: &OverlayColors,
  overlays: &OverlayCache,
) {
  let shadow_bounds = Bounds {
    origin: Point {
      x: page.bounds.origin.x + px(2.),
      y: page.bounds.origin.y + px(2.),
    },
    size: page.bounds.size,
  };
  window.paint_quad(gpui_kit::fill(shadow_bounds, shadow));
  window.paint_quad(gpui_kit::fill(page.bounds, paper));
  if let Some(image) = page.image.clone()
    && let Err(error) = window.paint_image(page.bounds, page.bounds, Corners::default(), image, 0, false)
  {
    tracing::error!(%error, "painting a page failed");
  }
  for (boxes, color) in [
    (&overlays.selection_overlays, colors.selection),
    (&overlays.match_overlays, colors.match_found),
    (&overlays.current_overlays, colors.current_match),
  ] {
    if let Some(rects) = boxes.get(&page.index) {
      for &rect in rects {
        window.paint_quad(gpui_kit::fill(place(rect, page.bounds.origin, page.scale), color));
      }
    }
  }
}

/// One page's place on screen, its bitmap, and the boxes over it.
struct PagePaint {
  bounds: Bounds<Pixels>,
  image: Option<Arc<gpui_kit::RenderImage>>,
  index: usize,
  scale: f32,
}

/// A displayed rectangle as window bounds on a page drawn at `origin`.
fn place(rect: DisplayRect, origin: Point<Pixels>, scale: f32) -> Bounds<Pixels> {
  Bounds {
    origin: Point {
      x: origin.x + px(rect.x * scale),
      y: origin.y + px(rect.y * scale),
    },
    size: size(px(rect.width * scale), px(rect.height * scale)),
  }
}

/// Pack a rendered page for painting: BGRA, edge-capped, one frame.
fn to_render_image(bitmap: openit_core::pdf::PageBitmap) -> Option<Arc<gpui_kit::RenderImage>> {
  let mut rgba = bitmap.rgba;
  for pixel in rgba.as_chunks_mut::<4>().0 {
    pixel.swap(0, 2);
  }
  let buffer = image::RgbaImage::from_raw(bitmap.width, bitmap.height, rgba)?;
  let frame = image::Frame::new(buffer);
  Some(image_decode::to_render_image(vec![frame]))
}

/// Where a generated document landed.
struct Written {
  /// The Markdown file.
  path: PathBuf,
  /// The file as the document reader sees it.
  loaded: Loaded,
  /// Whether the folder beside the PDF refused the write.
  in_temp_folder: bool,
  /// How many pages produced no text.
  skipped_pages: usize,
}

/// Write the Markdown and its figures beside the PDF, falling back to the
/// temporary folder when that directory refuses.
fn write_markdown(folder: &Path, stem: &str, conversion: &Conversion) -> Result<Written, openit_core::Error> {
  match write_into(folder, stem, conversion) {
    Ok(written) => Ok(written),
    Err(error) => {
      tracing::warn!(%error, folder = %folder.display(), "writing the Markdown beside the document failed");
      let temp = std::env::temp_dir().join("openit");
      let mut written = write_into(&temp, stem, conversion)?;
      written.in_temp_folder = true;
      Ok(written)
    },
  }
}

/// Write one generation into `folder`, choosing a free name.
fn write_into(folder: &Path, stem: &str, conversion: &Conversion) -> Result<Written, openit_core::Error> {
  std::fs::create_dir_all(folder).map_err(|source| openit_core::Error::Write { path: folder.to_path_buf(), source })?;
  let (path, stem) = free_name(folder, stem, !conversion.figures.is_empty())?;
  let images = folder.join(openit_core::pdf_markdown::images_dir_name(&stem));
  if !conversion.figures.is_empty() {
    std::fs::create_dir_all(&images).map_err(|source| openit_core::Error::Write { path: images.clone(), source })?;
  }
  for figure in &conversion.figures {
    // The figure links are relative to the stem the conversion used, which the
    // free name may have changed.
    let name = figure.relative_path.rsplit('/').next().unwrap_or(figure.relative_path.as_str());
    save_bytes(&images.join(name), Revision::INITIAL.next(), &figure.png)?;
  }
  let markdown = conversion.markdown_for_stem(&stem);
  save_bytes(&path, Revision::INITIAL.next(), markdown.as_bytes())?;
  let loaded = load_text(&path)?;
  Ok(Written {
    path,
    loaded,
    in_temp_folder: false,
    skipped_pages: conversion.skipped_pages.len(),
  })
}

enum MarkdownChoice {
  Convert,
  Open(PathBuf),
  Cancel,
}

fn markdown_choice(path: PathBuf, cx: &gpui_kit::AsyncWindowContext) -> Task<MarkdownChoice> {
  cx.spawn(async move |cx| {
    let Some(path) = cx
      .background_spawn(async move { path.is_file().then(|| crate::window::path_identity(path)) })
      .await
    else {
      return MarkdownChoice::Convert;
    };
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let answer = cx.prompt(
      gpui_kit::PromptLevel::Info,
      &format!("{name} already exists"),
      Some("Converting again saves a new file and keeps the existing one."),
      &[format!("Open {name}").as_str(), "Convert Again", "Cancel"],
    );
    match answer.await {
      Ok(0) => MarkdownChoice::Open(path),
      Ok(1) => MarkdownChoice::Convert,
      _ => MarkdownChoice::Cancel,
    }
  })
}

/// `<stem>.md` in `folder`, numbered when a file OpenIt did not just write is
/// already there.
fn free_name(folder: &Path, stem: &str, figures: bool) -> Result<(PathBuf, String), openit_core::Error> {
  let occupied = |path: &Path| {
    path
      .try_exists()
      .map_err(|source| openit_core::Error::Write { path: path.to_owned(), source })
  };
  for attempt in 1..=u32::MAX {
    let candidate = if attempt == 1 {
      stem.to_owned()
    } else {
      format!("{stem}-{attempt}")
    };
    let path = folder.join(format!("{candidate}.md"));
    if occupied(&path)? || (figures && occupied(&folder.join(openit_core::pdf_markdown::images_dir_name(&candidate)))?)
    {
      continue;
    }
    return Ok((path, candidate));
  }
  Err(openit_core::Error::Write {
    path: folder.to_owned(),
    source: std::io::Error::new(std::io::ErrorKind::AlreadyExists, "No unused Markdown filename"),
  })
}

/// Keep the status bar's conversion progress current while a job runs.
fn report_progress(
  view: gpui_kit::WeakEntity<PdfView>,
  receiver: async_channel::Receiver<(u32, u32)>,
  cx: &gpui_kit::AsyncWindowContext,
) -> Task<()> {
  cx.spawn(async move |cx| {
    while let Ok(progress) = receiver.recv().await {
      let updated = view.update(cx, |view, cx| {
        if let Some(job) = view.convert.as_mut() {
          job.progress = Some(progress);
          cx.notify();
        }
      });
      if updated.is_err() {
        break;
      }
    }
  })
}

/// A scale as a whole percentage.
fn percent(scale: f32) -> u32 {
  round_to_u32(scale * 100.)
}

/// Round a finite, non-negative `f32` to the nearest `u32`, saturating.
#[expect(
  clippy::as_conversions,
  clippy::cast_possible_truncation,
  clippy::cast_sign_loss,
  reason = "no checked float-to-integer conversion exists; the value is clamped into range first"
)]
fn round_to_u32(value: f32) -> u32 {
  if !value.is_finite() || value <= 0. {
    return 0;
  }
  value.round().min(f32::from(u16::MAX)) as u32
}

#[cfg(test)]
mod tests {
  use gpui_kit::{KeyBinding, Modifiers, ScrollDelta, ScrollEvent, TestAppContext, VisualTestContext, point, px};
  use openit_core::document::load_pdf;
  use openit_core::pdf::PageGeometry;
  use openit_core::pdf::test_support::tiny_pdf_pages;

  use super::{MAX_CACHE_BYTES, PAGE_GAP, PageCache, PdfView, current_page, fit_width_scale, layout, visible_pages};
  use crate::document_view::tests::install_globals;

  fn write_pdf(dir: &std::path::Path, name: &str, pages: usize) -> std::path::PathBuf {
    let texts: Vec<String> = (1..=pages).map(|page| format!("Page {page} text")).collect();
    let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
    let path = dir.join(name);
    std::fs::write(&path, tiny_pdf_pages(&refs)).unwrap();
    path
  }

  fn open(cx: &mut TestAppContext, path: std::path::PathBuf) -> (gpui_kit::Entity<PdfView>, &mut VisualTestContext) {
    let loaded = load_pdf(&path).unwrap();
    let (view, cx) = cx.add_window_view(|window, cx| PdfView::open(path, loaded, window, cx));
    cx.run_until_parked();
    (view, cx)
  }

  #[gpui_kit::test]
  fn opening_an_embedded_file_in_either_surface_focuses_the_same_unsaved_editor(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (dir, _store) = install_globals(cx);
    let path = write_pdf(dir.path(), "paper.pdf", 1);
    let (view, cx) = open(cx, path.clone());
    edit_markdown_and_return_to_pages(cx);
    let markdown = path.with_extension("md");
    for file in [&markdown, &path, &markdown] {
      cx.cx.update(|cx| crate::window::open_document_window(file.clone(), cx));
      cx.run_until_parked();
      assert_eq!(cx.windows().len(), 1);
      assert_eq!(view.read_with(cx, |view, _| view.shows_markdown()), file == &markdown);
    }
    let text = view.read_with(cx, |view, cx| {
      view.markdown().unwrap().read(cx).snapshot(cx).unwrap().text.to_string()
    });
    assert!(text.contains("My changes"));
  }

  #[gpui_kit::test]
  fn opening_existing_markdown_from_a_pdf_focuses_the_unsaved_standalone_editor(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (dir, _store) = install_globals(cx);
    let path = write_pdf(dir.path(), "paper.pdf", 1);
    let markdown = path.with_extension("md");
    std::fs::write(&markdown, "# Saved").unwrap();
    let loaded = openit_core::document::load_text(&markdown).unwrap();
    let editor = {
      let (editor, cx) = cx.add_window_view(|window, cx| {
        crate::document_view::DocumentView::open(markdown, loaded, openit_core::session::SessionId::new(), window, cx)
      });
      cx.run_until_parked();
      cx.dispatch_action(crate::actions::ToggleMode);
      cx.simulate_input("Unsaved");
      cx.run_until_parked();
      editor
    };
    let original = cx.windows()[0];
    let (view, cx) = open(cx, path);
    cx.dispatch_action(crate::actions::ConvertToMarkdown);
    cx.run_until_parked();
    cx.simulate_prompt_answer("Open paper.md");
    cx.run_until_parked();
    assert_eq!(cx.cx.update(|cx| cx.active_window()), Some(original));
    assert!(view.read_with(cx, |view, _| view.markdown().is_none()));
    assert!(editor.read_with(cx, |editor, cx| {
      editor.snapshot(cx).unwrap().text.to_string().contains("Unsaved")
    }));
  }

  #[gpui_kit::test]
  fn reload_during_the_existing_file_prompt_preserves_the_open_choice(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (dir, _store) = install_globals(cx);
    let path = write_pdf(dir.path(), "paper.pdf", 1);
    let markdown = path.with_extension("md");
    std::fs::write(&markdown, "# Prior edits").unwrap();
    let (view, cx) = open(cx, path);
    cx.dispatch_action(crate::actions::ConvertToMarkdown);
    cx.run_until_parked();
    assert!(cx.has_pending_prompt());
    write_pdf(dir.path(), "paper.pdf", 2);
    view.update_in(cx, PdfView::notify_disk_change_for_test);
    cx.run_until_parked();
    cx.simulate_prompt_answer("Open paper.md");
    cx.run_until_parked();
    assert_eq!(cx.document_path(), Some(crate::window::path_identity(markdown)));
    assert_eq!(view.read_with(cx, |view, _| view.page_count()), Some(2));
    assert!(!dir.path().join("paper-2.md").exists());
  }

  #[gpui_kit::test]
  fn convert_again_uses_the_revision_loaded_while_the_prompt_was_open(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (dir, _store) = install_globals(cx);
    let path = write_pdf(dir.path(), "paper.pdf", 1);
    let markdown = path.with_extension("md");
    std::fs::write(&markdown, "# Prior edits").unwrap();
    let (view, cx) = open(cx, path.clone());
    cx.dispatch_action(crate::actions::ConvertToMarkdown);
    cx.run_until_parked();
    assert!(cx.has_pending_prompt());
    std::fs::write(&path, tiny_pdf_pages(&["Latest revision"])).unwrap();
    view.update_in(cx, PdfView::notify_disk_change_for_test);
    cx.run_until_parked();
    cx.simulate_prompt_answer("Convert Again");
    cx.run_until_parked();
    assert_eq!(std::fs::read_to_string(markdown).unwrap(), "# Prior edits");
    assert!(
      std::fs::read_to_string(dir.path().join("paper-2.md"))
        .unwrap()
        .contains("Latest revision")
    );
  }

  #[gpui_kit::test]
  fn a_missing_outline_notice_lasts_until_the_reader_moves_on(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (dir, _store) = install_globals(cx);
    let (view, cx) = open(cx, write_pdf(dir.path(), "paper.pdf", 2));
    cx.dispatch_action(crate::actions::GoToHeading);
    cx.executor()
      .advance_clock(crate::window::SAVED_NOTICE + std::time::Duration::from_secs(1));
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.notice().is_some()));
    cx.dispatch_action(crate::actions::ScrollLineDown);
    assert!(view.read_with(cx, |view, _| view.notice().is_none()));
  }

  #[gpui_kit::test]
  fn refining_results_does_not_leapfrog_pages_when_the_revealed_hit_is_near_the_bottom(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (dir, _store) = install_globals(cx);
    let path = dir.path().join("bottom.pdf");
    std::fs::write(&path, openit_core::pdf::test_support::bottom_text_pdf()).unwrap();
    let (view, cx) = open(cx, path);
    cx.dispatch_action(crate::actions::Find);
    for text in ["a", "l", "pha"] {
      cx.simulate_input(text);
      cx.executor().advance_clock(std::time::Duration::from_millis(150));
      cx.run_until_parked();
      assert_eq!(view.read_with(cx, |view, _| view.current_match()), Some(0));
    }
    view.update(cx, |view, cx| view.scroll_to_page(1, cx));
    cx.simulate_input("b");
    cx.executor().advance_clock(std::time::Duration::from_millis(150));
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |view, _| view.current_match()), Some(1));
  }

  #[gpui_kit::test]
  fn a_failed_reload_replaces_indexing_with_an_error(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (dir, _store) = install_globals(cx);
    let path = write_pdf(dir.path(), "corrupt.pdf", 1);
    let (view, cx) = open(cx, path.clone());
    cx.dispatch_action(crate::actions::Find);
    cx.simulate_input("Page");
    cx.run_until_parked();
    std::fs::write(&path, "%PDF-1.7 not really").unwrap();
    view.update_in(cx, PdfView::notify_disk_change_for_test);
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.failure().is_some()));
    assert_eq!(
      view.read_with(cx, |view, cx| view.find.as_ref().unwrap().read(cx).summary(cx)),
      "Could not open the PDF"
    );
  }

  #[gpui_kit::test]
  fn clicking_a_named_link_and_choosing_an_outline_entry_jump_to_their_destinations(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    cx.update(crate::bind_keys);
    let (dir, _store) = install_globals(cx);
    let path = dir.path().join("contents.pdf");
    std::fs::write(&path, openit_core::pdf::test_support::linked_pdf()).unwrap();
    let (view, cx) = open(cx, path);
    let anchor = view.read_with(cx, |view, _| {
      let (layout, viewport) = view.layout().unwrap();
      viewport.origin + layout.pages[0].origin + point(px(80. * view.scale()), px(78. * view.scale()))
    });
    cx.simulate_click(anchor, Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
      assert_eq!(view.current_page(), Some(1));
      let (layout, _) = view.layout().unwrap();
      let target = layout.pages[1].origin.y + px(192. * view.scale());
      assert!((target - view.position.y - px(super::PAGE_GAP)).abs() < px(1.));
    });
    cx.dispatch_action(crate::actions::GoToHeading);
    cx.run_until_parked();
    // The current chapter starts selected, so Up chooses Contents.
    cx.simulate_keystrokes("up enter");
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |view, _| view.current_page()), Some(0));
  }

  #[gpui_kit::test]
  fn percentage_menu_changes_scale_and_returns_focus_to_the_pages(cx: &mut TestAppContext) {
    use gpui_kit::test::TestWindowExt as _;

    cx.update(gpui_kit::init);
    cx.update(crate::bind_keys);
    let (dir, _store) = install_globals(cx);
    let (view, cx) = open(cx, write_pdf(dir.path(), "scale.pdf", 2));
    cx.update(|window, cx| {
      window.render_frame(cx);
      window.click("status-zoom", cx);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("up enter");
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |view, _| view.zoom_percent()), Some(200));
    let before = view.read_with(cx, |view, _| view.position.y);
    cx.simulate_keystrokes("down");
    assert!(view.read_with(cx, |view, _| view.position.y) > before);
  }

  #[gpui_kit::test]
  fn zoom_steps_stop_at_actual_size_from_either_side(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (dir, _store) = install_globals(cx);
    let (view, cx) = open(cx, write_pdf(dir.path(), "zoom.pdf", 1));
    view.update(cx, |view, cx| view.set_scale(0.9, None, cx));
    cx.dispatch_action(crate::actions::ZoomIn);
    assert_eq!(view.read_with(cx, |view, _| view.zoom_percent()), Some(100));
    view.update(cx, |view, cx| view.set_scale(1.1, None, cx));
    cx.dispatch_action(crate::actions::ZoomOut);
    assert_eq!(view.read_with(cx, |view, _| view.zoom_percent()), Some(100));
    cx.dispatch_action(crate::actions::ZoomOut);
    assert!(view.read_with(cx, |view, _| view.scale()) < 1.);
  }

  #[gpui_kit::test]
  fn search_starts_at_the_next_matching_page_and_reloading_does_not_move_the_reader(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    cx.update(crate::bind_keys);
    let (dir, _store) = install_globals(cx);
    let path = dir.path().join("results.pdf");
    let mut lines = vec!["alpha"; 20];
    lines[12] = "beta";
    std::fs::write(&path, tiny_pdf_pages(&lines)).unwrap();
    let (view, cx) = open(cx, path.clone());
    view.update(cx, |view, cx| view.scroll_to_page(12, cx));
    cx.dispatch_action(crate::actions::Find);
    cx.run_until_parked();
    cx.simulate_input("alpha");
    assert_eq!(
      view.read_with(cx, |view, cx| view.find.as_ref().unwrap().read(cx).summary(cx)),
      "Searching..."
    );
    cx.executor().advance_clock(std::time::Duration::from_millis(150));
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
      let hit = &view.matches()[view.current_match().unwrap()];
      assert_eq!(hit.start.page, 13);
      let (layout, _) = view.layout().unwrap();
      let rect = openit_core::pdf_text::char_rect(view.layer().unwrap(), hit.start).unwrap();
      let shown = view.document().unwrap().pages()[13].to_display(rect);
      let match_y = layout.pages[13].origin.y + px(shown.y * view.scale()) - view.position.y;
      assert!(match_y >= px(crate::find_bar::panel_height(19)));
    });
    view.update(cx, |view, cx| view.scroll_to_page(16, cx));
    cx.run_until_parked();
    let before = view.read_with(cx, |view, _| view.position);
    lines[2] = "beta";
    std::fs::write(&path, tiny_pdf_pages(&lines)).unwrap();
    view.update_in(cx, PdfView::notify_disk_change_for_test);
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
      assert_eq!(view.matches().len(), 18);
      assert_eq!(view.position, before);
    });
    cx.simulate_click(
      view.read_with(cx, |view, _| view.viewport.get().unwrap().center()),
      Modifiers::default(),
    );
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.find.is_none()));
  }

  #[gpui_kit::test]
  fn the_results_panel_cannot_cover_the_first_hit_on_page_one(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (dir, _store) = install_globals(cx);
    let (view, cx) = open(cx, write_pdf(dir.path(), "first.pdf", 10));
    cx.dispatch_action(crate::actions::Find);
    view.update_in(cx, |view, window, cx| view.run_search("Page".into(), window, cx));
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
      let hit = &view.matches()[0];
      let rect = openit_core::pdf_text::char_rect(view.layer().unwrap(), hit.start).unwrap();
      let shown = view.document().unwrap().pages()[0].to_display(rect);
      let (layout, _) = view.layout().unwrap();
      assert!(
        layout.pages[0].origin.y + px(shown.y * view.scale()) - view.position.y
          >= px(crate::find_bar::panel_height(10))
      );
    });
  }

  #[gpui_kit::test]
  fn holding_a_selection_beyond_the_bottom_keeps_scrolling_until_release(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (dir, _store) = install_globals(cx);
    let (view, cx) = open(cx, write_pdf(dir.path(), "selection.pdf", 4));
    cx.dispatch_action(crate::actions::ActualSize);
    cx.run_until_parked();
    let (start, outside) = view.read_with(cx, |view, _| {
      let (layout, viewport) = view.layout().unwrap();
      let layer = view.layer().unwrap();
      let rect = layer.pages[0].lines[0].runs[0].rect;
      let shown = view.document().unwrap().pages()[0].to_display(rect);
      let start =
        viewport.origin + layout.pages[0].origin + point(px(shown.x * view.scale()), px((shown.y + 1.) * view.scale()));
      assert!(view.over_text_at(start));
      (start, point(viewport.center().x, viewport.bottom() + px(6.)))
    });
    let button = gpui_kit::MouseButton::Left;
    cx.simulate_mouse_down(start, button, Modifiers::default());
    cx.simulate_mouse_move(outside, button, Modifiers::default());
    for _ in 0..45 {
      cx.executor().advance_clock(std::time::Duration::from_millis(17));
      cx.run_until_parked();
    }
    let y = view.read_with(cx, |view, _| view.position.y);
    assert!(y > px(600.));
    let text = view.read_with(cx, |view, _| view.selected_text().unwrap());
    assert!(text.contains("Page 2"), "at {y:?}: {text:?}");
    cx.simulate_mouse_up(outside, button, Modifiers::default());
    cx.executor().advance_clock(std::time::Duration::from_millis(100));
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |view, _| view.position.y), y);
  }

  #[gpui_kit::test]
  fn zoom_during_open_and_indexing_keeps_the_document_searchable(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (dir, _store) = install_globals(cx);
    let path = write_pdf(dir.path(), "opening.pdf", 2);
    let loaded = load_pdf(&path).unwrap();
    let (view, cx) = cx.add_window_view(|window, cx| {
      let mut view = PdfView::open(path, loaded, window, cx);
      view.zoom_in(&crate::actions::ZoomIn, window, cx);
      view
    });
    assert_eq!(view.read_with(cx, |view, _| view.page_count()), Some(2));
    view.update_in(cx, |view, window, cx| {
      view.start_indexing(window, cx);
      view.zoom_out(&crate::actions::ZoomOut, window, cx);
    });
    cx.run_until_parked();
    cx.dispatch_action(gpui_kit::component::input::SelectAll);
    assert!(view.read_with(cx, |view, _| view.selected_text().unwrap().contains("Page 2 text")));
  }

  #[gpui_kit::test]
  fn keyboard_reading_overlaps_screens_and_reaches_the_document_edges(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    cx.update(crate::bind_keys);
    let (dir, _store) = install_globals(cx);
    let (view, cx) = open(cx, write_pdf(dir.path(), "reading.pdf", 3));
    let (height, total) = view.read_with(cx, |view, _| {
      let (layout, viewport) = view.layout().unwrap();
      (viewport.size.height, layout.total_height)
    });
    let y = |cx: &VisualTestContext| view.read_with(cx, |view, _| view.position.y);
    cx.simulate_keystrokes("down");
    let line = y(cx);
    assert!(line > px(0.));
    cx.simulate_keystrokes("up space");
    let screen = y(cx);
    assert!(screen > height * 0.8 && screen < height);
    cx.simulate_keystrokes("pageup");
    assert_eq!(y(cx), px(0.));
    cx.simulate_keystrokes("pagedown");
    assert_eq!(y(cx), screen);
    cx.simulate_keystrokes("shift-space");
    assert_eq!(y(cx), px(0.));
    cx.simulate_keystrokes("end");
    assert_eq!(y(cx), total - height);
    cx.simulate_keystrokes("home");
    assert_eq!(y(cx), px(0.));
  }

  #[gpui_kit::test]
  fn zoom_anchors_to_the_page_and_horizontal_input_reaches_both_edges(cx: &mut TestAppContext) {
    use gpui_kit::base::ScrollbarHandle as _;

    cx.update(gpui_kit::init);
    cx.update(crate::bind_keys);
    let (dir, _store) = install_globals(cx);
    let (view, cx) = open(cx, write_pdf(dir.path(), "wide.pdf", 4));
    view.update(cx, |view, cx| view.scroll_to_page(2, cx));
    let anchor = view.read_with(cx, |view, _| {
      let viewport = view.viewport.get().unwrap();
      viewport.origin + point(viewport.size.width * 0.7, viewport.size.height * 0.3)
    });
    let page_point = |view: &PdfView| {
      let (layout, viewport) = view.layout().unwrap();
      let relative = anchor - viewport.origin + view.position - layout.pages[2].origin;
      point(relative.x / view.scale(), relative.y / view.scale())
    };
    let before = view.read_with(cx, |view, _| page_point(view));
    view.update(cx, |view, cx| view.set_scale(view.scale() * 1.5, Some(anchor), cx));
    cx.run_until_parked();
    let after = view.read_with(cx, |view, _| page_point(view));
    assert!((after.x - before.x).abs() < px(0.01));
    assert!((after.y - before.y).abs() < px(0.01));
    let position = |cx: &VisualTestContext| view.read_with(cx, |view, _| view.position);
    let start = position(cx);
    cx.simulate_event(ScrollEvent {
      position: anchor,
      delta: ScrollDelta::Pixels(point(px(-10.), px(0.))),
      ..Default::default()
    });
    assert_eq!(position(cx), start + point(px(10.), px(0.)));
    cx.simulate_event(ScrollEvent {
      position: anchor,
      delta: ScrollDelta::Lines(point(0., 1.)),
      modifiers: Modifiers { shift: true, ..Default::default() },
      ..Default::default()
    });
    assert!(position(cx).x < start.x);
    assert_eq!(position(cx).y, start.y);
    let scroll = view.read_with(cx, |view, _| view.scroll.clone());
    let limit = scroll.content_size().width - scroll.viewport_bounds().size.width;
    scroll.set_offset(point(-limit, -start.y));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    assert_eq!(position(cx).x, limit);
    cx.simulate_keystrokes("left");
    assert!(position(cx).x < limit);
    cx.simulate_keystrokes("right right");
    assert_eq!(position(cx).x, limit);
    cx.dispatch_action(crate::actions::ZoomToFit);
    assert_eq!(position(cx).x, px(0.));
  }

  #[gpui_kit::test]
  fn reopening_recovers_page_offset_and_zoom(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (dir, _store) = install_globals(cx);
    let path = write_pdf(dir.path(), "long.pdf", 6);
    let (position, zoom) = {
      let (view, cx) = open(cx, path.clone());
      cx.dispatch_action(crate::actions::ZoomIn);
      view.update(cx, |view, cx| view.scroll_to_page(3, cx));
      cx.dispatch_action(crate::actions::ScrollLineDown);
      let place = view.read_with(cx, |view, _| (view.position.y, view.zoom_percent()));
      cx.dispatch_action(crate::actions::CloseWindow);
      cx.run_until_parked();
      place
    };
    let (view, cx) = open(cx, path);
    view.read_with(cx, |view, _| {
      assert_eq!(view.current_page(), Some(3));
      assert!((view.position.y - position).abs() < px(0.01));
      assert_eq!(view.zoom_percent(), zoom);
    });
  }

  #[gpui_kit::test]
  fn a_pdf_opens_and_reports_its_pages(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = write_pdf(dir.path(), "a.pdf", 3);

    let (view, cx) = open(cx, path);

    assert_eq!(view.read_with(cx, |view, _| view.page_count()), Some(3));
    assert_eq!(view.read_with(cx, |view, _| view.title()), "a.pdf");
    assert_eq!(view.read_with(cx, |view, _| view.status_text()), Some("Page 1 of 3".to_owned()));
    assert_eq!(view.read_with(cx, |view, _| view.failure().map(str::to_owned)), None);
    assert!(view.read_with(cx, |view, _| view.zoom_percent().is_some()));
  }

  #[gpui_kit::test]
  fn scrolling_to_a_page_moves_the_status_readout(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = write_pdf(dir.path(), "a.pdf", 4);

    let (view, cx) = open(cx, path);
    view.update(cx, |view, cx| view.scroll_to_page(2, cx));
    cx.run_until_parked();

    assert_eq!(view.read_with(cx, |view, _| view.status_text()), Some("Page 3 of 4".to_owned()));

    view.update(cx, |view, cx| view.scroll_to_page(0, cx));
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |view, _| view.status_text()), Some("Page 1 of 4".to_owned()));
  }

  #[gpui_kit::test]
  fn zooming_keeps_the_page_in_view(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = write_pdf(dir.path(), "a.pdf", 12);

    let (view, cx) = open(cx, path);
    view.update(cx, |view, cx| view.scroll_to_page(8, cx));
    cx.run_until_parked();
    let before = view.read_with(cx, |view, _| view.status_text());

    view.update_in(cx, |view, window, cx| view.actual_size(&crate::actions::ActualSize, window, cx));
    cx.run_until_parked();
    assert_eq!(
      view.read_with(cx, |view, _| view.status_text()),
      before,
      "actual size keeps the page"
    );

    view.update_in(cx, |view, window, cx| view.zoom_to_fit(&crate::actions::ZoomToFit, window, cx));
    cx.run_until_parked();
    assert_eq!(
      view.read_with(cx, |view, _| view.status_text()),
      before,
      "fit width keeps the page"
    );

    view.update_in(cx, |view, window, cx| view.zoom_in(&crate::actions::ZoomIn, window, cx));
    cx.run_until_parked();
    assert_eq!(
      view.read_with(cx, |view, _| view.status_text()),
      before,
      "zooming in keeps the page"
    );
  }

  #[gpui_kit::test]
  fn a_protected_document_asks_for_its_password_then_opens(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("locked.pdf");
    let source = std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../core/tests/fixtures/protected.pdf"));
    std::fs::copy(&source, &path).unwrap();

    let (view, cx) = open(cx, path);

    assert!(
      view.read_with(cx, |view, _| view.is_locked()),
      "a protected document waits for a password"
    );
    assert_eq!(view.read_with(cx, |view, _| view.page_count()), None);
    cx.dispatch_action(crate::actions::Find);
    cx.run_until_parked();
    assert_eq!(
      view.read_with(cx, |view, cx| view.find.as_ref().unwrap().read(cx).summary(cx)),
      "Unlock the PDF to search"
    );

    view.update_in(cx, |view, window, cx| view.submit_password("nope".to_owned(), window, cx));
    cx.run_until_parked();
    assert!(
      view.read_with(cx, |view, _| view.is_locked()),
      "a wrong password keeps the prompt"
    );

    view.update_in(cx, |view, window, cx| view.submit_password("openit".to_owned(), window, cx));
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |view, _| view.page_count()), Some(1));
    assert!(!view.read_with(cx, |view, _| view.is_locked()));
  }

  #[gpui_kit::test]
  fn a_replaced_file_reloads_the_document(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = write_pdf(dir.path(), "a.pdf", 1);

    let (view, cx) = open(cx, path.clone());
    assert_eq!(view.read_with(cx, |view, _| view.page_count()), Some(1));

    std::fs::write(&path, tiny_pdf_pages(&["one", "two", "three"])).unwrap();
    view.update_in(cx, super::PdfView::notify_disk_change_for_test);
    cx.run_until_parked();

    assert_eq!(view.read_with(cx, |view, _| view.page_count()), Some(3));
  }

  #[gpui_kit::test]
  fn a_broken_document_explains_itself(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broken.pdf");
    std::fs::write(&path, b"%PDF-1.7 not really").unwrap();

    let (view, cx) = open(cx, path);

    assert_eq!(
      view.read_with(cx, |view, _| view.failure().map(str::to_owned)),
      Some("This PDF is malformed".to_owned())
    );
    assert_eq!(view.read_with(cx, |view, _| view.page_count()), None);
  }

  #[gpui_kit::test]
  fn find_matches_across_pages_and_steps_through_them(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("words.pdf");
    std::fs::write(&path, tiny_pdf_pages(&["alpha beta", "gamma alpha"])).unwrap();

    let (view, cx) = open(cx, path);
    view.update_in(cx, |view, window, cx| view.open_find(&crate::actions::Find, window, cx));
    view.update_in(cx, |view, window, cx| view.run_search("alpha".to_owned(), window, cx));
    cx.run_until_parked();

    assert_eq!(view.read_with(cx, |view, _| view.matches().len()), 2);
    assert_eq!(view.read_with(cx, |view, _| view.current_match()), Some(0));
    assert_eq!(view.read_with(cx, |view, _| view.matches()[0].start.page), 0);
    assert_eq!(view.read_with(cx, |view, _| view.matches()[1].start.page), 1);

    view.update_in(cx, |view, window, cx| view.next_match(&crate::actions::NextMatch, window, cx));
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |view, _| view.current_match()), Some(1));
    assert_eq!(view.read_with(cx, |view, _| view.status_text()), Some("Page 2 of 2".to_owned()));

    // Stepping past the end wraps to the first match.
    view.update_in(cx, |view, window, cx| view.next_match(&crate::actions::NextMatch, window, cx));
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |view, _| view.current_match()), Some(0));

    view.update_in(cx, |view, window, cx| {
      view.previous_match(&crate::actions::PreviousMatch, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |view, _| view.current_match()), Some(1));
  }

  #[gpui_kit::test]
  fn cmd_g_opens_find_when_there_are_no_matches(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    cx.update(|cx| cx.bind_keys([KeyBinding::new("cmd-g", crate::actions::NextMatch, Some("PdfView"))]));
    let dir = tempfile::tempdir().unwrap();
    let path = write_pdf(dir.path(), "a.pdf", 1);
    let (view, cx) = open(cx, path);

    cx.simulate_keystrokes("cmd-g");
    cx.run_until_parked();
    assert!(
      view.read_with(cx, |view, _| view.find.is_some()),
      "cmd-g with no search opens find"
    );
  }

  #[gpui_kit::test]
  fn cmd_g_steps_to_the_next_match(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    cx.update(|cx| cx.bind_keys([KeyBinding::new("cmd-g", crate::actions::NextMatch, Some("PdfView"))]));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("words.pdf");
    std::fs::write(&path, tiny_pdf_pages(&["alpha beta", "gamma alpha"])).unwrap();
    let (view, cx) = open(cx, path);
    view.update_in(cx, |view, window, cx| view.open_find(&crate::actions::Find, window, cx));
    view.update_in(cx, |view, window, cx| view.run_search("alpha".to_owned(), window, cx));
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |view, _| view.current_match()), Some(0));

    cx.simulate_keystrokes("cmd-g");
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |view, _| view.current_match()), Some(1));
  }

  #[gpui_kit::test]
  fn option_cmd_g_opens_go_to_page(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    cx.update(|cx| cx.bind_keys([KeyBinding::new("alt-cmd-g", crate::actions::GoToPage, Some("PdfView"))]));
    let dir = tempfile::tempdir().unwrap();
    let path = write_pdf(dir.path(), "a.pdf", 2);
    let (view, cx) = open(cx, path);

    cx.simulate_keystrokes("alt-cmd-g");
    cx.run_until_parked();
    assert!(
      view.read_with(cx, |view, _| matches!(view.prompt, Some(super::Prompt::GoToPage(_)))),
      "option-cmd-g opens go to page"
    );
  }

  #[gpui_kit::test]
  fn a_query_with_no_match_clears_the_current_match(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("words.pdf");
    std::fs::write(&path, tiny_pdf_pages(&["alpha beta"])).unwrap();

    let (view, cx) = open(cx, path);
    view.update_in(cx, |view, window, cx| view.run_search("zeta".to_owned(), window, cx));
    cx.run_until_parked();

    assert!(view.read_with(cx, |view, _| view.matches().is_empty()));
    assert_eq!(view.read_with(cx, |view, _| view.current_match()), None);
  }

  #[gpui_kit::test]
  fn closing_the_find_bar_clears_the_matches(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("words.pdf");
    std::fs::write(&path, tiny_pdf_pages(&["alpha beta"])).unwrap();

    let (view, cx) = open(cx, path);
    view.update_in(cx, |view, window, cx| view.open_find(&crate::actions::Find, window, cx));
    view.update_in(cx, |view, window, cx| view.run_search("alpha".to_owned(), window, cx));
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |view, _| view.matches().len()), 1);

    view.update_in(cx, super::PdfView::close_find);
    cx.run_until_parked();

    assert!(view.read_with(cx, |view, _| view.matches().is_empty()));
    assert_eq!(view.read_with(cx, |view, _| view.current_match()), None);
  }

  #[gpui_kit::test]
  fn selecting_everything_copies_the_document_text(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("words.pdf");
    std::fs::write(&path, tiny_pdf_pages(&["alpha beta", "gamma alpha"])).unwrap();

    let (view, cx) = open(cx, path);
    cx.dispatch_action(gpui_kit::component::input::SelectAll);
    cx.run_until_parked();

    assert_eq!(
      view.read_with(cx, |view, _| view.selected_text()),
      Some("alpha beta\n\ngamma alpha".to_owned())
    );

    cx.dispatch_action(gpui_kit::component::input::Copy);
    cx.run_until_parked();
    let copied = cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(copied.as_deref(), Some("alpha beta\n\ngamma alpha"));
  }

  #[gpui_kit::test]
  fn a_double_click_selects_one_word(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("words.pdf");
    std::fs::write(&path, tiny_pdf_pages(&["alpha beta"])).unwrap();

    let (view, cx) = open(cx, path);
    let layer = view.read_with(cx, |view, _| view.text_layer()).expect("the text layer is read");
    let (start, _) = openit_core::pdf_text::document_range(&layer).unwrap();
    let rect = openit_core::pdf_text::char_rect(&layer, start).unwrap();

    view.update_in(cx, |view, _window, cx| {
      view.select_word_at(0, rect.x + rect.width / 2., rect.y + rect.height / 2., cx);
    });
    cx.run_until_parked();

    assert_eq!(view.read_with(cx, |view, _| view.selected_text()), Some("alpha".to_owned()));
  }

  #[gpui_kit::test]
  fn generating_writes_the_markdown_beside_the_pdf_and_shows_it(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.pdf");
    std::fs::write(&path, tiny_pdf_pages(&["Hello World", "Second page"])).unwrap();

    let (view, cx) = open(cx, path);
    view.update_in(cx, |view, window, cx| {
      view.show_markdown(&crate::actions::ConvertToMarkdown, window, cx);
      view.zoom_in(&crate::actions::ZoomIn, window, cx);
    });
    cx.run_until_parked();

    let written = dir.path().join("paper.md");
    let text = std::fs::read_to_string(&written).unwrap();
    assert!(text.contains("Hello World"), "{text}");
    assert!(text.contains("Second page"), "{text}");
    assert_eq!(cx.windows().len(), 1, "the Markdown lives in the PDF's own window");
    assert!(view.read_with(cx, |view, _| view.shows_markdown()));
    assert_eq!(cx.window_title().as_deref(), Some("paper.md"));
    let document = view.read_with(cx, |view, _| view.markdown().cloned()).expect("a document");
    assert_eq!(
      document.read_with(cx, |document, _| document.notice().map(str::to_owned)),
      Some("Saved paper.md".to_owned())
    );
    cx.executor()
      .advance_clock(crate::window::SAVED_NOTICE + std::time::Duration::from_millis(1));
    cx.run_until_parked();
    assert!(document.read_with(cx, |document, _| document.notice().is_none()));
    assert_eq!(document.read_with(cx, |document, _| document.title()), "paper.md");
    assert!(
      !document.read_with(cx, |document, _| document.is_dirty()),
      "a written file is clean"
    );
    assert!(
      !document.read_with(cx, |document, _| document.is_editing()),
      "it opens in preview"
    );
  }

  #[gpui_kit::test]
  fn the_markdown_button_moves_between_preview_editor_and_the_pages(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.pdf");
    std::fs::write(&path, tiny_pdf_pages(&["Hello World"])).unwrap();

    let (view, cx) = open(cx, path);
    view.update_in(cx, |view, window, cx| {
      view.show_markdown(&crate::actions::ConvertToMarkdown, window, cx);
    });
    cx.run_until_parked();
    let document = view.read_with(cx, |view, _| view.markdown().cloned()).expect("a document");

    view.update_in(cx, |view, window, cx| {
      view.show_markdown(&crate::actions::ConvertToMarkdown, window, cx);
    });
    cx.run_until_parked();
    assert!(
      document.read_with(cx, |document, _| document.is_editing()),
      "the second press edits"
    );

    view.update_in(cx, |view, window, cx| {
      view.show_markdown(&crate::actions::ConvertToMarkdown, window, cx);
    });
    cx.run_until_parked();
    assert!(
      !document.read_with(cx, |document, _| document.is_editing()),
      "the third press previews"
    );

    view.update_in(cx, |view, window, cx| view.show_pdf(&crate::actions::PdfPages, window, cx));
    cx.run_until_parked();
    assert!(
      !view.read_with(cx, |view, _| view.shows_markdown()),
      "the PDF button returns to the pages"
    );
    assert_eq!(view.read_with(cx, |view, _| view.status_text()), Some("Page 1 of 1".to_owned()));

    // The document is not regenerated: the button goes straight back to it.
    view.update_in(cx, |view, window, cx| {
      view.show_markdown(&crate::actions::ConvertToMarkdown, window, cx);
    });
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.shows_markdown()));
    assert_eq!(
      std::fs::read_dir(dir.path()).unwrap().count(),
      2,
      "one PDF and one Markdown file"
    );
  }

  #[gpui_kit::test]
  fn opening_previous_markdown_keeps_the_users_text_and_creates_no_copy(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (dir, _store) = install_globals(cx);
    let path = write_pdf(dir.path(), "paper.pdf", 1);
    let previous = path.with_extension("md");
    std::fs::write(&previous, "# My edits\n").unwrap();
    let (view, cx) = open(cx, path.clone());
    cx.dispatch_action(crate::actions::ConvertToMarkdown);
    cx.run_until_parked();
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert_eq!(cx.document_path(), Some(path.clone()));
    cx.dispatch_action(crate::actions::ConvertToMarkdown);
    cx.run_until_parked();
    cx.simulate_prompt_answer("Open paper.md");
    cx.run_until_parked();
    assert_eq!(cx.document_path(), Some(crate::window::path_identity(previous)));
    assert_eq!(cx.window_title().as_deref(), Some("paper.md"));
    let text = view.read_with(cx, |view, cx| {
      view.markdown().unwrap().read(cx).snapshot(cx).unwrap().text.to_string()
    });
    assert_eq!(text, "# My edits\n");
    assert!(!dir.path().join("paper-2.md").exists());
    cx.dispatch_action(crate::actions::PdfPages);
    assert_eq!(cx.document_path(), Some(path));
    assert_eq!(cx.window_title().as_deref(), Some("paper.pdf"));
  }

  fn edit_markdown_and_return_to_pages(cx: &mut VisualTestContext) {
    cx.dispatch_action(crate::actions::ConvertToMarkdown);
    cx.run_until_parked();
    cx.dispatch_action(crate::actions::ToggleMode);
    cx.run_until_parked();
    cx.simulate_input("My changes");
    cx.dispatch_action(crate::actions::PdfPages);
    cx.run_until_parked();
  }

  #[gpui_kit::test]
  fn closing_and_quitting_from_pages_ask_about_the_hidden_editor(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    cx.update(crate::bind_keys);
    let (dir, _store) = install_globals(cx);
    let path = write_pdf(dir.path(), "edited.pdf", 1);
    let (view, cx) = open(cx, path.clone());
    edit_markdown_and_return_to_pages(cx);
    assert_eq!(cx.document_path(), Some(path.clone()));
    #[cfg(target_os = "macos")]
    cx.simulate_keystrokes("cmd-w");
    #[cfg(not(target_os = "macos"))]
    cx.simulate_keystrokes("ctrl-w");
    assert!(cx.has_pending_prompt());
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1);
    let quit = cx.cx.update(crate::request_quit);
    cx.run_until_parked();
    assert!(cx.has_pending_prompt());
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert!(!cx.foreground_executor().block_test(quit));
    assert!(view.read_with(cx, |view, cx| view.markdown().unwrap().read(cx).is_dirty()));
    let quit = cx.cx.update(crate::request_quit);
    cx.run_until_parked();
    cx.simulate_prompt_answer("Save");
    cx.run_until_parked();
    assert!(cx.foreground_executor().block_test(quit));
    assert!(
      std::fs::read_to_string(path.with_extension("md"))
        .unwrap()
        .contains("My changes")
    );
  }

  #[gpui_kit::test]
  fn quit_does_not_drop_a_hidden_edit_if_the_save_fails(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (dir, _store) = install_globals(cx);
    let path = write_pdf(dir.path(), "conflict.pdf", 1);
    let (view, cx) = open(cx, path.clone());
    edit_markdown_and_return_to_pages(cx);
    let quit = cx.cx.update(crate::request_quit);
    cx.run_until_parked();
    std::fs::write(path.with_extension("md"), "Another edit").unwrap();
    cx.simulate_prompt_answer("Save");
    cx.run_until_parked();
    assert!(!cx.foreground_executor().block_test(quit));
    assert!(view.read_with(cx, |view, cx| view.markdown().unwrap().read(cx).is_dirty()));
    assert_eq!(std::fs::read_to_string(path.with_extension("md")).unwrap(), "Another edit");
  }

  #[gpui_kit::test]
  fn converting_again_uses_a_free_name_only_after_confirmation(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.pdf");
    std::fs::write(&path, tiny_pdf_pages(&["Hello World"])).unwrap();
    std::fs::write(dir.path().join("paper.md"), "# Mine\n").unwrap();

    let (view, cx) = open(cx, path);
    view.update_in(cx, |view, window, cx| {
      view.show_markdown(&crate::actions::ConvertToMarkdown, window, cx);
    });
    cx.run_until_parked();
    assert!(cx.has_pending_prompt());
    assert!(!dir.path().join("paper-2.md").exists());
    cx.simulate_prompt_answer("Convert Again");
    cx.run_until_parked();

    assert_eq!(std::fs::read_to_string(dir.path().join("paper.md")).unwrap(), "# Mine\n");
    assert!(
      dir.path().join("paper-2.md").is_file(),
      "the generation takes the next free name"
    );
    let document = view.read_with(cx, |view, _| view.markdown().cloned()).expect("a document");
    assert_eq!(document.read_with(cx, |document, _| document.title()), "paper-2.md");
  }

  #[gpui_kit::test]
  fn figures_land_in_a_folder_beside_the_markdown(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("figured.pdf");
    std::fs::write(
      &path,
      openit_core::pdf::test_support::tiny_pdf_with_image("Caption", 0, (612.0, 792.0)),
    )
    .unwrap();

    let (view, cx) = open(cx, path);
    view.update_in(cx, |view, window, cx| {
      view.show_markdown(&crate::actions::ConvertToMarkdown, window, cx);
    });
    cx.run_until_parked();

    let text = std::fs::read_to_string(dir.path().join("figured.md")).unwrap();
    assert!(text.contains("![Figure](figured-images/p001-01.png)"), "{text}");
    assert!(dir.path().join("figured-images/p001-01.png").is_file());
    assert!(view.read_with(cx, |view, _| view.shows_markdown()));
  }

  #[gpui_kit::test]
  fn a_temporary_conversion_offers_to_reveal_the_output_in_preview_and_edit(cx: &mut TestAppContext) {
    use gpui_kit::test::TestWindowExt as _;

    cx.update(gpui_kit::init);
    let (dir, _store) = install_globals(cx);
    let (view, cx) = open(cx, write_pdf(dir.path(), "letter.pdf", 2));
    let temp = tempfile::tempdir().unwrap();
    let written = super::write_into(
      temp.path(),
      "letter",
      &openit_core::pdf_markdown::Conversion {
        markdown: "A letter".to_owned(),
        figures: Vec::new(),
        skipped_pages: vec![2],
      },
    )
    .unwrap();
    view.update_in(cx, |view, window, cx| {
      view.adopt_markdown(super::Written { in_temp_folder: true, ..written }, window, cx);
    });
    cx.run_until_parked();
    let shown = |cx: &mut VisualTestContext| {
      cx.update(|window, cx| {
        window.render_frame(cx);
        window.try_find("notice-reveal").is_some_and(|button| button.visible())
      })
    };
    assert_eq!(cx.document_path(), Some(temp.path().join("letter.md")));
    assert!(shown(cx));
    cx.dispatch_action(crate::actions::ToggleMode);
    assert!(shown(cx));
    cx.simulate_input("More text");
    cx.run_until_parked();
    assert!(!shown(cx));
  }

  #[gpui_kit::test]
  fn conversion_keeps_figures_already_beside_the_pdf(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (dir, _store) = install_globals(cx);
    let path = dir.path().join("figured.pdf");
    std::fs::write(
      &path,
      openit_core::pdf::test_support::tiny_pdf_with_image("Caption", 0, (612.0, 792.0)),
    )
    .unwrap();
    let images = dir.path().join("figured-images");
    std::fs::create_dir(&images).unwrap();
    let existing = images.join("p001-01.png");
    std::fs::write(&existing, b"previous figure").unwrap();
    let (_view, cx) = open(cx, path);
    cx.dispatch_action(crate::actions::ConvertToMarkdown);
    cx.run_until_parked();
    assert_eq!(std::fs::read(&existing).unwrap(), b"previous figure");
    let text = std::fs::read_to_string(dir.path().join("figured-2.md")).unwrap();
    assert!(text.contains("![Figure](figured-2-images/p001-01.png)"));
    assert!(dir.path().join("figured-2-images/p001-01.png").is_file());
  }

  #[gpui_kit::test]
  fn a_document_without_text_reports_it_in_place(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("scan.pdf");
    std::fs::write(
      &path,
      openit_core::pdf::test_support::tiny_pdf_with_image("", 0, (612.0, 792.0)),
    )
    .unwrap();

    let (view, cx) = open(cx, path);
    cx.dispatch_action(crate::actions::Find);
    cx.simulate_input("alpha");
    cx.executor().advance_clock(std::time::Duration::from_millis(150));
    cx.run_until_parked();
    assert_eq!(
      view.read_with(cx, |view, cx| view.find.as_ref().unwrap().read(cx).summary(cx)),
      "This PDF has no text"
    );
    cx.dispatch_action(gpui_kit::component::input::Escape);
    view.update_in(cx, |view, window, cx| {
      view.show_markdown(&crate::actions::ConvertToMarkdown, window, cx);
    });
    cx.run_until_parked();

    assert!(!dir.path().join("scan.md").exists(), "nothing is written");
    assert!(!view.read_with(cx, |view, _| view.shows_markdown()));
    assert_eq!(
      view.read_with(cx, |view, _| view.notice().map(str::to_owned)),
      Some("This PDF has no text to convert.".to_owned())
    );
  }

  #[core::prelude::v1::test]
  fn layout_stacks_pages_with_a_gap_and_centers_them() {
    let pages = [
      PageGeometry { width: 100.0, height: 200.0, rotation: 0 },
      PageGeometry { width: 50.0, height: 100.0, rotation: 90 },
    ];

    let laid_out = layout(&pages, 2.0, px(400.));

    assert_eq!(laid_out.pages[0].origin.y, px(PAGE_GAP));
    assert_eq!(laid_out.pages[0].size, gpui_kit::size(px(200.), px(400.)));
    assert_eq!(laid_out.pages[0].origin.x, px(100.));
    assert_eq!(laid_out.pages[1].origin.y, px(PAGE_GAP + 400. + PAGE_GAP));
    assert_eq!(laid_out.pages[1].size, gpui_kit::size(px(200.), px(100.)));
    assert_eq!(laid_out.total_height, px(PAGE_GAP + 400. + PAGE_GAP + 100. + PAGE_GAP));
    assert_eq!(visible_pages(&laid_out, px(0.), px(300.)), 0..1);
    assert_eq!(visible_pages(&laid_out, px(350.), px(300.)), 0..2);
    assert_eq!(current_page(&laid_out, px(430.), px(300.)), 1);
  }

  #[core::prelude::v1::test]
  fn fit_width_uses_the_widest_displayed_page() {
    let pages = [
      PageGeometry { width: 100.0, height: 200.0, rotation: 0 },
      PageGeometry { width: 50.0, height: 300.0, rotation: 90 },
    ];

    // 632 - 2 * 16 = 600 window pixels for the widest displayed page (300 pt).
    let scale = fit_width_scale(&pages, px(632.));

    assert!((scale - 2.0).abs() < 1e-3, "{scale}");
  }

  #[core::prelude::v1::test]
  fn the_page_cache_evicts_the_oldest_entry_over_budget() {
    let mut cache = PageCache::default();
    let image = || {
      crate::image_decode::to_render_image(vec![image::Frame::new(image::RgbaImage::from_pixel(
        1,
        1,
        image::Rgba([0, 0, 0, 255]),
      ))])
    };
    let big = MAX_CACHE_BYTES / 2 + 1;

    cache.insert(0, 1000, image(), big);
    cache.insert(1, 1000, image(), big);
    cache.insert(2, 1000, image(), big);

    assert!(!cache.has(0, 1000), "the oldest entry is evicted");
    assert!(cache.has(2, 1000));
    assert!(cache.bytes <= MAX_CACHE_BYTES + big);
  }

  #[core::prelude::v1::test]
  fn the_page_cache_evicts_in_lru_order() {
    let mut cache = PageCache::default();
    let image = || {
      crate::image_decode::to_render_image(vec![image::Frame::new(image::RgbaImage::from_pixel(
        1,
        1,
        image::Rgba([0, 0, 0, 255]),
      ))])
    };
    let chunk = MAX_CACHE_BYTES / 3 + 1;

    cache.insert(0, 1000, image(), chunk);
    cache.insert(1, 1000, image(), chunk);
    cache.touch(0, 1000);
    cache.insert(2, 1000, image(), chunk);

    assert!(cache.has(0, 1000), "a recently touched entry is kept");
    assert!(!cache.has(1, 1000), "the least recently used entry is evicted");
    assert!(cache.has(2, 1000));
  }

  #[core::prelude::v1::test]
  fn the_cache_snapshot_prefers_the_requested_scale() {
    let mut cache = PageCache::default();
    let image = || {
      crate::image_decode::to_render_image(vec![image::Frame::new(image::RgbaImage::from_pixel(
        1,
        1,
        image::Rgba([0, 0, 0, 255]),
      ))])
    };
    let stale = image();
    let fresh = image();
    cache.insert(3, 500, std::sync::Arc::clone(&stale), 4);
    cache.insert(3, 1000, std::sync::Arc::clone(&fresh), 4);

    let snapshot = cache.snapshot(1000);

    assert!(std::sync::Arc::ptr_eq(snapshot.get(&3).unwrap(), &fresh));
    let older = cache.snapshot(500);
    assert!(std::sync::Arc::ptr_eq(older.get(&3).unwrap(), &stale));
  }

  #[gpui_kit::test]
  fn go_to_file_opens_the_nearby_picker(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    cx.update(|cx| cx.bind_keys([KeyBinding::new("cmd-p", crate::actions::GoToFile, None)]));
    let dir = tempfile::tempdir().unwrap();
    let path = write_pdf(dir.path(), "a.pdf", 1);
    let (view, cx) = open(cx, path);

    cx.simulate_keystrokes("cmd-p");
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| matches!(view.prompt, Some(super::Prompt::Nearby(_)))));
  }
}
