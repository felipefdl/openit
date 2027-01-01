//! The image document surface: fit, zoom, pan, background, and metadata.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::drop::{apply_external_paths, external_paths_ring};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme, Icon, Sizable as _, TITLE_BAR_HEIGHT};
use gpui_kit::prelude::{FluentBuilder, InteractiveElement, StatefulInteractiveElement as _};
use gpui_kit::{
  App, AppContext, BorrowAppContext, Bounds, ContentMask, Context, Corners, CursorStyle, ExternalPaths, IntoElement,
  MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, PinchEvent, Pixels, Point, Render,
  ScrollDelta, ScrollEvent, Size, Styled, Task, Window, canvas, div, px, size,
};
use openit_core::document::{ImageFormat, LoadedImage, Revision, image_dimensions, load_image};
use openit_core::raster::{
  Background, Decoded, ExportOptions, OutputFormat, SizeRule, Transform, decode_still, encode_in_place, export,
  output_size, transformed,
};
use openit_core::recovery::{Draft, ImageDraft};
use openit_core::save::save_bytes;
use openit_core::session::SessionId;
use openit_core::watch::{FileWatch, Fingerprint};

use gpui_kit::component::input::{Copy, Redo, Undo};

use crate::actions::{
  ActualSize, CloseWindow, CodeFont, ColorTheme, CycleBackground, Export, FlipHorizontal, FlipVertical, GoToFile,
  ImageDown, ImageLeft, ImageRight, ImageUp, RevealFile, RotateLeft, RotateRight, Save, SetImageBackground,
  ToggleAnimation, UiFont, ZoomIn, ZoomOut, ZoomToFit,
};
use crate::export_dialog::{ExportDialog, ExportEvent, format_for_path};
use crate::font_picker::{FontPicker, FontPickerEvent, FontSlot};
use crate::image_decode::DocumentImage;
use crate::nearby_picker::{NearbyPicker, NearbyPickerEvent};
use crate::session::{CHECKPOINT_DELAY, PendingCleanups, Recovery};
use crate::settings::AppSettings;
use crate::theme_picker::{ThemePicker, ThemePickerEvent};
use crate::title_bar::{file_name, title_bar, toolbar_button};
use crate::updater::dialog::{UpdateEvent, UpdateView};
use crate::{image_decode, svg};

/// Decode the document, apply the transform, and encode it for export.
fn encode_export(
  bytes: &[u8],
  format: ImageFormat,
  transform: Transform,
  base_dir: Option<&Path>,
  options: &ExportOptions,
) -> Result<Vec<u8>, String> {
  let decoded = if format == ImageFormat::Svg {
    let (width, height) = svg_export_size(bytes, base_dir, transform, options)?;
    let (width, height, rgba) = svg::rasterize_to(bytes, (width, height), base_dir)?;
    let buffer =
      image::RgbaImage::from_raw(width, height, rgba).ok_or_else(|| "the rasterized image is malformed".to_owned())?;
    Decoded {
      image: transformed(image::DynamicImage::ImageRgba8(buffer), transform),
      icc: None,
      has_alpha: true,
    }
  } else {
    let decoded = decode_still(bytes, format).map_err(|error| error.to_string())?;
    Decoded {
      image: transformed(decoded.image, transform),
      icc: decoded.icc,
      has_alpha: decoded.has_alpha,
    }
  };
  export(&decoded, options).map_err(|error| error.to_string())
}

/// The pixel size an SVG export rasterizes at.
fn svg_export_size(
  bytes: &[u8],
  base_dir: Option<&Path>,
  transform: Transform,
  options: &ExportOptions,
) -> Result<(u32, u32), String> {
  let (width, height) = svg::intrinsic_size(bytes, base_dir)?;
  let (width, height) = output_size(transform.apply_to_size(width, height), options);
  // Rasterize before the turn, in the SVG's own axes.
  Ok(transform.apply_to_size(width, height))
}

/// A pasted image keeps its original PNG as the lossless editing source even
/// when the selected filename calls for a different encoder.
fn save_pixels(
  source: &[u8],
  format: ImageFormat,
  output: Option<OutputFormat>,
  transform: Transform,
  size: (u32, u32),
) -> Result<std::borrow::Cow<'_, [u8]>, String> {
  use std::borrow::Cow;

  if let Some(target) = output {
    let options = ExportOptions {
      format: target,
      width: size.0,
      height: size.1,
      size_rule: SizeRule::Exact,
      background: if target.supports_alpha() {
        Background::Transparent
      } else {
        Background::White
      },
      keep_icc: true,
    };
    return encode_export(source, format, transform, None, &options).map(Cow::Owned);
  }
  if transform.is_identity() {
    return Ok(Cow::Borrowed(source));
  }
  encode_in_place(source, format, transform)
    .map(Cow::Owned)
    .map_err(|error| error.to_string())
}

/// One checkpoint, ready to run off the UI thread.
type CheckpointWork = Box<dyn FnOnce() -> Result<(), String> + Send>;

/// Zoom bounds, so a wheel flick cannot leave the image invisible or fill memory.
const MIN_SCALE: f32 = 0.05;
const MAX_SCALE: f32 = 32.0;
/// One zoom step.
const ZOOM_STEP: f32 = 1.25;
/// Opt-in image autosave groups a burst of turns into one write.
const SAVE_DELAY: std::time::Duration = std::time::Duration::from_secs(5);
/// Checkerboard cell size in window pixels.
const CHECKER_CELL: f32 = 8.0;
/// Lightness gap between the two checkerboard greys; small enough to stay
/// theme-derived, large enough that transparency reads at a glance.
const CHECKER_CONTRAST: f32 = 0.2;

/// What fills the space around and behind the image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum ImageBackground {
  /// The window background from the active theme.
  Theme,
  /// Solid white.
  White,
  /// Solid black.
  Black,
  /// The transparency checkerboard.
  Checkerboard,
}

impl ImageBackground {
  /// The next background a click on the title bar icon selects.
  pub const fn next(self) -> Self {
    match self {
      Self::Checkerboard => Self::White,
      Self::White => Self::Black,
      Self::Black => Self::Theme,
      Self::Theme => Self::Checkerboard,
    }
  }

  /// Label for the menu and the tooltip.
  pub const fn label(self) -> &'static str {
    match self {
      Self::Theme => "Theme",
      Self::White => "White",
      Self::Black => "Black",
      Self::Checkerboard => "Checkerboard",
    }
  }
}

/// How the image is scaled into the viewport.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Zoom {
  /// Scaled to fit, never past its own size.
  Fit,
  /// For a raster, 1.0 is one source pixel per physical screen pixel.
  Scale(f32),
}

/// One image document in its own window.
#[expect(
  clippy::struct_excessive_bools,
  reason = "the view tracks independent save, close, and presentation state"
)]
pub struct ImageView {
  path: PathBuf,
  format: ImageFormat,
  clipboard_output: Option<OutputFormat>,
  /// The bytes the file holds with no transform applied. Every encode starts
  /// here, so turns never stack re-encodings.
  source: std::sync::Arc<Vec<u8>>,
  width: u32,
  height: u32,
  file_size: u64,
  transform: Transform,
  /// The file's transform relative to `source`, including after a draft restore.
  saved_transform: Transform,
  revision: Revision,
  reported_dirty: Option<bool>,
  undo_stack: Vec<Transform>,
  redo_stack: Vec<Transform>,
  /// Confirmation of a successful save or export.
  notice: Option<String>,
  notice_task: Option<Task<()>>,
  /// Clipboard pixels with no file yet; a save has to pick a destination.
  untitled: bool,
  /// The destination picker is open, distinct from the write that follows it.
  save_panel_open: bool,
  session: SessionId,
  disk: Option<Fingerprint>,
  deciding: bool,
  closing: bool,
  close_decided: bool,
  /// Reopened from a recovered draft rather than created in this session.
  restored: bool,
  last_error: Option<String>,
  checkpoint_task: Option<Task<()>>,
  draft_task: Option<Task<()>>,
  autosave_task: Option<Task<()>>,
  save_task: Option<Task<bool>>,
  prompt_task: Option<Task<()>>,
  reload_task: Option<Task<()>>,
  watch_task: Option<Task<()>>,
  #[allow(dead_code, reason = "the handle keeps the platform watcher alive")]
  watch: Option<FileWatch>,
  #[cfg(test)]
  watch_sender: Option<async_channel::Sender<()>>,
  window_handle: gpui_kit::AnyWindowHandle,
  decoded: Option<DocumentImage>,
  identity: Option<DocumentImage>,
  display_scale: f32,
  decode_error: Option<String>,
  decode_task: Option<Task<()>>,
  frame_index: usize,
  paused: bool,
  adjacent_task: Option<Task<()>>,
  copy_task: Option<Task<()>>,
  frame_task: Option<Task<()>>,
  zoom: Zoom,
  pan: Point<Pixels>,
  drag: Option<(Point<Pixels>, Point<Pixels>)>,
  background: ImageBackground,
  background_chosen: bool,
  viewport: Rc<Cell<Option<Bounds<Pixels>>>>,
  theme_picker: Option<gpui_kit::Entity<ThemePicker>>,
  font_picker: Option<gpui_kit::Entity<FontPicker>>,
  nearby_picker: Option<gpui_kit::Entity<NearbyPicker>>,
  export_dialog: Option<gpui_kit::Entity<ExportDialog>>,
  updates: Option<gpui_kit::Entity<UpdateView>>,
  updates_subscription: Option<gpui_kit::Subscription>,
  focus: gpui_kit::FocusHandle,
  #[allow(dead_code, reason = "the subscription keeps the appearance observer alive")]
  appearance_observation: Option<gpui_kit::Subscription>,
  release: Option<gpui_kit::Subscription>,
  #[allow(dead_code, reason = "the subscription keeps the activation observer alive")]
  activation_observation: Option<gpui_kit::Subscription>,
}

impl ImageView {
  /// Open a document. Pixels decoded ahead of the window let the first frame
  /// show the image; `None` decodes in the background instead.
  pub fn open(
    path: PathBuf,
    loaded: LoadedImage,
    decoded: Option<Result<DocumentImage, String>>,
    session: SessionId,
    window: &mut Window,
    cx: &mut Context<Self>,
  ) -> Self {
    let mut view = Self::new(
      path,
      loaded.format,
      loaded.bytes,
      (loaded.width, loaded.height),
      Some(loaded.disk),
      session,
      Transform::IDENTITY,
      window,
      cx,
    );
    match decoded {
      Some(Ok(decoded)) => {
        if view.format == ImageFormat::Svg && view.display_scale > 1.0 {
          cx.drop_image(decoded.render, None);
          view.start_decode(cx);
        } else {
          view.adopt_decoded(decoded, cx);
        }
      },
      Some(Err(error)) => view.decode_error = Some(error),
      None => view.start_decode(cx),
    }
    view.start_watch(window, cx);
    view
  }

  /// Take a decoded image, picking the default background the first time.
  fn adopt_decoded(&mut self, decoded: DocumentImage, cx: &mut Context<Self>) {
    if !self.background_chosen && (decoded.has_alpha || self.format == ImageFormat::Svg) {
      self.background = ImageBackground::Checkerboard;
    }
    if self.format != ImageFormat::Svg {
      let texture = decoded.render.size(0);
      let texture = (
        u32::try_from(texture.width.0).unwrap_or(0),
        u32::try_from(texture.height.0).unwrap_or(0),
      );
      (self.width, self.height) = oriented_size((self.width, self.height), texture);
    }
    self.publish_background(cx.active_window() == Some(self.window_handle), cx);
    self.frame_index = 0;
    self.decode_error = None;
    self.drop_gpu(cx);
    self.identity = Some(decoded.clone());
    self.decoded = Some(decoded);
    if self.transform.is_identity() {
      self.start_animation(cx);
    } else {
      self.present_transform(cx);
    }
  }

  /// Reopen a recovered image draft; the file on disk is not read.
  pub fn restore(draft: Draft, bytes: Vec<u8>, window: &mut Window, cx: &mut Context<Self>) -> Self {
    let image = draft.image.unwrap_or(ImageDraft {
      format: ImageFormat::Png,
      transform: Transform::IDENTITY,
      saved_transform: Transform::IDENTITY,
      clipboard_output: None,
    });
    let size = image_dimensions(&bytes, image.format).unwrap_or((0, 0));
    let mut view = Self::new(
      draft.path.unwrap_or_default(),
      image.format,
      bytes,
      size,
      draft.disk,
      draft.session,
      image.transform,
      window,
      cx,
    );
    view.start_decode(cx);
    view.restored = true;
    view.saved_transform = image.saved_transform;
    view.clipboard_output = image.clipboard_output;
    if !view.transform.same_orientation(view.saved_transform) {
      view.undo_stack.push(view.saved_transform);
    }
    if view.path.as_os_str().is_empty() {
      view.untitled = true;
    } else {
      view.start_watch(window, cx);
    }
    view
  }

  /// Open clipboard PNG bytes as an untitled document.
  pub fn from_clipboard(bytes: Vec<u8>, size: (u32, u32), window: &mut Window, cx: &mut Context<Self>) -> Self {
    let mut view = Self::new(
      PathBuf::new(),
      ImageFormat::Png,
      bytes,
      size,
      None,
      SessionId::new(),
      Transform::IDENTITY,
      window,
      cx,
    );
    // Clipboard pixels live only in this window until they are saved.
    view.untitled = true;
    view.start_decode(cx);
    view.schedule_checkpoint(cx);
    view
  }

  #[expect(clippy::too_many_arguments, reason = "one constructor for opening and restoring")]
  fn new(
    path: PathBuf,
    format: ImageFormat,
    bytes: Vec<u8>,
    size: (u32, u32),
    disk: Option<Fingerprint>,
    session: SessionId,
    transform: Transform,
    window: &mut Window,
    cx: &mut Context<Self>,
  ) -> Self {
    let file_size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let mut view = Self {
      path,
      format,
      clipboard_output: None,
      source: std::sync::Arc::new(bytes),
      width: size.0,
      height: size.1,
      file_size,
      transform,
      saved_transform: Transform::IDENTITY,
      revision: Revision::INITIAL,
      reported_dirty: None,
      undo_stack: Vec::new(),
      redo_stack: Vec::new(),
      notice: None,
      notice_task: None,
      untitled: false,
      save_panel_open: false,
      session,
      disk,
      deciding: false,
      closing: false,
      close_decided: false,
      last_error: None,
      checkpoint_task: None,
      draft_task: None,
      autosave_task: None,
      save_task: None,
      prompt_task: None,
      reload_task: None,
      watch_task: None,
      watch: None,
      #[cfg(test)]
      watch_sender: None,
      window_handle: window.window_handle(),
      decoded: None,
      identity: None,
      display_scale: svg::clamp_display_scale(window.scale_factor()),
      decode_error: None,
      decode_task: None,
      frame_index: 0,
      paused: cx.reduce_motion(),
      adjacent_task: None,
      copy_task: None,
      frame_task: None,
      zoom: Zoom::Fit,
      pan: Point::default(),
      drag: None,
      background: ImageBackground::Theme,
      background_chosen: false,
      viewport: Rc::default(),
      theme_picker: None,
      font_picker: None,
      nearby_picker: None,
      export_dialog: None,
      updates: None,
      updates_subscription: None,
      focus: cx.focus_handle(),
      appearance_observation: Some(crate::theme::observe_appearance(window)),
      release: None,
      activation_observation: None,
      restored: false,
    };
    window.focus(&view.focus, cx);
    Self::install_close_guard(window, cx);
    view.release = Some(cx.on_release(Self::drop_gpu));
    view.activation_observation = Some(cx.observe_window_activation(window, |view, window, cx| {
      view.publish_background(window.is_window_active(), cx);
    }));
    view.publish_background(window.is_window_active(), cx);
    view
  }

  /// The document title: the file name, or `Untitled` before it has one.
  pub fn title(&self) -> String {
    self
      .path
      .file_name()
      .map_or_else(|| "Untitled".to_owned(), |name| name.to_string_lossy().into_owned())
  }

  /// What the Discard button of the close prompt does, in words.
  const fn discard_detail(&self) -> &'static str {
    if self.restored {
      "Discard removes the recovered draft as well."
    } else {
      "Your changes will be lost if you don't save them."
    }
  }

  pub(crate) fn path(&self) -> &Path {
    &self.path
  }

  /// Run the dirty-close prompt if needed, then `on_ready`. Cancel leaves the image.
  pub(crate) fn confirm_leave(
    &mut self,
    window: &mut Window,
    cx: &mut Context<Self>,
    on_ready: impl FnOnce(&mut Window, &mut App) + 'static,
  ) {
    if self.closing || self.deciding {
      return;
    }
    if !self.is_dirty() && self.save_task.is_none() {
      self.end_session_without_draft(cx);
      on_ready(window, cx);
      return;
    }
    let decision = self.decide_leave(window, cx);
    cx.spawn_in(window, async move |view, cx| {
      if decision.await {
        let _ = view.update_in(cx, |view, window, cx| {
          view.end_session_without_draft(cx);
          on_ready(window, cx);
        });
      }
    })
    .detach();
  }

  fn end_session_without_draft(&mut self, cx: &mut Context<Self>) {
    self.autosave_task = None;
    if self.is_dirty() || self.restored {
      self.remove_draft(cx);
    }
    if let Some(cleanup) = self.draft_task.take() {
      cx.update_default_global::<PendingCleanups, _>(|pending, _| pending.0.push(cleanup));
    }
  }

  /// The left half of the status bar.
  pub fn status_text(&self) -> String {
    let (width, height) = self.transform.apply_to_size(self.width, self.height);
    let label = self.clipboard_output.map_or_else(|| self.format.label(), OutputFormat::label);
    let mut text = format!("{width} x {height} · {label} · {}", format_size(self.file_size));
    if let Some(decoded) = &self.decoded {
      let frames = decoded.render.frame_count();
      if frames > 1 {
        use std::fmt::Write as _;
        let _ = write!(text, " · {frames} frames");
      }
    }
    text
  }

  /// Whether the window holds a change the file does not have.
  pub const fn is_dirty(&self) -> bool {
    self.untitled || !self.transform.same_orientation(self.saved_transform)
  }

  /// The size of the bytes this window holds.
  #[cfg(test)]
  pub(crate) fn byte_len(&self) -> usize {
    self.source.len()
  }

  fn save_restriction(&self) -> Option<&str> {
    if self.transform.is_identity() {
      return None;
    }
    self.decoded.as_ref()?.save_restriction.as_deref()
  }

  /// Keep Export instructions visible for as long as the turn needs them.
  pub fn notice(&self) -> Option<String> {
    self.notice.clone().or_else(|| {
      let reason = self.save_restriction()?;
      let shortcut = if cfg!(target_os = "macos") {
        "Cmd+Shift+S"
      } else {
        "Ctrl+Shift+S"
      };
      Some(format!("{reason} ({shortcut})"))
    })
  }

  /// The failure to report in the status bar.
  pub fn last_error(&self) -> Option<&str> {
    self.last_error.as_deref()
  }

  /// Whether this view already settled its close decision, for the quit gate.
  pub const fn close_decided(&self) -> bool {
    self.close_decided
  }

  /// Mark the window as quitting; returns whether it was already closing.
  pub const fn begin_quit(&mut self) -> bool {
    let already_closing = self.closing;
    self.closing = true;
    already_closing
  }

  /// Reopen the window when the quit gate could not flush this draft.
  pub const fn abort_quit(&mut self) {
    self.closing = false;
    self.close_decided = false;
  }

  /// Write the draft now, so quitting cannot lose an unsaved rotation.
  pub fn flush_checkpoint(&mut self, cx: &Context<Self>) -> Task<Result<(), String>> {
    self.checkpoint_task = None;
    self.autosave_task = None;
    let Some(work) = self.checkpoint_work(cx) else {
      return Task::ready(Ok(()));
    };
    self.run_draft(work, cx)
  }

  /// Wait for outstanding file and recovery operations.
  pub fn chain_drained(&mut self, cx: &Context<Self>) -> Task<()> {
    let save = self.save_task.take();
    let draft = self.draft_task.take();
    cx.spawn(async move |_, _| {
      if let Some(save) = save {
        save.await;
      }
      if let Some(draft) = draft {
        draft.await;
      }
    })
  }

  /// The zoom readout, once the image has been decoded and measured.
  pub fn zoom_percent(&self) -> Option<u32> {
    let scale = self.scale()?;
    Some(percent(scale))
  }

  /// What currently fills the space behind the image.
  pub const fn background(&self) -> ImageBackground {
    self.background
  }

  /// The decode failure to show in place of the image.
  pub fn decode_error(&self) -> Option<&str> {
    self.decode_error.as_deref()
  }

  /// Replace the background and remember that the choice was deliberate.
  pub fn set_background(&mut self, background: ImageBackground, cx: &mut Context<Self>) {
    self.clear_message();
    self.background = background;
    self.background_chosen = true;
    self.publish_background(cx.active_window() == Some(self.window_handle), cx);
    cx.notify();
  }

  /// Tell the menu bar what this window shows, when it is the frontmost one.
  fn publish_background(&self, active: bool, cx: &mut App) {
    if active {
      crate::menus::set_active_image_background(self.background, cx);
    }
  }

  fn base_dir(&self) -> Option<PathBuf> {
    self
      .path
      .parent()
      .filter(|dir| !dir.as_os_str().is_empty())
      .map(Path::to_path_buf)
  }

  /// Decode (or re-decode after a reload) on a background thread. Display
  /// transforms reuse the identity bitmap instead of reading the file again.
  fn start_decode(&mut self, cx: &Context<Self>) {
    let handle = self.window_handle;
    let bytes = std::sync::Arc::clone(&self.source);
    let format = self.format;
    let base_dir = self.base_dir();
    let display_scale = self.display_scale;
    self.decode_task = Some(cx.spawn(async move |view, cx| {
      let result = cx
        .background_spawn(async move {
          if format == ImageFormat::Svg {
            svg::decode_document_at(&bytes, Transform::IDENTITY, base_dir.as_deref(), display_scale)
          } else {
            image_decode::decode_document(&bytes, format, Transform::IDENTITY)
          }
        })
        .await;
      let _ = view.update(cx, |view, cx| {
        match result {
          Ok(decoded) => view.adopt_decoded(decoded, cx),
          Err(error) => {
            tracing::error!(%error, path = %view.path.display(), "image decode failed");
            view.drop_gpu(cx);
            view.decode_error = Some(error);
          },
        }
        cx.notify();
      });
      refresh(handle, cx);
    }));
  }

  fn present_transform(&mut self, cx: &mut Context<Self>) {
    let Some(identity) = self.identity.clone() else {
      self.start_decode(cx);
      return;
    };
    let next = image_decode::apply_transform(&identity, self.transform);
    self.replace_decoded(next, cx);
    self.start_animation(cx);
  }

  fn replace_decoded(&mut self, next: DocumentImage, cx: &mut gpui_kit::App) {
    if let Some(previous) = self.decoded.take()
      && !std::sync::Arc::ptr_eq(&previous.render, &next.render)
    {
      cx.drop_image(previous.render, None);
    }
    self.decoded = Some(next);
  }

  fn drop_gpu(&mut self, cx: &mut gpui_kit::App) {
    let decoded = self.decoded.take();
    let identity = self.identity.take();
    match (decoded, identity) {
      (Some(decoded), Some(identity)) if std::sync::Arc::ptr_eq(&decoded.render, &identity.render) => {
        cx.drop_image(decoded.render, None);
      },
      (decoded, identity) => {
        if let Some(decoded) = decoded {
          cx.drop_image(decoded.render, None);
        }
        if let Some(identity) = identity {
          cx.drop_image(identity.render, None);
        }
      },
    }
  }

  /// Cycle animation frames at the delays the file declares.
  fn start_animation(&mut self, cx: &Context<Self>) {
    self.frame_task = None;
    let handle = self.window_handle;
    let Some(decoded) = &self.decoded else { return };
    let count = decoded.render.frame_count();
    if self.paused || count < 2 {
      return;
    }
    self.frame_task = Some(cx.spawn(async move |view, cx| {
      loop {
        let delay = view
          .read_with(cx, |view, _| {
            view.decoded.as_ref().map(|decoded| {
              let (numerator, denominator) = decoded.render.delay(view.frame_index).numer_denom_ms();
              std::time::Duration::from_millis((u64::from(numerator) / u64::from(denominator.max(1))).max(20))
            })
          })
          .ok()
          .flatten();
        let Some(delay) = delay else { return };
        cx.background_executor().timer(delay).await;
        if view
          .update(cx, |view, cx| {
            view.frame_index = (view.frame_index + 1) % count;
            cx.notify();
          })
          .is_err()
        {
          return;
        }
        refresh(handle, cx);
      }
    }));
  }

  fn animated(&self) -> bool {
    self.decoded.as_ref().is_some_and(|image| image.render.frame_count() > 1)
  }

  fn toggle_animation(&mut self, _: &ToggleAnimation, _window: &mut Window, cx: &mut Context<Self>) {
    self.clear_message();
    self.paused = !self.paused;
    self.start_animation(cx);
    cx.notify();
  }

  /// Capture the displayed animation frame at the instant of Copy, including
  /// edits but not the zoom, background or window chrome.
  fn copy(&mut self, _: &Copy, _window: &mut Window, cx: &mut Context<Self>) {
    let Some(decoded) = &self.decoded else { return };
    let render = std::sync::Arc::clone(&decoded.render);
    let frame = self.frame_index;
    self.clear_message();
    let handle = self.window_handle;
    self.copy_task = Some(cx.spawn(async move |view, cx| {
      let result = cx
        .background_spawn(async move {
          use image::ImageEncoder as _;
          let size = render.size(frame);
          let mut rgba = render.as_bytes(frame).ok_or("The image frame is unavailable")?.to_vec();
          for [blue, _, red, _] in rgba.as_chunks_mut::<4>().0 {
            std::mem::swap(blue, red);
          }
          let mut png = Vec::new();
          image::codecs::png::PngEncoder::new(&mut png)
            .write_image(
              &rgba,
              u32::try_from(size.width.0).map_err(|error| error.to_string())?,
              u32::try_from(size.height.0).map_err(|error| error.to_string())?,
              image::ExtendedColorType::Rgba8,
            )
            .map_err(|error| error.to_string())?;
          Ok::<_, String>(gpui_kit::Image::from_bytes(gpui_kit::ImageFormat::Png, png))
        })
        .await;
      let _ = view.update(cx, |view, cx| {
        match result {
          Ok(image) => {
            cx.write_to_clipboard(image.into());
            view.announce("Copied".to_owned(), cx);
          },
          Err(error) => view.last_error = Some(format!("Could not copy: {error}")),
        }
        cx.notify();
      });
      refresh(handle, cx);
    }));
  }

  /// Apply a rotation or flip as one undoable edit.
  fn apply_transform(&mut self, next: Transform, window: &Window, cx: &mut Context<Self>) {
    if self.closing || self.deciding || self.export_dialog.is_some() || next == self.transform {
      return;
    }
    self.undo_stack.push(self.transform);
    self.redo_stack.clear();
    self.settle_transform(next, window, cx);
  }

  fn settle_transform(&mut self, next: Transform, window: &Window, cx: &mut Context<Self>) {
    self.revision = self.revision.next();
    self.clear_message();
    self.transform = next;
    self.present_transform(cx);
    self.autosave_task = None;
    if self.is_dirty() {
      self.schedule_checkpoint(cx);
      self.schedule_autosave(window, cx);
    } else {
      self.on_disk_change(cx);
      self.remove_draft(cx);
    }
    cx.notify();
  }

  /// Step back through the rotations and flips applied in this window.
  fn undo(&mut self, _: &Undo, window: &mut Window, cx: &mut Context<Self>) {
    if self.closing || self.deciding || self.export_dialog.is_some() {
      return;
    }
    let Some(previous) = self.undo_stack.pop() else {
      return;
    };
    self.redo_stack.push(self.transform);
    self.settle_transform(previous, window, cx);
  }

  /// Step forward again after an undo.
  fn redo(&mut self, _: &Redo, window: &mut Window, cx: &mut Context<Self>) {
    if self.closing || self.deciding || self.export_dialog.is_some() {
      return;
    }
    let Some(next) = self.redo_stack.pop() else {
      return;
    };
    self.undo_stack.push(self.transform);
    self.settle_transform(next, window, cx);
  }

  fn rotate_left(&mut self, _: &RotateLeft, window: &mut Window, cx: &mut Context<Self>) {
    self.apply_transform(self.transform.rotate_ccw(), window, cx);
  }

  fn rotate_right(&mut self, _: &RotateRight, window: &mut Window, cx: &mut Context<Self>) {
    self.apply_transform(self.transform.rotate_cw(), window, cx);
  }

  fn flip_horizontal(&mut self, _: &FlipHorizontal, window: &mut Window, cx: &mut Context<Self>) {
    self.apply_transform(self.transform.flip_horizontal(), window, cx);
  }

  fn flip_vertical(&mut self, _: &FlipVertical, window: &mut Window, cx: &mut Context<Self>) {
    self.apply_transform(self.transform.flip_vertical(), window, cx);
  }

  fn schedule_autosave(&mut self, window: &Window, cx: &Context<Self>) {
    if self.untitled || self.save_restriction().is_some() || !cx.global::<AppSettings>().0.autosave {
      return;
    }
    self.autosave_task = Some(cx.spawn_in(window, async move |view, cx| {
      cx.background_executor().timer(SAVE_DELAY).await;
      let _ = view.update_in(cx, |view, window, cx| {
        if cx.global::<AppSettings>().0.autosave && view.save_restriction().is_none() {
          view.save(&Save, window, cx);
        }
      });
    }));
  }

  fn save(&mut self, _: &Save, window: &mut Window, cx: &mut Context<Self>) {
    if self.save_panel_open {
      self.announce(crate::window::SAVE_PANEL_OPEN.to_owned(), cx);
      cx.notify();
      return;
    }
    if self.closing || self.deciding || !self.is_dirty() || self.save_task.is_some() {
      return;
    }
    self.save_task = self.write(window, cx);
  }

  fn save_panel_closed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    self.save_panel_open = false;
    if self.notice.as_deref() == Some(crate::window::SAVE_PANEL_OPEN) {
      self.notice = None;
      self.notice_task = None;
      cx.notify();
    }
    self.refocus(window, cx);
  }

  /// Save the captured transform, never re-encoding an earlier save. A path
  /// chosen for a clipboard document belongs to it only after the write lands.
  fn write(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<Task<bool>> {
    self.autosave_task = None;
    self.clear_message();
    if self.save_restriction().is_some() {
      self.open_export(&Export, window, cx);
      return None;
    }
    let prompt = self.untitled.then(|| {
      self.save_panel_open = true;
      let directory = dirs::picture_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."));
      cx.prompt_for_new_path(&directory, Some("Untitled.png"))
    });
    let source = std::sync::Arc::clone(&self.source);
    let (format, transform, revision) = (self.format, self.transform, self.revision);
    let (path, disk) = (self.path.clone(), self.disk);
    let output = self.clipboard_output;
    let size = transform.apply_to_size(self.width, self.height);
    Some(cx.spawn_in(window, async move |view, cx| {
      let result = async {
        let (path, output, corrected) = if let Some(prompt) = prompt {
          let answer = prompt.await;
          let _ = view.update_in(cx, Self::save_panel_closed);
          match answer {
            Ok(Ok(Some(path))) => match format_for_path(&path) {
              Some(OutputFormat::Png) => (path, None, false),
              Some(format) => (path, Some(format), false),
              None => (path.with_added_extension("png"), None, true),
            },
            Ok(Ok(None)) | Err(_) => return Ok(None),
            Ok(Err(error)) => return Err(format!("Save As failed: {error}")),
          }
        } else {
          (path, output, false)
        };
        cx.background_spawn(async move {
          if corrected && path.exists() {
            return Err(format!("{} already exists. Choose a different name.", path.display()));
          }
          let bytes = save_pixels(&source, format, output, transform, size)?;
          if let Some(expected) = disk
            && Fingerprint::of(&path).ok() != Some(expected)
          {
            return Err("The file changed on disk. Use Export to save a copy.".to_owned());
          }
          let saved = save_bytes(&path, revision, &bytes).map_err(|error| match error {
            openit_core::Error::Write { source, .. } => format!("Could not save: {source}"),
            other => other.to_string(),
          })?;
          Ok(Some((path, output, bytes.len(), saved)))
        })
        .await
      }
      .await;
      view
        .update_in(cx, |view, window, cx| {
          view.save_task = None;
          cx.notify();
          window.refresh();
          match result {
            Ok(Some((path, output, len, saved))) => {
              if view.untitled {
                view.path = path;
                view.clipboard_output = output;
                view.untitled = false;
                view.reported_dirty = None;
                view.start_watch(window, cx);
                crate::app_state::record_recent(&view.path, cx);
              }
              view.file_size = u64::try_from(len).unwrap_or(u64::MAX);
              view.disk = Some(saved.fingerprint);
              view.saved_transform = transform;
              view.restored = false;
              if view.is_dirty() {
                view.schedule_checkpoint(cx);
                view.schedule_autosave(window, cx);
              } else {
                view.remove_draft(cx);
                view.announce("Saved".to_owned(), cx);
              }
              true
            },
            Ok(None) => false,
            Err(error) => {
              tracing::error!(%error, "image save failed");
              view.last_error = Some(error);
              false
            },
          }
        })
        .unwrap_or(false)
    }))
  }

  fn clear_message(&mut self) {
    self.last_error = None;
    self.notice = None;
    self.notice_task = None;
  }

  /// Show a message in the status bar, then let it fade.
  fn announce(&mut self, message: String, cx: &Context<Self>) {
    self.notice = Some(message);
    let handle = self.window_handle;
    self.notice_task = Some(cx.spawn(async move |view, cx| {
      cx.background_executor().timer(crate::window::SAVED_NOTICE).await;
      let _ = view.update(cx, |view, cx| {
        view.notice = None;
        cx.notify();
      });
      refresh(handle, cx);
    }));
  }

  /// Open the export dialog for the image as it is shown.
  fn open_export(&mut self, _: &Export, window: &mut Window, cx: &mut Context<Self>) {
    if self.export_dialog.is_some() || self.decoded.is_none() {
      return;
    }
    self.clear_message();
    self.dismiss_updates();
    let (width, height) = self.transform.apply_to_size(self.width, self.height);
    let has_alpha = self.decoded.as_ref().is_some_and(|decoded| decoded.has_alpha);
    let stem = self
      .path
      .file_stem()
      .map_or_else(|| "Untitled".to_owned(), |stem| stem.to_string_lossy().into_owned());
    let has_icc = self.decoded.as_ref().is_some_and(|decoded| decoded.has_icc);
    let dialog = cx.new(|cx| ExportDialog::new((width, height), has_alpha, &stem, window, cx).with_profile(has_icc));
    cx.subscribe_in(&dialog, window, |view, dialog, event: &ExportEvent, window, cx| match event {
      ExportEvent::Confirm => view.run_export(dialog.clone(), window, cx),
      ExportEvent::Close => view.close_export(window, cx),
    })
    .detach();
    self.export_dialog = Some(dialog);
    cx.notify();
  }

  /// Drop the export dialog and hand the keyboard back to the image, so the
  /// shortcuts work again whichever control had focus.
  fn close_export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    self.export_dialog = None;
    self.refocus(window, cx);
    cx.notify();
  }

  /// Put keyboard focus back on the image surface.
  fn refocus(&self, window: &mut Window, cx: &mut Context<Self>) {
    window.focus(&self.focus, cx);
  }

  /// Ask where to write, then encode off the UI thread.
  #[expect(
    clippy::needless_pass_by_ref_mut,
    reason = "GPUI takes the window and context mutably to spawn the prompt"
  )]
  fn run_export(&mut self, dialog: gpui_kit::Entity<ExportDialog>, window: &mut Window, cx: &mut Context<Self>) {
    let directory = self
      .path
      .parent()
      .filter(|parent| !parent.as_os_str().is_empty())
      .map(Path::to_path_buf)
      .or_else(dirs::picture_dir)
      .or_else(dirs::home_dir)
      .unwrap_or_else(|| PathBuf::from("."));
    let prompt = cx.prompt_for_new_path(&directory, Some(&dialog.read(cx).suggested_name()));
    let source = self.path.clone();
    let bytes = std::sync::Arc::clone(&self.source);
    let format = self.format;
    let transform = self.transform;
    let base_dir = self.base_dir();
    self.prompt_task = Some(cx.spawn_in(window, async move |view, cx| {
      let target = match prompt.await {
        Ok(Ok(Some(target))) => target,
        answer => {
          let error = answer
            .ok()
            .and_then(Result::err)
            .map(|error| format!("Could not choose a file: {error}"));
          let _ = view.update_in(cx, |_, window, cx| {
            dialog.update(cx, |dialog, cx| dialog.resume(error, window, cx));
          });
          return;
        },
      };
      let Ok((destination, options)) =
        view.update(cx, |_, cx| dialog.update(cx, |dialog, cx| dialog.destination(&target, cx)))
      else {
        return;
      };
      let result = cx
        .background_spawn(async move {
          if destination == source
            || (!source.as_os_str().is_empty()
              && destination
                .canonicalize()
                .is_ok_and(|path| source.canonicalize().is_ok_and(|original| original == path)))
          {
            return Err("Choose a different name to keep the original image.".to_owned());
          }
          if destination != target && destination.exists() {
            return Err(format!("{} already exists. Choose a different name.", destination.display()));
          }
          let encoded = encode_export(&bytes, format, transform, base_dir.as_deref(), &options)?;
          save_bytes(&destination, Revision::INITIAL.next(), &encoded).map_err(|error| error.to_string())?;
          Ok(destination)
        })
        .await;
      let _ = view.update_in(cx, |view, window, cx| {
        match result {
          Ok(path) => {
            view.close_export(window, cx);
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            view.announce(format!("Exported {name}"), cx);
          },
          Err(error) => {
            tracing::error!(%error, "export failed");
            dialog.update(cx, |dialog, cx| {
              dialog.resume(Some(format!("Export failed: {error}")), window, cx);
            });
          },
        }
        cx.notify();
        window.refresh();
      });
    }));
  }

  /// The work one checkpoint performs, or `None` when there is nothing to keep.
  fn checkpoint_work(&self, cx: &Context<Self>) -> Option<CheckpointWork> {
    if !self.is_dirty() {
      return None;
    }
    let store = cx.try_global::<Recovery>().and_then(|recovery| recovery.0.clone())?;
    let draft = Draft {
      session: self.session,
      path: (!self.path.as_os_str().is_empty()).then(|| self.path.clone()),
      disk: self.disk,
      text: String::new(),
      cursor: 0,
      image: Some(ImageDraft {
        format: self.format,
        transform: self.transform,
        saved_transform: self.saved_transform,
        clipboard_output: self.clipboard_output,
      }),
      schema: None,
    };
    let bytes = std::sync::Arc::clone(&self.source);
    Some(Box::new(move || {
      store.write_blob(draft.session, &bytes).map_err(|error| error.to_string())?;
      store.checkpoint(&draft).map_err(|error| error.to_string())
    }))
  }

  /// Write a draft after the usual pause.
  fn schedule_checkpoint(&mut self, cx: &Context<Self>) {
    if self.closing {
      return;
    }
    self.checkpoint_task = Some(cx.spawn(async move |view, cx| {
      cx.background_executor().timer(CHECKPOINT_DELAY).await;
      let _ = view.update(cx, |view, cx| {
        if let Some(work) = view.checkpoint_work(cx) {
          view.queue_draft(work, cx);
        }
      });
    }));
  }

  /// Never let a slower checkpoint recreate a discarded or saved draft.
  fn run_draft(&mut self, work: CheckpointWork, cx: &Context<Self>) -> Task<Result<(), String>> {
    let previous = self.draft_task.take();
    cx.spawn(async move |_, cx| {
      if let Some(previous) = previous {
        previous.await;
      }
      cx.background_spawn(async move { work() }).await
    })
  }

  fn queue_draft(&mut self, work: CheckpointWork, cx: &Context<Self>) {
    let task = self.run_draft(work, cx);
    let handle = self.window_handle;
    self.draft_task = Some(cx.spawn(async move |view, cx| {
      if let Err(error) = task.await {
        tracing::error!(%error, "image draft failed");
        let _ = view.update(cx, |view, cx| {
          view.last_error = Some(format!("Draft update failed: {error}"));
          cx.notify();
        });
        refresh(handle, cx);
      }
    }));
  }

  fn remove_draft(&mut self, cx: &Context<Self>) {
    self.checkpoint_task = None;
    let Some(store) = cx.try_global::<Recovery>().and_then(|recovery| recovery.0.clone()) else {
      return;
    };
    let session = self.session;
    self.queue_draft(Box::new(move || store.remove(session).map_err(|error| error.to_string())), cx);
  }

  /// Ask before dropping an unsaved rotation, then close.
  fn request_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    self.request_close_decision(window, cx).detach();
  }

  /// Whether the window holds an image the user has not yet decided to save or drop.
  pub const fn needs_close_decision(&self) -> bool {
    (self.is_dirty() || self.save_task.is_some() || self.deciding) && !self.closing
  }

  /// Closing, quitting and switching files all wait for the same decision.
  pub(crate) fn request_close_decision(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Task<bool> {
    if self.closing {
      return Task::ready(true);
    }
    if self.deciding {
      return Task::ready(false);
    }
    let decision = self.decide_leave(window, cx);
    cx.spawn(async move |view, cx| decision.await && view.update(cx, Self::finish_close).is_ok())
  }

  fn decide_leave(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Task<bool> {
    self.deciding = true;
    self.autosave_task = None;
    let answer = if let Some(save) = self.save_task.take() {
      cx.spawn_in(window, async move |view, cx| {
        if !save.await {
          return false;
        }
        match view.update_in(cx, Self::ask_to_save) {
          Ok(answer) => answer.await,
          Err(_) => false,
        }
      })
    } else {
      self.ask_to_save(window, cx)
    };
    cx.spawn(async move |view, cx| {
      let proceed = answer.await;
      let _ = view.update(cx, |view, _| view.deciding = false);
      proceed
    })
  }

  fn ask_to_save(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Task<bool> {
    if !self.is_dirty() {
      return Task::ready(true);
    }
    let answer = window.prompt(
      gpui_kit::PromptLevel::Warning,
      &format!("Save changes to {}?", self.title()),
      Some(self.discard_detail()),
      &["Save", "Discard", "Cancel"],
      cx,
    );
    cx.spawn_in(window, async move |view, cx| match answer.await {
      Ok(0) => match view.update_in(cx, Self::write) {
        Ok(Some(saved)) => saved.await,
        Ok(None) | Err(_) => false,
      },
      Ok(1) => true,
      _ => false,
    })
  }

  /// Close the window once the draft decision is settled.
  fn finish_close(&mut self, cx: &mut Context<Self>) {
    self.closing = true;
    self.close_decided = true;
    self.end_session_without_draft(cx);
    self.reload_task = None;
    let handle = self.window_handle;
    let cleanup = cx.spawn(async move |_, cx| {
      let _ = cx.update_window(handle, |_, window, _| window.remove_window());
    });
    cx.update_default_global::<PendingCleanups, _>(|pending, _| pending.0.push(cleanup));
  }

  fn close(&mut self, _: &CloseWindow, window: &mut Window, cx: &mut Context<Self>) {
    self.request_close(window, cx);
  }

  /// A window close from the platform runs the same prompt.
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

  /// Watch the source file so a clean document follows edits made elsewhere.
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
        if view.update(cx, Self::on_disk_change).is_err() {
          break;
        }
      }
    }));
  }

  /// Reload a clean document after the file changed underneath it.
  fn on_disk_change(&mut self, cx: &mut Context<Self>) {
    if self.closing || self.is_dirty() || self.save_task.is_some() || self.untitled {
      return;
    }
    let path = self.path.clone();
    let disk = self.disk;
    let revision = self.revision;
    self.reload_task = Some(cx.spawn(async move |view, cx| {
      let result = cx
        .background_spawn(async move {
          if Fingerprint::of(&path).ok() == disk {
            return None;
          }
          Some(load_image(&path))
        })
        .await;
      let Some(result) = result else { return };
      let _ = view.update(cx, |view, cx| {
        match result {
          Ok(loaded) => {
            if view.closing || view.is_dirty() || view.revision != revision || view.disk != disk {
              return;
            }
            if view.export_dialog.take().is_some() {
              let _ = view.window_handle.update(cx, |_, window, cx| window.focus(&view.focus, cx));
            }
            view.file_size = u64::try_from(loaded.bytes.len()).unwrap_or(u64::MAX);
            view.source = std::sync::Arc::new(loaded.bytes);
            view.format = loaded.format;
            view.clipboard_output = None;
            view.width = loaded.width;
            view.height = loaded.height;
            view.disk = Some(loaded.disk);
            view.transform = Transform::IDENTITY;
            view.saved_transform = Transform::IDENTITY;
            view.undo_stack.clear();
            view.redo_stack.clear();
            view.drop_gpu(cx);
            view.start_decode(cx);
          },
          Err(error) => tracing::warn!(%error, "reload after an external change failed"),
        }
        cx.notify();
      });
    }));
  }

  /// Drive the watch pump from a test without a platform watcher.
  #[cfg(test)]
  pub(crate) fn notify_disk_change_for_test(&mut self, cx: &mut Context<Self>) {
    Self::on_disk_change(self, cx);
  }

  /// The original dimensions determine the percentage, even when the GPU
  /// receives a smaller texture. SVG dimensions are logical units.
  fn base_size(&self) -> Option<Size<Pixels>> {
    let (width, height) = self.transform.apply_to_size(self.width, self.height);
    if width == 0 || height == 0 {
      return None;
    }
    let density = if self.format == ImageFormat::Svg {
      1.
    } else {
      self.display_scale
    };
    Some(size(
      px(pixels_from_u32(width) / density),
      px(pixels_from_u32(height) / density),
    ))
  }

  /// The scale in effect, resolving `Fit` against the current viewport.
  fn scale(&self) -> Option<f32> {
    let base = self.base_size()?;
    Some(self.zoom.resolve(base, self.viewport.get()?.size))
  }

  fn pannable(&self) -> bool {
    self
      .viewport
      .get()
      .zip(self.drawn_size())
      .is_some_and(|(viewport, drawn)| drawn.width > viewport.size.width || drawn.height > viewport.size.height)
  }

  fn horizontal_arrow(&mut self, forward: bool, cx: &mut Context<Self>) {
    if self.pannable() {
      self.pan_by(gpui_kit::point(px(if forward { -48. } else { 48. }), px(0.)), cx);
      return;
    }
    if self.untitled || self.deciding || self.closing {
      return;
    }
    self.clear_message();
    let path = self.path.clone();
    let window_handle = self.window_handle;
    self.adjacent_task = Some(cx.spawn(async move |view, cx| {
      let next = cx
        .background_spawn(async move {
          let mut candidates = openit_core::browse::adjacent_images(&path, forward)?;
          Ok::<_, openit_core::Error>(candidates.find_map(|candidate| {
            let loaded = load_image(&candidate).ok()?;
            let decoded = crate::window::decode_for(&loaded, candidate.parent()).ok()?;
            Some((candidate, loaded, decoded))
          }))
        })
        .await;
      match next {
        Ok(Some((path, loaded, decoded))) => {
          cx.update(|cx| crate::window::show_adjacent_image(path, loaded, decoded, window_handle, cx));
        },
        result => {
          let _ = view.update(cx, |view, cx| {
            if let Err(error) = result {
              view.last_error = Some(error.to_string());
            } else {
              view.announce(if forward { "Last image" } else { "First image" }.to_owned(), cx);
            }
            cx.notify();
          });
        },
      }
    }));
  }

  /// The size the image occupies on screen at the scale in effect.
  fn drawn_size(&self) -> Option<Size<Pixels>> {
    let texture = self.base_size()?;
    let scale = self.scale()?;
    Some(size(texture.width * scale, texture.height * scale))
  }

  /// The pan in effect, never past the edges of the image.
  pub fn pan(&self) -> Point<Pixels> {
    match (self.viewport.get(), self.drawn_size()) {
      (Some(viewport), Some(drawn)) => clamp_pan(self.pan, viewport.size, drawn),
      _ => self.pan,
    }
  }

  /// Move the image by `delta`, stopping at its edges.
  pub fn pan_by(&mut self, delta: Point<Pixels>, cx: &mut Context<Self>) {
    self.clear_message();
    let pan = self.pan();
    self.set_pan(Point { x: pan.x + delta.x, y: pan.y + delta.y }, cx);
  }

  /// Move the image to `pan`, stopping at its edges.
  fn set_pan(&mut self, pan: Point<Pixels>, cx: &mut Context<Self>) {
    self.pan = match (self.viewport.get(), self.drawn_size()) {
      (Some(viewport), Some(drawn)) => clamp_pan(pan, viewport.size, drawn),
      _ => pan,
    };
    cx.notify();
  }

  fn set_scale(&mut self, scale: f32, anchor: Option<Point<Pixels>>, cx: &mut Context<Self>) {
    let Some(previous) = self.scale() else { return };
    let Some(viewport) = self.viewport.get() else {
      return;
    };
    self.clear_message();
    let scale = scale.clamp(MIN_SCALE.min(previous), MAX_SCALE);
    let center = viewport.center();
    let anchor = anchor.unwrap_or(center);
    let pan = self.pan();
    let delta = scale / previous - 1.;
    let offset = Point {
      x: pan.x + (center.x + pan.x - anchor.x) * delta,
      y: pan.y + (center.y + pan.y - anchor.y) * delta,
    };
    self.zoom = Zoom::Scale(scale);
    self.set_pan(offset, cx);
  }

  fn zoom_in(&mut self, _: &ZoomIn, _window: &mut Window, cx: &mut Context<Self>) {
    if let Some(scale) = self.scale() {
      self.set_scale(crate::zoom::step(scale, ZOOM_STEP), None, cx);
    }
  }

  fn zoom_out(&mut self, _: &ZoomOut, _window: &mut Window, cx: &mut Context<Self>) {
    if let Some(scale) = self.scale() {
      self.set_scale(crate::zoom::step(scale, 1. / ZOOM_STEP), None, cx);
    }
  }

  fn zoom_to_fit(&mut self, _: &ZoomToFit, _window: &mut Window, cx: &mut Context<Self>) {
    self.clear_message();
    self.zoom = Zoom::Fit;
    self.pan = Point::default();
    cx.notify();
  }

  fn actual_size(&mut self, _: &ActualSize, _window: &mut Window, cx: &mut Context<Self>) {
    self.set_scale(1.0, None, cx);
  }

  fn cycle_background(&mut self, _: &CycleBackground, _window: &mut Window, cx: &mut Context<Self>) {
    self.set_background(self.background.next(), cx);
  }

  #[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "GPUI action handlers take the action by reference"
  )]
  fn choose_background(&mut self, action: &SetImageBackground, _window: &mut Window, cx: &mut Context<Self>) {
    let background = action.background;
    self.set_background(background, cx);
  }

  fn open_theme_picker(&mut self, _: &ColorTheme, window: &mut Window, cx: &mut Context<Self>) {
    self.clear_message();
    self.dismiss_updates();
    if let Some(picker) = self.font_picker.take() {
      picker.update(cx, |picker, cx| picker.finish(window, cx));
    }
    let picker = cx.new(|cx| ThemePicker::new(window, cx));
    cx.subscribe_in(&picker, window, |view, _, event: &ThemePickerEvent, window, cx| {
      if matches!(event, ThemePickerEvent::Close) {
        view.theme_picker = None;
        view.refocus(window, cx);
        cx.notify();
      }
    })
    .detach();
    self.theme_picker = Some(picker);
    cx.notify();
  }

  fn open_ui_font_picker(&mut self, _: &UiFont, window: &mut Window, cx: &mut Context<Self>) {
    self.open_font_picker(FontSlot::Ui, window, cx);
  }

  fn open_code_font_picker(&mut self, _: &CodeFont, window: &mut Window, cx: &mut Context<Self>) {
    self.open_font_picker(FontSlot::Code, window, cx);
  }

  fn open_font_picker(&mut self, slot: FontSlot, window: &mut Window, cx: &mut Context<Self>) {
    self.clear_message();
    self.dismiss_updates();
    if let Some(picker) = self.theme_picker.take() {
      picker.update(cx, |picker, cx| picker.finish(window, cx));
    }
    if let Some(picker) = &self.font_picker {
      if picker.read(cx).slot() == slot {
        picker.update(cx, |picker, cx| picker.focus(window, cx));
        return;
      }
      picker.update(cx, |picker, cx| picker.finish(window, cx));
    }
    let picker = cx.new(|cx| FontPicker::new(slot, window, cx));
    cx.subscribe_in(&picker, window, |view, _, event: &FontPickerEvent, window, cx| {
      if matches!(event, FontPickerEvent::Close) {
        view.font_picker = None;
        view.refocus(window, cx);
        cx.notify();
      }
    })
    .detach();
    self.font_picker = Some(picker);
    cx.notify();
  }

  fn open_nearby_picker(&mut self, _: &GoToFile, window: &mut Window, cx: &mut Context<Self>) {
    self.clear_message();
    self.dismiss_updates();
    let path = (!self.path.as_os_str().is_empty()).then_some(self.path.as_path());
    let picker = cx.new(|cx| NearbyPicker::new(path, window, cx));
    cx.subscribe_in(&picker, window, |view, _, event: &NearbyPickerEvent, window, cx| {
      if matches!(event, NearbyPickerEvent::Close) {
        view.nearby_picker = None;
        view.refocus(window, cx);
        cx.notify();
      }
    })
    .detach();
    self.nearby_picker = Some(picker);
    cx.notify();
  }

  pub(crate) fn open_updates(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    if let Some(view) = &self.updates {
      view.update(cx, |view, cx| view.focus(window, cx));
      return;
    }
    if let Some(picker) = self.theme_picker.take() {
      picker.update(cx, |picker, cx| picker.finish(window, cx));
    }
    if let Some(picker) = self.font_picker.take() {
      picker.update(cx, |picker, cx| picker.finish(window, cx));
    }
    self.nearby_picker = None;
    self.export_dialog = None;
    let view = cx.new(|cx| UpdateView::new(window, cx));
    self.updates_subscription = Some(cx.subscribe_in(&view, window, |this, _, _: &UpdateEvent, window, cx| {
      this.close_updates(window, cx);
    }));
    self.updates = Some(view);
    cx.notify();
  }

  fn close_updates(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    self.updates = None;
    self.updates_subscription = None;
    window.focus(&self.focus, cx);
    cx.notify();
  }

  fn dismiss_updates(&mut self) {
    self.updates = None;
    self.updates_subscription = None;
  }

  /// The two greys of the transparency checkerboard, derived from the theme.
  fn checker_colors(cx: &App) -> (gpui_kit::Hsla, gpui_kit::Hsla) {
    let base = cx.theme().background;
    let (high, low) = checker_lightness(base.l);
    let light = gpui_kit::hsla(base.h, base.s * 0.2, high, 1.);
    let dark = gpui_kit::hsla(base.h, base.s * 0.2, low, 1.);
    (light, dark)
  }

  fn render_title_row(&self, cx: &Context<Self>) -> impl IntoElement {
    let title = file_name(
      self.title(),
      self.is_dirty(),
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
      .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation());
    let actions = actions.child(toolbar_button(
      "rotate-left",
      Icon::empty().path("icons/rotate-ccw.svg"),
      "Rotate Left",
      Some("secondary-l"),
      cx,
      cx.listener(|view, _, window, cx| view.rotate_left(&RotateLeft, window, cx)),
    ));
    // The theme picker lives in View > Color Theme... and Cmd+K Cmd+T.
    let actions = actions.child(toolbar_button(
      match self.background {
        ImageBackground::Theme => "image-background-theme",
        ImageBackground::White => "image-background-white",
        ImageBackground::Black => "image-background-black",
        ImageBackground::Checkerboard => "image-background-checkerboard",
      },
      Icon::empty().path("icons/swatch-book.svg"),
      format!(
        "Background: {} (click for {})",
        self.background().label(),
        self.background().next().label()
      ),
      None,
      cx,
      cx.listener(|view, _, window, cx| view.cycle_background(&CycleBackground, window, cx)),
    ));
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

  fn render_status_bar(&self, cx: &Context<Self>) -> impl IntoElement {
    let theme = cx.theme();
    div()
      // Its own row under the image: an overlay bar cuts into a picture that
      // has no padding of its own.
      .flex_shrink_0()
      .flex()
      .items_center()
      .gap_4()
      .h_6()
      .px_3()
      .bg(theme.background)
      .text_xs()
      .text_color(theme.muted_foreground)
      .child(self.status_text())
      .when_some(self.notice(), gpui_kit::ParentElement::child)
      .when_some(self.decode_error().map(str::to_owned), |bar, error| {
        bar.child(div().text_color(theme.danger).child(error))
      })
      .when_some(self.last_error().map(str::to_owned), |bar, error| {
        bar.child(div().text_color(theme.danger).child(error))
      })
      .child(div().flex_1())
      .when(self.animated(), |bar| {
        bar.child(
          Button::new("animation")
            .ghost()
            .xsmall()
            .label(if self.paused { "Play" } else { "Pause" })
            .on_click(cx.listener(|view, _, window, cx| view.toggle_animation(&ToggleAnimation, window, cx))),
        )
      })
      .children(
        self
          .zoom_percent()
          .map(|percent| crate::zoom::menu(percent, "Fit", &self.focus, cx, |view, cx| view.set_scale(2., None, cx))),
      )
  }

  fn render_body(&self, cx: &Context<Self>) -> gpui_kit::AnyElement {
    if let Some(error) = self.decode_error().map(str::to_owned) {
      let theme = cx.theme();
      return div()
        .key_context("ImageSurface")
        .track_focus(&self.focus)
        .flex_1()
        .flex()
        .items_center()
        .justify_center()
        .p_8()
        .text_sm()
        .text_color(theme.muted_foreground)
        .child(format!("{} could not be shown: {error}", self.title()))
        .into_any_element();
    }
    let background = self.background;
    let theme_background = cx.theme().background;
    let checker = Self::checker_colors(cx);
    // The canvas records the viewport it was given, so `Fit` can resolve on the
    // next frame without touching the view during layout.
    let viewport = Rc::clone(&self.viewport);
    let plan = PlanSource {
      decoded: self.decoded.clone(),
      base: self.base_size(),
      zoom: self.zoom,
      pan: self.pan,
      frame: self.frame_index,
    };
    // Decoding runs in the background; until it lands, say so instead of
    // showing an empty surface.
    let opening = self.decoded.is_none().then(|| format!("Opening {}…", self.title()));
    let muted = cx.theme().muted_foreground;
    div()
      .id("image-surface")
      .key_context("ImageSurface")
      .track_focus(&self.focus)
      .role(gpui_kit::Role::Image)
      .aria_label(format!("{}, {}", self.title(), self.status_text()))
      .when(self.pannable(), |surface| {
        surface.cursor(if self.drag.is_some() {
          CursorStyle::ClosedHand
        } else {
          CursorStyle::OpenHand
        })
      })
      .relative()
      .flex_1()
      .min_h_0()
      .overflow_hidden()
      .on_scroll(cx.listener(Self::on_scroll))
      .on_pinch(cx.listener(Self::on_pinch))
      .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
      .on_mouse_move(cx.listener(Self::on_mouse_move))
      .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
      .child(
        canvas(
          move |bounds, _window, _cx| {
            let changed = viewport.replace(Some(bounds)) != Some(bounds);
            (plan.paint_plan(bounds), changed)
          },
          move |bounds, (plan, viewport_changed): (Option<PaintPlan>, bool), window, _cx| {
            if viewport_changed {
              window.refresh();
            }
            window.with_content_mask(Some(ContentMask { bounds }), |window| {
              let Some(plan) = plan else { return };
              let fill = if background == ImageBackground::Checkerboard {
                plan.image
              } else {
                bounds
              };
              paint_background(window, fill, background, theme_background, checker);
              if let Err(error) =
                window.paint_image(bounds, plan.image, Corners::default(), plan.render, plan.frame, false)
              {
                tracing::error!(%error, "painting the image failed");
              }
            });
          },
        )
        .absolute()
        .inset_0(),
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

  fn on_scroll(&mut self, event: &ScrollEvent, _window: &mut Window, cx: &mut Context<Self>) {
    let delta = match event.delta {
      ScrollDelta::Pixels(point) => point,
      ScrollDelta::Lines(point) => Point {
        x: px(point.x * 20.),
        y: px(point.y * 20.),
      },
    };
    if event.modifiers.secondary(cx) {
      if let Some(scale) = self.scale() {
        let step = 1. + f32::from(delta.y) / 200.;
        self.set_scale(scale * step.clamp(0.5, 2.0), Some(event.position), cx);
      }
      return;
    }
    self.pan_by(delta, cx);
  }

  fn on_pinch(&mut self, event: &PinchEvent, _window: &mut Window, cx: &mut Context<Self>) {
    if let Some(scale) = self.scale() {
      self.set_scale(scale * (1. + event.delta), Some(event.position), cx);
    }
  }

  fn on_mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
    self.refocus(window, cx);
    if !self.pannable() {
      return;
    }
    self.drag = Some((event.position, self.pan()));
    cx.notify();
  }

  fn on_mouse_move(&mut self, event: &MouseMoveEvent, _window: &mut Window, cx: &mut Context<Self>) {
    let Some((anchor, start)) = self.drag else {
      return;
    };
    if !event.dragging() {
      self.drag = None;
      return;
    }
    self.set_pan(
      Point {
        x: start.x + (event.position.x - anchor.x),
        y: start.y + (event.position.y - anchor.y),
      },
      cx,
    );
  }

  fn on_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
    self.drag = None;
    cx.notify();
  }
}

/// Centre `drawn` in `viewport`, offset by `pan`.
fn placed(viewport: Bounds<Pixels>, drawn: Size<Pixels>, pan: Point<Pixels>) -> Bounds<Pixels> {
  Bounds {
    origin: Point {
      x: viewport.origin.x + (viewport.size.width - drawn.width) / 2. + pan.x,
      y: viewport.origin.y + (viewport.size.height - drawn.height) / 2. + pan.y,
    },
    size: drawn,
  }
}

/// Keep the image against the viewport: an image that fits stays centred, and
/// a larger one stops when its edge reaches the edge of the window.
fn clamp_pan(pan: Point<Pixels>, viewport: Size<Pixels>, drawn: Size<Pixels>) -> Point<Pixels> {
  let limit = |drawn: Pixels, viewport: Pixels| (drawn - viewport).max(px(0.)) / 2.;
  let (horizontal, vertical) = (limit(drawn.width, viewport.width), limit(drawn.height, viewport.height));
  Point {
    x: pan.x.clamp(-horizontal, horizontal),
    y: pan.y.clamp(-vertical, vertical),
  }
}

/// Ask a window for a frame. Work that finishes off the UI thread has to say
/// so: marking the view dirty alone does not schedule one.
fn refresh(handle: gpui_kit::AnyWindowHandle, cx: &mut gpui_kit::AsyncApp) {
  if let Err(error) = cx.update_window(handle, |_, window, _| window.refresh()) {
    tracing::debug!(%error, "the window closed before it could be redrawn");
  }
}

impl Zoom {
  fn resolve(self, base: Size<Pixels>, viewport: Size<Pixels>) -> f32 {
    match self {
      Self::Scale(scale) => scale,
      Self::Fit => (viewport.width / base.width)
        .min(viewport.height / base.height)
        .clamp(f32::EPSILON, 1.),
    }
  }
}

/// The view state one painted frame reads, captured before layout.
struct PlanSource {
  decoded: Option<DocumentImage>,
  /// The size at 100%, independent of the texture's resolution.
  base: Option<Size<Pixels>>,
  zoom: Zoom,
  pan: Point<Pixels>,
  frame: usize,
}

impl PlanSource {
  /// Where the image lands inside `viewport`, at the scale in effect.
  fn paint_plan(&self, viewport: Bounds<Pixels>) -> Option<PaintPlan> {
    let decoded = self.decoded.as_ref()?;
    let frame = self.frame.min(decoded.render.frame_count().saturating_sub(1));
    let base = self.base?;
    let scale = self.zoom.resolve(base, viewport.size);
    let drawn = size(base.width * scale, base.height * scale);
    Some(PaintPlan {
      image: placed(viewport, drawn, clamp_pan(self.pan, viewport.size, drawn)),
      render: std::sync::Arc::clone(&decoded.render),
      frame,
    })
  }
}

/// The image placement one painted frame needs.
struct PaintPlan {
  image: Bounds<Pixels>,
  render: std::sync::Arc<gpui_kit::RenderImage>,
  frame: usize,
}

/// Fill the viewport behind the image.
fn paint_background(
  window: &mut Window,
  bounds: Bounds<Pixels>,
  background: ImageBackground,
  theme_background: gpui_kit::Hsla,
  checker: (gpui_kit::Hsla, gpui_kit::Hsla),
) {
  let solid = match background {
    ImageBackground::Theme => Some(theme_background),
    ImageBackground::White => Some(gpui_kit::hsla(0., 0., 1., 1.)),
    ImageBackground::Black => Some(gpui_kit::hsla(0., 0., 0., 1.)),
    ImageBackground::Checkerboard => None,
  };
  if let Some(color) = solid {
    window.paint_quad(gpui_kit::fill(bounds, color));
    return;
  }
  let (light, dark) = checker;
  window.paint_quad(gpui_kit::fill(bounds, light));
  window.paint_quad(gpui_kit::fill(bounds, gpui_kit::checkerboard(dark, CHECKER_CELL)));
}

/// Split into exact halves before rounding to the nearest representable `f32`.
fn pixels_from_u32(value: u32) -> f32 {
  let [a, b, c, d] = value.to_be_bytes();
  f32::from(u16::from_be_bytes([a, b])).mul_add(65536., f32::from(u16::from_be_bytes([c, d])))
}

/// The header size turned to match the orientation the decoder produced, so
/// a JPEG with an EXIF rotation reports the size it is shown at.
const fn oriented_size(header: (u32, u32), texture: (u32, u32)) -> (u32, u32) {
  let header_landscape = header.0 > header.1;
  let texture_landscape = texture.0 > texture.1;
  if header.0 != header.1 && texture.0 != texture.1 && header_landscape != texture_landscape {
    (header.1, header.0)
  } else {
    header
  }
}

/// Lightness of the two checkerboard cells for a theme background of
/// lightness `base`: `CHECKER_CONTRAST` apart, centered on the background
/// and shifted inward where the theme is nearly white or black.
fn checker_lightness(base: f32) -> (f32, f32) {
  let high = (base + CHECKER_CONTRAST / 2.).clamp(CHECKER_CONTRAST, 1.);
  (high, high - CHECKER_CONTRAST)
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

/// A file size for the status bar.
pub(crate) fn format_size(bytes: u64) -> String {
  const KB: f64 = 1024.;
  const MB: f64 = KB * KB;
  let bytes_f = f64::from(u32::try_from(bytes.min(u64::from(u32::MAX))).unwrap_or(u32::MAX));
  if bytes_f >= MB {
    format!("{:.1} MB", bytes_f / MB)
  } else if bytes_f >= KB {
    format!("{:.1} KB", bytes_f / KB)
  } else {
    format!("{bytes} B")
  }
}

impl Render for ImageView {
  fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
    self.display_scale = window.scale_factor();
    if self.viewport.get().is_none() {
      // Seed Fit before layout. The canvas replaces this with its measured
      // bounds, including any warning row, as soon as layout finishes.
      let size = window.viewport_size();
      self.viewport.set(Some(Bounds::new(
        Point::default(),
        gpui_kit::size(
          size.width,
          (size.height - TITLE_BAR_HEIGHT - window.rem_size() * 1.5).max(px(1.)),
        ),
      )));
    }
    if self.reported_dirty != Some(self.is_dirty()) {
      crate::window::report_document((!self.untitled).then_some(&self.path), self.is_dirty(), window, cx);
      self.reported_dirty = Some(self.is_dirty());
    }
    let theme = cx.theme();
    crate::window::window_frame()
      .key_context("ImageView")
      .on_action(cx.listener(Self::zoom_in))
      .on_action(cx.listener(Self::zoom_out))
      .on_action(cx.listener(Self::zoom_to_fit))
      .on_action(cx.listener(Self::actual_size))
      .on_action(cx.listener(Self::cycle_background))
      .on_action(cx.listener(Self::choose_background))
      .when(self.animated(), |root| root.on_action(cx.listener(Self::toggle_animation)))
      .when(self.decoded.is_some(), |root| root.on_action(cx.listener(Self::copy)))
      .on_action(cx.listener(|view, _: &ImageLeft, _, cx| view.horizontal_arrow(false, cx)))
      .on_action(cx.listener(|view, _: &ImageRight, _, cx| view.horizontal_arrow(true, cx)))
      .on_action(cx.listener(|view, _: &ImageUp, _, cx| view.pan_by(gpui_kit::point(px(0.), px(48.)), cx)))
      .on_action(cx.listener(|view, _: &ImageDown, _, cx| view.pan_by(gpui_kit::point(px(0.), px(-48.)), cx)))
      .on_action(cx.listener(Self::open_theme_picker))
      .on_action(cx.listener(Self::open_ui_font_picker))
      .on_action(cx.listener(Self::open_code_font_picker))
      .on_action(cx.listener(Self::open_nearby_picker))
      .on_action(cx.listener(Self::rotate_left))
      .on_action(cx.listener(Self::rotate_right))
      .on_action(cx.listener(Self::flip_horizontal))
      .on_action(cx.listener(Self::flip_vertical))
      .on_action(cx.listener(Self::save))
      .when(!self.untitled, |root| {
        root.on_action(cx.listener(|view, _: &RevealFile, _, cx| {
          cx.reveal_path(&view.path);
        }))
      })
      .on_action(cx.listener(Self::close))
      .when(self.decoded.is_some(), |root| root.on_action(cx.listener(Self::open_export)))
      .on_action(cx.listener(Self::undo))
      .on_action(cx.listener(Self::redo))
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
      .child(self.render_body(cx))
      .child(self.render_status_bar(cx))
      .children(self.theme_picker.clone().map(IntoElement::into_any_element))
      .children(self.font_picker.clone().map(IntoElement::into_any_element))
      .children(self.nearby_picker.clone().map(IntoElement::into_any_element))
      .children(self.export_dialog.clone().map(IntoElement::into_any_element))
      .children(self.updates.clone().map(IntoElement::into_any_element))
  }
}

#[cfg(test)]
mod tests {
  use gpui_kit::{KeyBinding, Point, TestAppContext, VisualTestContext, px};
  use openit_core::document::{LoadedImage, load_image};
  use openit_core::session::SessionId;

  use super::{
    CHECKER_CONTRAST, ImageBackground, ImageView, PlanSource, SAVE_DELAY, Zoom, checker_lightness, format_size,
    oriented_size,
  };
  use crate::actions::{ActualSize, CycleBackground, RotateRight, Save, ZoomIn, ZoomToFit};
  use crate::document_view::tests::install_globals;
  use crate::session::CHECKPOINT_DELAY;

  fn write_png(dir: &std::path::Path, name: &str, width: u32, height: u32, alpha: u8) -> std::path::PathBuf {
    let path = dir.join(name);
    image::RgbaImage::from_pixel(width, height, image::Rgba([10, 20, 30, alpha]))
      .save(&path)
      .unwrap();
    path
  }

  #[test]
  fn an_svg_rasterized_denser_than_the_screen_paints_at_its_nominal_size() {
    let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="5"><rect width="10" height="5"/></svg>"#;
    let decoded = crate::svg::decode_document_at(svg, openit_core::raster::Transform::IDENTITY, None, 2.0).unwrap();
    let plan = PlanSource {
      decoded: Some(decoded),
      base: Some(gpui_kit::size(px(10.), px(5.))),
      zoom: Zoom::Scale(1.0),
      pan: Point::default(),
      frame: 0,
    };
    let viewport = gpui_kit::Bounds::new(Point::default(), gpui_kit::size(px(100.), px(100.)));

    let painted = plan.paint_plan(viewport).unwrap().image.size;

    assert_eq!(
      painted,
      gpui_kit::size(px(10.), px(5.)),
      "100% is the nominal size, not the 2x texture"
    );
  }

  fn open(
    cx: &mut TestAppContext,
    path: std::path::PathBuf,
    loaded: LoadedImage,
  ) -> (gpui_kit::Entity<ImageView>, &mut VisualTestContext) {
    let (view, cx) = cx.add_window_view(|window, cx| ImageView::open(path, loaded, None, SessionId::new(), window, cx));
    cx.run_until_parked();
    (view, cx)
  }

  #[gpui_kit::test]
  fn a_capped_photo_uses_source_pixels_at_high_density(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "strip.png", 6000, 8, 255);
    let (view, cx) = open(cx, path.clone(), load_image(&path).unwrap());
    view.update(cx, |view, _| {
      view.display_scale = 2.;
      let viewport = gpui_kit::Bounds::new(Point::default(), gpui_kit::size(px(900.), px(600.)));
      view.viewport.set(Some(viewport));
      assert_eq!(view.zoom_percent(), Some(30));
      view.zoom = Zoom::Scale(1.);
      assert_eq!(view.drawn_size().unwrap(), gpui_kit::size(px(3000.), px(4.)));
      assert_eq!(view.zoom_percent(), Some(100));
    });
  }

  #[gpui_kit::test]
  fn zoom_keeps_the_same_image_pixel_under_the_pointer_or_keyboard_center(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "p.png", 400, 400, 255);
    let (view, cx) = open(cx, path.clone(), load_image(&path).unwrap());
    view.update(cx, |view, cx| {
      let viewport = gpui_kit::Bounds::new(gpui_kit::point(px(10.), px(40.)), gpui_kit::size(px(200.), px(200.)));
      view.viewport.set(Some(viewport));
      view.display_scale = 1.;
      let pixel = |view: &ImageView, point: Point<_>| {
        let bounds = super::placed(viewport, view.drawn_size().unwrap(), view.pan());
        let scale = view.scale().unwrap();
        (point - bounds.origin) / scale
      };
      let pointer = gpui_kit::point(px(80.), px(160.));
      let before = pixel(view, pointer);
      view.set_scale(1., Some(pointer), cx);
      assert_eq!(pixel(view, pointer), before);
      view.pan_by(gpui_kit::point(px(-10.), px(10.)), cx);
      let before = pixel(view, pointer);
      view.set_scale(2., Some(pointer), cx);
      assert_eq!(pixel(view, pointer), before);
      let before = pixel(view, viewport.center());
      view.set_scale(2.5, None, cx);
      assert_eq!(pixel(view, viewport.center()), before);
    });
  }

  #[gpui_kit::test]
  fn copy_captures_the_turned_frame_as_png_with_alpha(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "p.png", 8, 4, 123);
    let (_view, cx) = open(cx, path.clone(), load_image(&path).unwrap());
    cx.dispatch_action(RotateRight);
    cx.dispatch_action(gpui_kit::component::input::Copy);
    cx.run_until_parked();
    let clipboard = cx.read_from_clipboard().unwrap();
    let gpui_kit::ClipboardEntry::Image(image) = &clipboard.entries()[0] else {
      panic!("expected an image")
    };
    assert_eq!(image::guess_format(&image.bytes).unwrap(), image::ImageFormat::Png);
    let copied = image::load_from_memory(&image.bytes).unwrap().into_rgba8();
    assert_eq!(copied.dimensions(), (4, 8));
    assert_eq!(copied.get_pixel(0, 0).0, [10, 20, 30, 123]);
  }

  #[gpui_kit::test]
  fn arrows_pan_instead_of_switching_a_zoomed_image(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    cx.update(crate::bind_keys);
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "a.png", 256, 256, 255);
    write_png(doc.path(), "b.png", 8, 8, 255);
    let (view, cx) = open(cx, path.clone(), load_image(&path).unwrap());
    view.update(cx, |view, cx| view.set_scale(16., None, cx));
    cx.run_until_parked();
    cx.simulate_keystrokes("right down");
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.pan().x < px(0.) && view.pan().y < px(0.)));
    assert_eq!(
      cx.update(|window, cx| window.root::<ImageView>().flatten().unwrap().read(cx).title()),
      "a.png"
    );
    cx.simulate_keystrokes("up left");
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |view, _| view.pan()), Point::default());
  }

  #[gpui_kit::test]
  fn folder_arrows_respect_unsaved_work_and_skip_text(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    cx.update(crate::bind_keys);
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "a.png", 4, 2, 255);
    std::fs::write(doc.path().join("b.txt"), "notes").unwrap();
    std::fs::write(doc.path().join("a-broken.png"), b"not an image").unwrap();
    std::fs::write(doc.path().join("a-broken.svg"), b"<svg><bad>").unwrap();
    std::fs::File::create(doc.path().join("b-large.jpg"))
      .unwrap()
      .set_len(openit_core::document::MAX_IMAGE_BYTES + 1)
      .unwrap();
    write_png(doc.path(), "C.png", 5, 3, 255);
    let (_view, cx) = open(cx, path.clone(), load_image(&path).unwrap());
    std::fs::write(doc.path().join("d-broken.png"), b"not an image").unwrap();
    let title = |cx: &mut VisualTestContext| {
      cx.update(|window, cx| window.root::<ImageView>().flatten().unwrap().read(cx).title())
    };
    cx.dispatch_action(RotateRight);
    cx.simulate_keystrokes("right");
    cx.run_until_parked();
    assert!(cx.has_pending_prompt());
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert_eq!(title(cx), "a.png");
    cx.simulate_keystrokes("right");
    cx.run_until_parked();
    cx.simulate_prompt_answer("Discard");
    cx.run_until_parked();
    assert_eq!(title(cx), "C.png");
    assert_eq!(image::open(&path).unwrap().into_rgba8().dimensions(), (4, 2));
    cx.simulate_keystrokes("right");
    cx.run_until_parked();
    assert_eq!(title(cx), "C.png");
    assert!(!cx.has_pending_prompt());
    cx.simulate_keystrokes("left");
    cx.run_until_parked();
    assert_eq!(title(cx), "a.png");
  }

  #[gpui_kit::test]
  fn reduced_motion_pauses_animation_until_space(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    cx.update(|cx| {
      crate::bind_keys(cx);
      cx.set_reduce_motion(true);
    });
    let doc = tempfile::tempdir().unwrap();
    let path = doc.path().join("loop.gif");
    let mut gif = Vec::new();
    {
      let mut encoder = image::codecs::gif::GifEncoder::new(&mut gif);
      for value in [0, 255] {
        let frame = image::Frame::from_parts(
          image::RgbaImage::from_pixel(3, 2, image::Rgba([value, 0, 0, 255])),
          0,
          0,
          image::Delay::from_numer_denom_ms(100, 1),
        );
        encoder.encode_frame(frame).unwrap();
      }
    }
    std::fs::write(&path, gif).unwrap();
    let (view, cx) = open(cx, path.clone(), load_image(&path).unwrap());
    let frame_delay = std::time::Duration::from_millis(105);
    cx.executor().advance_clock(frame_delay);
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |view, _| view.frame_index), 0);
    cx.simulate_keystrokes("space");
    cx.run_until_parked();
    cx.executor().advance_clock(frame_delay);
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |view, _| view.frame_index), 1);
    cx.simulate_keystrokes("space");
    cx.executor().advance_clock(frame_delay);
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |view, _| view.frame_index), 1);
  }

  #[gpui_kit::test]
  fn export_panel_cancel_keeps_options_and_a_typed_suffix_controls_the_bytes(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    cx.update(crate::bind_keys);
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "p.png", 8, 4, 255);
    let (view, cx) = open(cx, path.clone(), load_image(&path).unwrap());
    cx.dispatch_action(crate::actions::Export);
    cx.run_until_parked();
    cx.dispatch_action(RotateRight);
    cx.dispatch_action(gpui_kit::component::input::Undo);
    cx.dispatch_action(gpui_kit::component::input::Redo);
    cx.run_until_parked();
    assert!(!view.read_with(cx, |view, _| view.is_dirty()));
    let dialog = view.read_with(cx, |view, _| view.export_dialog.clone().unwrap());
    dialog.update_in(cx, |dialog, window, cx| {
      dialog.set_preset(crate::export_dialog::Preset::Half, window, cx);
    });
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.simulate_new_path_selection(|_| None);
    cx.run_until_parked();
    assert_eq!(dialog.read_with(cx, super::ExportDialog::output_size), (4, 2));
    let jpeg = doc.path().join("result.JPEG");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.simulate_new_path_selection(|_| Some(jpeg.clone()));
    cx.run_until_parked();
    let bytes = std::fs::read(jpeg).unwrap();
    assert_eq!(image::guess_format(&bytes).unwrap(), image::ImageFormat::Jpeg);
    assert_eq!(image::load_from_memory(&bytes).unwrap().into_rgb8().dimensions(), (4, 2));
    cx.dispatch_action(crate::actions::Export);
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.simulate_new_path_selection(|_| Some(doc.path().join("copy.unknown")));
    cx.run_until_parked();
    assert!(!doc.path().join("copy.unknown").exists());
    let png = std::fs::read(doc.path().join("copy.unknown.png")).unwrap();
    assert_eq!(
      image::load_from_memory(&png).unwrap().into_rgba8().get_pixel(0, 0).0,
      [10, 20, 30, 255]
    );
    assert_eq!(image::guess_format(&png).unwrap(), image::ImageFormat::Png);
    assert!(cx.update(|window, cx| view.read(cx).focus.is_focused(window)));
  }

  #[gpui_kit::test]
  fn tab_moves_between_export_controls_and_escape_restores_the_image(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    cx.update(crate::bind_keys);
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "p.png", 8, 4, 255);
    let (view, cx) = open(cx, path.clone(), load_image(&path).unwrap());
    cx.dispatch_action(crate::actions::Export);
    cx.run_until_parked();
    let focus = cx.update(|window, cx| window.focused(cx).unwrap());
    cx.simulate_keystrokes("tab");
    cx.run_until_parked();
    assert!(!cx.update(|window, _| focus.is_focused(window)));
    cx.simulate_keystrokes("shift-tab");
    cx.run_until_parked();
    assert!(cx.update(|window, _| focus.is_focused(window)));
    // Go past the last choice. Escape still belongs to the dialog, not the
    // image window or a button behind it.
    cx.simulate_keystrokes("tab tab tab tab");
    cx.run_until_parked();
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.export_dialog.is_none()));
    assert!(cx.update(|window, cx| view.read(cx).focus.is_focused(window)));
    cx.dispatch_action(RotateRight);
    assert!(view.read_with(cx, |view, _| view.is_dirty()));
  }

  #[gpui_kit::test]
  fn an_opened_png_reports_its_metadata(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "p.png", 64, 32, 255);
    let loaded = load_image(&path).unwrap();
    let expected = format!("64 x 32 · PNG · {}", format_size(std::fs::metadata(&path).unwrap().len()));

    let (view, cx) = open(cx, path, loaded);

    assert_eq!(view.read_with(cx, |view, _| view.status_text()), expected);
    assert_eq!(view.read_with(cx, |view, _| view.decode_error().map(str::to_owned)), None);
    assert_eq!(view.read_with(cx, |view, _| view.background()), ImageBackground::Checkerboard);
  }

  #[gpui_kit::test]
  fn a_transparent_png_opens_on_the_checkerboard_and_cycles(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "clear.png", 8, 8, 0);
    let loaded = load_image(&path).unwrap();

    let (view, cx) = open(cx, path, loaded);

    assert_eq!(view.read_with(cx, |view, _| view.background()), ImageBackground::Checkerboard);
    cx.dispatch_action(CycleBackground);
    assert_eq!(view.read_with(cx, |view, _| view.background()), ImageBackground::White);
    cx.dispatch_action(CycleBackground);
    assert_eq!(view.read_with(cx, |view, _| view.background()), ImageBackground::Black);
    cx.dispatch_action(CycleBackground);
    assert_eq!(view.read_with(cx, |view, _| view.background()), ImageBackground::Theme);
    cx.dispatch_action(CycleBackground);
    assert_eq!(view.read_with(cx, |view, _| view.background()), ImageBackground::Checkerboard);
  }

  #[gpui_kit::test]
  fn zoom_actions_move_the_percentage(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "p.png", 64, 32, 255);
    let loaded = load_image(&path).unwrap();

    let (view, cx) = open(cx, path, loaded);

    cx.dispatch_action(ActualSize);
    assert_eq!(view.read_with(cx, |view, _| view.zoom_percent()), Some(100));
    cx.dispatch_action(ZoomIn);
    assert_eq!(view.read_with(cx, |view, _| view.zoom_percent()), Some(125));
    cx.dispatch_action(ZoomToFit);
    assert_eq!(
      view.read_with(cx, |view, _| view.zoom_percent()),
      Some(100),
      "an image smaller than the viewport fits at its own size"
    );
  }

  #[gpui_kit::test]
  fn an_svg_opens_on_the_checkerboard(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path = doc.path().join("logo.svg");
    std::fs::write(
      &path,
      br#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10"></svg>"#,
    )
    .unwrap();
    let loaded = load_image(&path).unwrap();

    let (view, cx) = open(cx, path, loaded);

    assert_eq!(view.read_with(cx, |view, _| view.background()), ImageBackground::Checkerboard);
    assert!(view.read_with(cx, |view, _| view.status_text()).starts_with("20 x 10 · SVG"));
    assert_eq!(view.read_with(cx, |view, _| view.decode_error().map(str::to_owned)), None);
  }

  #[test]
  fn an_image_smaller_than_the_viewport_cannot_be_panned() {
    let viewport = gpui_kit::size(px(800.), px(600.));
    let drawn = gpui_kit::size(px(200.), px(100.));

    let clamped = super::clamp_pan(Point { x: px(-500.), y: px(320.) }, viewport, drawn);

    assert_eq!(clamped, Point { x: px(0.), y: px(0.) });
  }

  #[test]
  fn panning_stops_at_the_edge_of_a_larger_image() {
    let viewport = gpui_kit::size(px(800.), px(600.));
    let drawn = gpui_kit::size(px(1000.), px(1600.));

    // Half the overflow in each direction is as far as the image can travel.
    assert_eq!(
      super::clamp_pan(Point { x: px(9000.), y: px(9000.) }, viewport, drawn),
      Point { x: px(100.), y: px(500.) }
    );
    assert_eq!(
      super::clamp_pan(Point { x: px(-9000.), y: px(-9000.) }, viewport, drawn),
      Point { x: px(-100.), y: px(-500.) }
    );
    assert_eq!(
      super::clamp_pan(Point { x: px(40.), y: px(-60.) }, viewport, drawn),
      Point { x: px(40.), y: px(-60.) },
      "a pan inside the bounds is untouched"
    );
  }

  #[gpui_kit::test]
  fn dragging_a_fitted_image_leaves_it_centered(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "p.png", 64, 32, 255);
    let loaded = load_image(&path).unwrap();

    let (view, cx) = open(cx, path, loaded);

    view.update(cx, |view, cx| view.pan_by(Point { x: px(400.), y: px(400.) }, cx));
    assert_eq!(view.read_with(cx, |view, _| view.pan()), Point { x: px(0.), y: px(0.) });
  }

  #[gpui_kit::test]
  fn a_corrupt_image_reports_the_failure_in_place(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "p.png", 8, 8, 255);
    let mut loaded = load_image(&path).unwrap();
    loaded.bytes.truncate(40);

    let (view, cx) = open(cx, path, loaded);

    assert!(view.read_with(cx, |view, _| view.decode_error().is_some()));
  }

  #[test]
  fn sizes_read_in_kilobytes_and_megabytes() {
    assert_eq!(format_size(512), "512 B");
    assert_eq!(format_size(2048), "2.0 KB");
    assert_eq!(format_size(5 * 1024 * 1024), "5.0 MB");
  }

  #[test]
  fn an_exif_rotated_header_reports_the_oriented_size() {
    assert_eq!(oriented_size((2, 1), (1, 2)), (1, 2), "the decoder turned it upright");
    assert_eq!(oriented_size((2, 1), (2, 1)), (2, 1));
    assert_eq!(oriented_size((3, 3), (3, 3)), (3, 3));
    assert_eq!(
      oriented_size((4000, 3000), (4096, 3072)),
      (4000, 3000),
      "a capped texture keeps its header"
    );
  }

  #[test]
  fn the_checkerboard_keeps_its_contrast_on_near_white_and_near_black_themes() {
    for base in [0.0_f32, 0.12, 0.5, 0.97, 1.0] {
      let (high, low) = checker_lightness(base);
      assert!((high - low - CHECKER_CONTRAST).abs() < 1e-6, "gap at {base}");
      assert!((0.0..=1.0).contains(&high) && (0.0..=1.0).contains(&low), "range at {base}");
    }
  }

  #[gpui_kit::test]
  fn rotating_keeps_a_draft_until_an_explicit_save(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, store) = install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path = doc.path().join("p.png");
    let mut source = image::RgbaImage::new(2, 1);
    source.put_pixel(0, 0, image::Rgba([255, 0, 0, 255]));
    source.put_pixel(1, 0, image::Rgba([0, 0, 255, 255]));
    source.save(&path).unwrap();
    let loaded = load_image(&path).unwrap();

    let (view, cx) = open(cx, path.clone(), loaded);
    cx.dispatch_action(RotateRight);
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.is_dirty()), "the write is still pending");

    cx.executor().advance_clock(SAVE_DELAY);
    cx.run_until_parked();
    assert_eq!(image::open(&path).unwrap().into_rgba8().dimensions(), (2, 1));
    assert_eq!(store.list().unwrap().len(), 1);
    cx.dispatch_action(Save);
    cx.run_until_parked();

    let written = image::open(&path).unwrap().into_rgba8();
    assert_eq!(written.dimensions(), (1, 2));
    assert_eq!(written.get_pixel(0, 0).0, [255, 0, 0, 255]);
    assert_eq!(written.get_pixel(0, 1).0, [0, 0, 255, 255]);
    assert!(!view.read_with(cx, |view, _| view.is_dirty()), "the file is already up to date");
    assert_eq!(view.read_with(cx, |view, _| view.notice()), Some("Saved".to_owned()));
    assert!(store.list().unwrap().is_empty(), "a saved document needs no draft");
  }

  #[gpui_kit::test]
  fn undoing_a_rotation_restores_the_original_file(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "p.png", 4, 2, 255);
    let loaded = load_image(&path).unwrap();
    let original = std::fs::read(&path).unwrap();

    let (view, cx) = open(cx, path.clone(), loaded);
    cx.dispatch_action(RotateRight);
    cx.dispatch_action(Save);
    cx.run_until_parked();
    assert_ne!(std::fs::read(&path).unwrap(), original);
    view.update(cx, ImageView::notify_disk_change_for_test);
    cx.run_until_parked();

    cx.dispatch_action(gpui_kit::component::input::Undo);
    cx.dispatch_action(Save);
    cx.run_until_parked();

    assert_eq!(std::fs::read(&path).unwrap(), original, "undo puts the original bytes back");
    assert!(!view.read_with(cx, |view, _| view.is_dirty()));
    cx.dispatch_action(gpui_kit::component::input::Redo);
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.is_dirty()));
    assert_eq!(std::fs::read(&path).unwrap(), original);
    cx.dispatch_action(gpui_kit::component::input::Undo);
    cx.run_until_parked();
    assert_eq!(
      view.read_with(cx, |view, _| view.status_text()).split(" · ").next(),
      Some("4 x 2")
    );
  }

  #[gpui_kit::test]
  fn four_turns_leave_the_file_as_it_was(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "p.png", 6, 3, 255);
    let loaded = load_image(&path).unwrap();
    let original = std::fs::read(&path).unwrap();

    let (view, cx) = open(cx, path.clone(), loaded);
    for _ in 0..4 {
      cx.dispatch_action(RotateRight);
      cx.run_until_parked();
    }
    assert_eq!(
      std::fs::read(&path).unwrap(),
      original,
      "a burst of turns has not been written yet"
    );

    cx.executor().advance_clock(SAVE_DELAY);
    cx.run_until_parked();

    assert!(!view.read_with(cx, |view, _| view.is_dirty()));
    assert_eq!(std::fs::read(&path).unwrap(), original);
  }

  #[gpui_kit::test]
  fn a_half_turn_and_two_flips_cancel_without_reencoding(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, store) = install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "p.png", 6, 3, 255);
    let original = std::fs::read(&path).unwrap();
    let (view, cx) = open(cx, path.clone(), load_image(&path).unwrap());
    cx.dispatch_action(RotateRight);
    cx.dispatch_action(RotateRight);
    cx.dispatch_action(crate::actions::FlipHorizontal);
    cx.executor().advance_clock(CHECKPOINT_DELAY);
    cx.run_until_parked();
    assert_eq!(store.list().unwrap().len(), 1);
    cx.dispatch_action(crate::actions::FlipVertical);
    cx.run_until_parked();
    assert!(!view.read_with(cx, |view, _| view.is_dirty()));
    assert_eq!(store.list().unwrap(), []);
    assert_eq!(std::fs::read(path).unwrap(), original);
  }

  #[gpui_kit::test]
  fn discarding_a_clipboard_image_on_close_removes_its_draft(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, store) = install_globals(cx);
    let mut png = Vec::new();
    image::RgbaImage::from_pixel(4, 4, image::Rgba([1, 2, 3, 255]))
      .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
      .unwrap();

    let (_view, cx) = cx.add_window_view(|window, cx| ImageView::from_clipboard(png, (4, 4), window, cx));
    cx.executor().advance_clock(CHECKPOINT_DELAY);
    cx.run_until_parked();
    assert_eq!(store.list().unwrap().len(), 1);

    assert!(!cx.simulate_close());
    cx.simulate_prompt_answer("Discard");
    cx.run_until_parked();

    assert!(store.list().unwrap().is_empty(), "{:?}", store.list());
    assert_eq!(cx.windows().len(), 0);
  }

  #[gpui_kit::test]
  fn closing_a_turn_can_cancel_then_save(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, store) = install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "p.png", 4, 2, 255);
    let loaded = load_image(&path).unwrap();

    let (_view, cx) = open(cx, path.clone(), loaded);
    cx.dispatch_action(RotateRight);
    cx.run_until_parked();

    cx.dispatch_action(crate::actions::CloseWindow);
    cx.run_until_parked();

    assert!(cx.has_pending_prompt());
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1);
    assert_eq!(image::open(&path).unwrap().into_rgba8().dimensions(), (4, 2));
    assert!(!cx.simulate_close());
    cx.simulate_prompt_answer("Save");
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 0);
    assert_eq!(image::open(&path).unwrap().into_rgba8().dimensions(), (2, 4));
    assert!(store.list().unwrap().is_empty(), "{:?}", store.list());
  }

  #[gpui_kit::test]
  fn a_failed_save_stops_close_quit_and_go_to_file(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, store) = install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "p.png", 4, 2, 255);
    let nearby = write_png(doc.path(), "q.png", 8, 8, 255);
    let mut permissions = std::fs::metadata(&path).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&path, permissions).unwrap();
    let (view, cx) = open(cx, path.clone(), load_image(&path).unwrap());
    cx.dispatch_action(RotateRight);
    cx.executor().advance_clock(CHECKPOINT_DELAY);
    cx.run_until_parked();

    assert!(!cx.simulate_close());
    cx.simulate_prompt_answer("Save");
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1);
    assert!(view.read_with(cx, |view, _| view.is_dirty()
      && view.last_error().is_some_and(|e| e.contains("read-only"))));

    let quit = cx.cx.update(crate::request_quit);
    cx.run_until_parked();
    cx.simulate_prompt_answer("Save");
    cx.run_until_parked();
    assert!(!cx.foreground_executor().block_test(quit));

    cx.update(|window, cx| crate::window::replace_document(nearby.clone(), window, cx));
    cx.run_until_parked();
    cx.simulate_prompt_answer("Save");
    cx.run_until_parked();
    assert!(cx.update(|window, cx| window.root::<ImageView>().flatten().unwrap().read(cx).path() == path));
    assert_eq!(store.list().unwrap().len(), 1);
    assert_eq!(image::open(&path).unwrap().into_rgba8().dimensions(), (4, 2));

    cx.update(|window, cx| crate::window::replace_document(nearby, window, cx));
    cx.run_until_parked();
    cx.simulate_prompt_answer("Discard");
    cx.run_until_parked();
    assert_eq!(
      cx.update(|window, cx| window.root::<ImageView>().flatten().unwrap().read(cx).title()),
      "q.png"
    );
    assert_eq!(store.list().unwrap(), []);
  }

  #[gpui_kit::test]
  fn restoring_an_unsaved_undo_keeps_the_saved_orientation_and_original_bytes(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, store) = install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "p.png", 5, 3, 255);
    let original = std::fs::read(&path).unwrap();
    let (_view, first) = open(cx, path.clone(), load_image(&path).unwrap());
    first.dispatch_action(RotateRight);
    first.dispatch_action(Save);
    first.run_until_parked();
    first.dispatch_action(gpui_kit::component::input::Undo);
    first.executor().advance_clock(CHECKPOINT_DELAY);
    first.run_until_parked();
    let draft = store.list().unwrap().pop().unwrap();
    let bytes = store.read_blob(draft.session).unwrap();
    let (view, cx) = cx.add_window_view(|window, cx| ImageView::restore(draft, bytes, window, cx));
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.is_dirty()));
    assert_eq!(image::open(&path).unwrap().into_rgba8().dimensions(), (3, 5));
    cx.dispatch_action(gpui_kit::component::input::Undo);
    cx.run_until_parked();
    assert!(!view.read_with(cx, |view, _| view.is_dirty()));
    cx.dispatch_action(gpui_kit::component::input::Redo);
    cx.dispatch_action(Save);
    cx.run_until_parked();
    assert_eq!(std::fs::read(path).unwrap(), original);
    assert_eq!(store.list().unwrap(), []);
  }

  #[gpui_kit::test]
  fn autosave_writes_only_after_the_last_turn_settles(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "p.png", 4, 2, 255);
    let loaded = load_image(&path).unwrap();

    cx.update(|cx| crate::settings::SettingsStore::update(cx, |settings| settings.autosave = true));
    let (view, cx) = open(cx, path.clone(), loaded);
    cx.dispatch_action(RotateRight);
    cx.run_until_parked();
    cx.executor().advance_clock(SAVE_DELAY / 2);
    cx.dispatch_action(crate::actions::FlipHorizontal);
    cx.run_until_parked();
    cx.executor().advance_clock(SAVE_DELAY / 2);
    cx.run_until_parked();
    assert_eq!(image::open(&path).unwrap().into_rgba8().dimensions(), (4, 2));
    cx.executor().advance_clock(SAVE_DELAY / 2);
    cx.run_until_parked();
    assert!(!view.read_with(cx, |view, _| view.is_dirty()));

    assert_eq!(image::open(&path).unwrap().into_rgba8().dimensions(), (2, 4));
  }

  #[gpui_kit::test]
  fn discarding_before_autosave_never_changes_the_source(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, store) = install_globals(cx);
    cx.update(|cx| crate::settings::SettingsStore::update(cx, |settings| settings.autosave = true));
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "p.png", 4, 2, 255);
    let original = std::fs::read(&path).unwrap();
    let (_view, cx) = open(cx, path.clone(), load_image(&path).unwrap());
    cx.dispatch_action(RotateRight);
    cx.executor().advance_clock(CHECKPOINT_DELAY);
    cx.run_until_parked();
    assert!(!cx.simulate_close());
    cx.executor().advance_clock(SAVE_DELAY);
    cx.run_until_parked();
    cx.simulate_prompt_answer("Discard");
    cx.run_until_parked();
    assert_eq!(std::fs::read(path).unwrap(), original);
    assert_eq!(store.list().unwrap(), []);
    assert_eq!(cx.windows().len(), 0);
  }

  #[gpui_kit::test]
  fn quitting_asks_before_saving_a_turn(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "p.png", 4, 2, 255);
    let loaded = load_image(&path).unwrap();

    let (_view, cx) = open(cx, path.clone(), loaded);
    cx.dispatch_action(RotateRight);
    cx.run_until_parked();

    let quit = cx.cx.update(crate::request_quit);
    cx.run_until_parked();
    assert!(cx.has_pending_prompt());
    cx.simulate_prompt_answer("Save");
    cx.run_until_parked();

    assert!(cx.foreground_executor().block_test(quit));
    assert_eq!(image::open(&path).unwrap().into_rgba8().dimensions(), (2, 4));
  }

  #[gpui_kit::test]
  fn rotating_an_svg_stays_in_the_window(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path = doc.path().join("logo.svg");
    let source = br#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10"></svg>"#;
    std::fs::write(&path, source).unwrap();
    let loaded = load_image(&path).unwrap();

    let (view, cx) = open(cx, path.clone(), loaded);
    cx.dispatch_action(RotateRight);
    cx.run_until_parked();
    cx.executor().advance_clock(SAVE_DELAY);
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.is_dirty()));

    assert_eq!(std::fs::read(&path).unwrap(), source, "the file is untouched");
    assert_eq!(
      view.read_with(cx, |view, _| view.status_text()).split(" · ").next(),
      Some("10 x 20"),
      "the window shows the turn"
    );
    let notice = view.read_with(cx, |view, _| view.notice());
    assert!(
      notice.is_some_and(|notice| notice.contains("Export")),
      "the window says where an SVG can be written"
    );
    cx.dispatch_action(Save);
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.export_dialog.is_some()));
    assert_eq!(std::fs::read(path).unwrap(), source);
  }

  #[gpui_kit::test]
  fn a_turn_cannot_overwrite_an_external_edit(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, store) = install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "p.png", 4, 2, 255);
    let (view, cx) = open(cx, path.clone(), load_image(&path).unwrap());
    cx.dispatch_action(RotateRight);
    cx.executor().advance_clock(CHECKPOINT_DELAY);
    cx.run_until_parked();
    write_png(doc.path(), "p.png", 128, 128, 255);
    let replacement = std::fs::read(&path).unwrap();
    view.update(cx, ImageView::notify_disk_change_for_test);
    cx.dispatch_action(Save);
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.is_dirty() && view.last_error().is_some()));
    assert_eq!(store.list().unwrap().len(), 1);
    assert_eq!(std::fs::read(path).unwrap(), replacement);
  }

  #[gpui_kit::test]
  fn undoing_the_last_turn_adopts_a_pending_external_edit(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "p.png", 4, 2, 255);
    let (view, cx) = open(cx, path.clone(), load_image(&path).unwrap());
    cx.dispatch_action(RotateRight);
    write_png(doc.path(), "p.png", 32, 11, 255);
    view.update(cx, ImageView::notify_disk_change_for_test);
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.is_dirty()));
    cx.dispatch_action(gpui_kit::component::input::Undo);
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |view, _| (view.width, view.height)), (32, 11));
    cx.dispatch_action(RotateRight);
    cx.dispatch_action(Save);
    cx.run_until_parked();
    assert_eq!(image::open(path).unwrap().into_rgba8().dimensions(), (11, 32));
  }

  #[gpui_kit::test]
  fn clipboard_export_waits_for_alpha_detection(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    cx.update(crate::bind_keys);
    let doc = tempfile::tempdir().unwrap();
    let bytes = std::fs::read(write_png(doc.path(), "alpha.png", 8, 4, 92)).unwrap();
    let (view, cx) = cx.add_window_view(|window, cx| {
      let mut view = ImageView::from_clipboard(bytes, (8, 4), window, cx);
      view.open_export(&crate::actions::Export, window, cx);
      view
    });
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.export_dialog.is_none()));
    cx.dispatch_action(crate::actions::Export);
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    let target = doc.path().join("copy.png");
    cx.simulate_new_path_selection(|_| Some(target.clone()));
    cx.run_until_parked();
    let image = image::open(target).unwrap().into_rgba8();
    assert_eq!(image.get_pixel(0, 0).0, [10, 20, 30, 92]);
  }

  #[gpui_kit::test]
  fn a_reload_dismisses_export_instead_of_applying_stale_dimensions(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "p.png", 8, 4, 255);
    let (view, cx) = open(cx, path.clone(), load_image(&path).unwrap());
    cx.dispatch_action(crate::actions::Export);
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.export_dialog.is_some()));
    write_png(doc.path(), "p.png", 12, 20, 127);
    view.update(cx, ImageView::notify_disk_change_for_test);
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.export_dialog.is_none()));
    assert!(cx.update(|window, cx| view.read(cx).focus.is_focused(window)));
    cx.dispatch_action(crate::actions::Export);
    cx.run_until_parked();
    let dialog = view.read_with(cx, |view, _| view.export_dialog.clone().unwrap());
    assert_eq!(dialog.read_with(cx, super::ExportDialog::output_size), (12, 20));
    assert_eq!(
      dialog.read_with(cx, |dialog, cx| dialog.options(cx).background),
      super::Background::Transparent
    );
  }

  #[gpui_kit::test]
  fn a_clean_image_reloads_when_the_file_changes(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "p.png", 64, 32, 255);
    let loaded = load_image(&path).unwrap();

    let (view, cx) = open(cx, path.clone(), loaded);
    image::RgbaImage::from_pixel(16, 48, image::Rgba([1, 2, 3, 255]))
      .save(&path)
      .unwrap();
    view.update(cx, ImageView::notify_disk_change_for_test);
    cx.run_until_parked();

    assert_eq!(
      view.read_with(cx, |view, _| view.status_text()).split(" · ").next(),
      Some("16 x 48")
    );
  }

  #[gpui_kit::test]
  fn quitting_with_a_clipboard_image_asks_and_discard_drops_the_draft(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, store) = install_globals(cx);
    let mut png = Vec::new();
    image::RgbaImage::from_pixel(4, 4, image::Rgba([1, 2, 3, 255]))
      .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
      .unwrap();

    let (_view, cx) = cx.add_window_view(|window, cx| ImageView::from_clipboard(png, (4, 4), window, cx));
    cx.executor().advance_clock(CHECKPOINT_DELAY);
    cx.run_until_parked();
    assert_eq!(store.list().unwrap().len(), 1);

    let quit = cx.cx.update(crate::request_quit);
    cx.run_until_parked();
    assert!(cx.has_pending_prompt());
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert!(!cx.foreground_executor().block_test(quit));
    assert_eq!(cx.windows().len(), 1);
    assert_eq!(store.list().unwrap().len(), 1);

    let quit = cx.cx.update(crate::request_quit);
    cx.run_until_parked();
    cx.simulate_prompt_answer("Discard");
    cx.run_until_parked();
    assert!(cx.foreground_executor().block_test(quit));
    assert!(store.list().unwrap().is_empty(), "{:?}", store.list());
    assert_eq!(cx.windows().len(), 0);
  }

  #[gpui_kit::test]
  fn a_clipboard_image_opens_untitled_and_dirty(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, store) = install_globals(cx);
    let mut png = Vec::new();
    image::RgbaImage::from_pixel(4, 4, image::Rgba([1, 2, 3, 255]))
      .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
      .unwrap();
    let (width, height) = (4, 4);

    let (view, cx) = cx.add_window_view(|window, cx| ImageView::from_clipboard(png, (width, height), window, cx));
    cx.run_until_parked();

    assert!(view.read_with(cx, |view, _| view.is_dirty()));
    assert_eq!(view.read_with(cx, |view, _| view.title()), "Untitled");
    assert_eq!(
      view.read_with(cx, |view, _| view.status_text()).split(" · ").nth(1),
      Some("PNG")
    );

    cx.executor().advance_clock(CHECKPOINT_DELAY);
    cx.run_until_parked();
    let draft = store.list().unwrap().into_iter().next().expect("the clipboard image is kept");
    assert!(draft.path.is_none());
    assert_eq!(
      store.read_blob(draft.session).unwrap().len(),
      view.read_with(cx, |view, _| view.byte_len())
    );
  }

  #[gpui_kit::test]
  fn a_clipboard_jpeg_stays_jpeg_across_turns_and_draft_recovery(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, store) = install_globals(cx);
    cx.update(crate::bind_keys);
    let doc = tempfile::tempdir().unwrap();
    let source = write_png(doc.path(), "source.png", 8, 4, 255);
    let bytes = std::fs::read(source).unwrap();
    let path = doc.path().join("saved.jpg");
    let (view, first) = cx.add_window_view(|window, cx| ImageView::from_clipboard(bytes, (8, 4), window, cx));
    first.run_until_parked();
    first.simulate_keystrokes("secondary-s secondary-s");
    assert_eq!(
      view.read_with(first, |view, _| view.notice()).as_deref(),
      Some(crate::window::SAVE_PANEL_OPEN)
    );
    first.run_until_parked();
    first.simulate_new_path_selection(|_| Some(path.clone()));
    first.run_until_parked();
    let original = std::fs::read(&path).unwrap();
    assert_eq!(image::guess_format(&original).unwrap(), image::ImageFormat::Jpeg);
    first.dispatch_action(RotateRight);
    first.executor().advance_clock(CHECKPOINT_DELAY);
    first.run_until_parked();
    let draft = store.list().unwrap().pop().unwrap();
    let bytes = store.read_blob(draft.session).unwrap();
    let (_restored, cx) = cx.add_window_view(|window, cx| ImageView::restore(draft, bytes, window, cx));
    cx.run_until_parked();
    cx.dispatch_action(Save);
    cx.run_until_parked();
    assert_eq!(image::open(&path).unwrap().into_rgb8().dimensions(), (4, 8));
    assert_eq!(
      image::guess_format(&std::fs::read(&path).unwrap()).unwrap(),
      image::ImageFormat::Jpeg
    );
    cx.dispatch_action(gpui_kit::component::input::Undo);
    cx.dispatch_action(Save);
    cx.run_until_parked();
    assert_eq!(std::fs::read(path).unwrap(), original);
  }

  #[gpui_kit::test]
  fn clipboard_save_adopts_the_path_only_after_a_successful_write(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, store) = install_globals(cx);
    let doc = tempfile::tempdir().unwrap();
    let source = write_png(doc.path(), "source.png", 4, 2, 255);
    let bytes = std::fs::read(source).unwrap();
    let path = doc.path().join("Screenshot at 10.32.15.png");
    let (view, cx) = cx.add_window_view(|window, cx| ImageView::from_clipboard(bytes, (4, 2), window, cx));
    cx.dispatch_action(RotateRight);
    cx.executor().advance_clock(CHECKPOINT_DELAY);
    cx.run_until_parked();
    assert!(!cx.simulate_close());
    cx.simulate_prompt_answer("Save");
    cx.run_until_parked();
    cx.simulate_new_path_selection(|_| None);
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1);
    cx.dispatch_action(Save);
    cx.run_until_parked();
    cx.simulate_new_path_selection(|_| Some(doc.path().join("missing/photo.png")));
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.is_dirty()
      && view.path().as_os_str().is_empty()
      && view.last_error().is_some()));
    assert_eq!(
      cx.update(|_, cx| crate::app_state::recent(cx)),
      Vec::<std::path::PathBuf>::new()
    );
    assert_eq!(store.list().unwrap().len(), 1);
    cx.dispatch_action(Save);
    cx.run_until_parked();
    cx.simulate_new_path_selection(|_| Some(doc.path().join("Screenshot at 10.32.15")));
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| !view.is_dirty() && view.path() == path));
    assert_eq!(image::open(&path).unwrap().into_rgba8().dimensions(), (2, 4));
    assert_eq!(cx.update(|_, cx| crate::app_state::recent(cx)), vec![path]);
    assert_eq!(store.list().unwrap(), []);
  }

  #[test]
  fn a_non_png_clipboard_image_becomes_png() {
    let mut jpeg = Vec::new();
    image::RgbImage::from_pixel(3, 2, image::Rgb([200, 100, 50]))
      .write_to(&mut std::io::Cursor::new(&mut jpeg), image::ImageFormat::Jpeg)
      .unwrap();

    let (png, width, height) = openit_core::raster::to_png(&jpeg).unwrap();

    assert_eq!((width, height), (3, 2));
    assert_eq!(image::guess_format(&png).unwrap(), image::ImageFormat::Png);
  }

  #[gpui_kit::test]
  fn go_to_file_opens_the_nearby_picker(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (_dir, _store) = install_globals(cx);
    cx.update(|cx| cx.bind_keys([KeyBinding::new("cmd-p", crate::actions::GoToFile, None)]));
    let doc = tempfile::tempdir().unwrap();
    let path = write_png(doc.path(), "p.png", 8, 8, 255);
    let loaded = load_image(&path).unwrap();
    let (view, cx) = open(cx, path, loaded);

    cx.simulate_keystrokes("cmd-p");
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.nearby_picker.is_some()));
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(cx.update(|window, cx| view.read(cx).focus.is_focused(window)));
  }
}
