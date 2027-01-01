use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{ErrorKind, Read as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

use futures::{FutureExt as _, future::Shared};
use gpui_kit::{
  App, AppContext, Context, Entity, EntityId, ImageCache, ImageCacheError, RenderImage, Resource, Task, Window, hash,
};
use openit_core::cache::MAX_RESOURCE_BYTES;
use openit_core::resource::{self, Decision, DenyReason, DomainFamily, Resolved};

use crate::cache::ResourceCacheHandle;
use crate::fetch::{FetchError, Fetcher};
use crate::image_decode::{self, Decoded};
use crate::settings::AppSettings;

#[cfg(test)]
static RELEASED_IMAGE_COUNT: AtomicUsize = AtomicUsize::new(0);

/// One 4096² RGBA frame, matching the decode edge cap, so a long document cannot pin every bitmap.
const MAX_CACHE_BYTES: usize = 64 * 1024 * 1024;

const _: () = assert!(MAX_RESOURCE_BYTES == image_decode::MAX_IMAGE_BYTES);

/// One permission prompt and all image resources waiting for its answer.
#[derive(Clone)]
pub struct PermissionRequest {
  /// The family being requested.
  pub(crate) family: DomainFamily,
  /// Resources that are waiting for this family.
  pub(crate) waiting: Vec<Resource>,
}

/// Pending remote-resource permissions for one document.
#[derive(Default)]
pub struct PermissionRequests {
  /// Families currently waiting for an answer.
  pub(crate) pending: Vec<PermissionRequest>,
  /// Families the reader set aside with "Not now". This document stops asking
  /// for them; their resources keep their placeholders.
  declined: Vec<DomainFamily>,
  answers: Vec<PermissionAnswer>,
}

pub(crate) enum PermissionAnswer {
  Allow(DomainFamily),
  Always,
}

impl PermissionRequests {
  /// Add a resource to the prompt for its family, collapsing duplicate families.
  /// A family declined for this document is not asked again.
  pub fn ask(&mut self, family: DomainFamily, resource: Resource, cx: &mut Context<Self>) {
    if self.declined.contains(&family) {
      return;
    }
    if let Some(request) = self.pending.iter_mut().find(|request| request.family == family) {
      if !request.waiting.iter().any(|waiting| waiting == &resource) {
        request.waiting.push(resource);
      }
    } else {
      self.pending.push(PermissionRequest { family, waiting: vec![resource] });
    }
    cx.notify();
  }

  /// Answer one family prompt and notify its owning view.
  pub fn answer_allow(&mut self, family: DomainFamily, cx: &mut Context<Self>) {
    if let Some(index) = self.pending.iter().position(|request| request.family == family) {
      self.pending.remove(index);
      self.answers.push(PermissionAnswer::Allow(family));
      cx.notify();
    }
  }

  /// Answer every pending prompt with the application-wide remote permission.
  pub fn answer_always(&mut self, cx: &mut Context<Self>) {
    if !self.pending.is_empty() {
      self.pending.clear();
      self.answers.push(PermissionAnswer::Always);
      cx.notify();
    }
  }
  /// Whether no family is waiting for permission.
  pub const fn is_empty(&self) -> bool {
    self.pending.is_empty()
  }

  pub(crate) fn dismiss_family(&mut self, family: &DomainFamily, cx: &mut Context<Self>) {
    self.pending.retain(|request| &request.family != family);
    cx.notify();
  }

  pub(crate) fn dismiss_all(&mut self, cx: &mut Context<Self>) {
    self.pending.clear();
    cx.notify();
  }

  /// Set every pending family aside for this document without granting it.
  pub(crate) fn decline_all(&mut self, cx: &mut Context<Self>) {
    if self.pending.is_empty() {
      return;
    }
    self.declined.extend(self.pending.drain(..).map(|request| request.family));
    cx.notify();
  }

  pub(crate) fn take_answers(&mut self) -> Vec<PermissionAnswer> {
    std::mem::take(&mut self.answers)
  }
}

/// One document image-cache entry.
pub enum Entry {
  /// A local or remote image is being read and decoded.
  Loading(Shared<Task<Result<LoadResult, ImageCacheError>>>),
  /// A decoded image.
  Ready(Arc<RenderImage>),
  /// The load error is also the signal for the toolkit to show alt text.
  Failed(ImageCacheError),
  /// The resource is waiting for permission from this family.
  AwaitingPermission(DomainFamily),
}
#[derive(Clone)]
pub(crate) enum LoadResult {
  Image(Arc<RenderImage>),
  CacheMiss(Resolved),
}

/// Image cache and permission state for one Markdown document.
pub struct DocumentImageCache {
  pub(crate) base_dir: Option<PathBuf>,
  pub(crate) entries: HashMap<u64, Entry>,
  pub(crate) requests: Entity<PermissionRequests>,
  /// The view that draws these images, notified when a load lands. Retries
  /// run from settings and permission observers outside paint, where
  /// `Window::current_view` panics, so the cache is told its owner up front.
  owner: EntityId,
  resources: HashMap<u64, Resource>,
  notifications: HashMap<u64, Task<()>>,
  problems: std::collections::BTreeMap<u64, gpui_kit::SharedString>,
  ready: ReadyBudget,
}
impl DocumentImageCache {
  /// Create a cache for a document base directory, drawn by `owner`.
  pub fn new<C: AppContext>(
    base_dir: Option<PathBuf>,
    requests: Entity<PermissionRequests>,
    owner: EntityId,
    cx: &mut C,
  ) -> Entity<Self> {
    cx.new(|_| Self {
      base_dir,
      entries: HashMap::new(),
      requests,
      owner,
      resources: HashMap::new(),
      notifications: HashMap::new(),
      problems: std::collections::BTreeMap::new(),
      ready: ReadyBudget::default(),
    })
  }

  pub(crate) fn observe_release(entity: &Entity<Self>, cx: &App) {
    cx.observe_release(entity, Self::release).detach();
  }

  /// Retry resources waiting for one permission family.
  pub fn retry_family(&mut self, family: &DomainFamily, window: &Window, cx: &mut App) {
    let hashes = self
      .entries
      .iter()
      .filter_map(|(hash, entry)| match entry {
        Entry::AwaitingPermission(waiting) if waiting == family => Some(*hash),
        _ => None,
      })
      .collect::<Vec<_>>();
    self.retry_hashes(hashes, window, cx);
  }

  /// Retry every resource waiting for permission and dismiss requests that are now allowed.
  pub fn retry_all(&mut self, window: &Window, cx: &mut App) {
    let mut families = Vec::new();
    let hashes = self
      .entries
      .iter()
      .filter_map(|(hash, entry)| match entry {
        Entry::AwaitingPermission(family) => {
          if !families.iter().any(|waiting| waiting == family) {
            families.push(family.clone());
          }
          Some(*hash)
        },
        _ => None,
      })
      .collect::<Vec<_>>();
    self.retry_hashes(hashes, window, cx);
    for family in families {
      let still_waiting = self
        .entries
        .values()
        .any(|entry| matches!(entry, Entry::AwaitingPermission(waiting) if waiting == &family));
      if !still_waiting {
        self.requests.update(cx, |requests, cx| requests.dismiss_family(&family, cx));
      }
    }
  }

  /// Load one resource from the cache.
  pub fn load(
    &mut self,
    resource: &Resource,
    window: &Window,
    cx: &mut App,
  ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
    let resource_hash = hash(resource);
    if self.entries.contains_key(&resource_hash) {
      return self.load_existing(resource_hash, window, cx);
    }

    self.resources.insert(resource_hash, resource.clone());
    let reference = match resource {
      Resource::Uri(uri) => uri.to_string(),
      _ => {
        return Some(Err(self.insert_denied(resource_hash, &DenyReason::Malformed, cx)));
      },
    };
    let resolved = resource::resolve(&reference, self.base_dir.as_deref());
    match resolved {
      Resolved::Remote(url) => {
        self.start_cache_probe(resource_hash, Resolved::Remote(url), window, cx);
        None
      },
      resolved => self.apply_decision(resource_hash, resolved, window, cx),
    }
  }

  fn load_existing(
    &mut self,
    resource_hash: u64,
    window: &Window,
    cx: &mut App,
  ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
    let result = match self.entries.get_mut(&resource_hash) {
      Some(Entry::Loading(task)) => task.clone().now_or_never(),
      Some(Entry::Ready(image)) => {
        let image = image.clone();
        self.ready.touch(resource_hash);
        return Some(Ok(image));
      },
      Some(Entry::Failed(error)) => return Some(Err(error.clone())),
      // The permission bar asks; the image only shows its alt text meanwhile.
      Some(Entry::AwaitingPermission(family)) => {
        return Some(Err(other_error(format!("waiting for permission to load from {family}"))));
      },
      None => return None,
    }?;
    match result {
      Ok(LoadResult::CacheMiss(resolved)) => self.apply_decision(resource_hash, resolved, window, cx),
      Ok(LoadResult::Image(image)) => {
        self.insert_ready(resource_hash, image.clone(), cx);
        Some(Ok(image))
      },
      Err(error) => {
        tracing::debug!(%error, "document image failed to load");
        self.report_problem(resource_hash, &image_reason(&error), cx);
        self.entries.insert(resource_hash, Entry::Failed(error.clone()));
        Some(Err(error))
      },
    }
  }

  fn apply_decision(
    &mut self,
    resource_hash: u64,
    resolved: Resolved,
    window: &Window,
    cx: &mut App,
  ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
    match resource::decide(&resolved, &cx.global::<AppSettings>().0) {
      Decision::Deny(reason) => Some(Err(self.insert_denied(resource_hash, &reason, cx))),
      Decision::Ask(family) => {
        let Some(resource) = self.resources.get(&resource_hash).cloned() else {
          return Some(Err(other_error("resource was dropped before permission request")));
        };
        let requests = self.requests.clone();
        requests.update(cx, |requests, cx| requests.ask(family.clone(), resource, cx));
        self.entries.insert(resource_hash, Entry::AwaitingPermission(family));
        None
      },
      Decision::Allow => {
        let family = match &resolved {
          Resolved::Remote(url) => url.host_str().map(DomainFamily::of_host),
          Resolved::Local(_) | Resolved::Denied(_) => None,
        };
        self.start_load(resource_hash, resolved, family, window, cx);
        None
      },
    }
  }

  fn start_cache_probe(&mut self, resource_hash: u64, resolved: Resolved, window: &Window, cx: &App) {
    let Resolved::Remote(url) = resolved else {
      return;
    };
    let cache = cx.try_global::<ResourceCacheHandle>().map(|cache| Arc::clone(&cache.0));
    let task = cx
      .background_spawn(async move {
        let Some(cache) = cache else {
          return Ok(LoadResult::CacheMiss(Resolved::Remote(url)));
        };
        match cache.get(&url) {
          Ok(Some(bytes)) => match decode_bytes(&bytes, None) {
            Ok(image) => Ok(LoadResult::Image(image)),
            Err(error) => {
              if let Err(remove_error) = cache.remove(&url) {
                tracing::warn!(%remove_error, url = %url, "could not remove invalid cached resource");
              }
              tracing::debug!(%error, url = %url, "cached resource could not be decoded");
              Ok(LoadResult::CacheMiss(Resolved::Remote(url)))
            },
          },
          Ok(None) => Ok(LoadResult::CacheMiss(Resolved::Remote(url))),
          Err(error) => {
            tracing::warn!(%error, url = %url, "could not read cached resource");
            Ok(LoadResult::CacheMiss(Resolved::Remote(url)))
          },
        }
      })
      .shared();
    self.start_task(resource_hash, task, window, cx);
  }

  fn start_load(
    &mut self,
    resource_hash: u64,
    resolved: Resolved,
    family: Option<DomainFamily>,
    window: &Window,
    cx: &mut App,
  ) {
    let task = match resolved {
      Resolved::Local(path) => cx.background_spawn(async move { decode_local(&path).map(LoadResult::Image) }),
      Resolved::Remote(url) => {
        let Some(family) = family else {
          tracing::debug!(%url, "remote image URL has no host");
          self
            .entries
            .insert(resource_hash, Entry::Failed(other_error("Image URL has no host")));
          return;
        };
        let fetcher = Arc::clone(&cx.global::<Fetcher>().0);
        let cache = cx.try_global::<ResourceCacheHandle>().map(|cache| Arc::clone(&cache.0));
        cx.background_spawn(async move {
          let bytes = fetcher.fetch(url.clone(), family).await.map_err(fetch_error)?;
          let image = decode_bytes(&bytes, None)?;
          if let Some(cache) = cache
            && let Err(error) = cache.put(&url, &bytes)
          {
            tracing::warn!(%error, url = %url, "could not cache fetched resource");
          }
          Ok(LoadResult::Image(image))
        })
      },
      Resolved::Denied(reason) => {
        self.insert_denied(resource_hash, &reason, cx);
        return;
      },
    }
    .shared();
    self.start_task(resource_hash, task, window, cx);
  }

  fn start_task(
    &mut self,
    resource_hash: u64,
    task: Shared<Task<Result<LoadResult, ImageCacheError>>>,
    window: &Window,
    cx: &App,
  ) {
    self.entries.insert(resource_hash, Entry::Loading(task.clone()));
    let entity = self.owner;
    let notification = window.spawn(cx, async move |cx| {
      let _ = task.await;
      cx.on_next_frame(move |_, cx| cx.notify(entity));
    });
    self.notifications.insert(resource_hash, notification);
  }
  fn retry_hashes(&mut self, hashes: Vec<u64>, window: &Window, cx: &mut App) {
    for resource_hash in hashes {
      let Some(resource) = self.resources.get(&resource_hash).cloned() else {
        continue;
      };
      self.remove_ready(resource_hash, cx);
      self.problems.remove(&resource_hash);
      self.notifications.remove(&resource_hash);
      let _ = self.load(&resource, window, cx);
    }
  }

  fn insert_denied(&mut self, resource_hash: u64, reason: &DenyReason, cx: &mut App) -> ImageCacheError {
    self.report_problem(resource_hash, &format!("blocked: {reason}"), cx);
    let error = other_error(reason.to_string());
    self.entries.insert(resource_hash, Entry::Failed(error.clone()));
    error
  }

  fn report_problem(&mut self, key: u64, reason: &str, cx: &mut App) {
    // Keep credentials, query strings and embedded data out of the status bar.
    let file = self.resources.get(&key).and_then(|resource| {
      let Resource::Uri(uri) = resource else {
        return None;
      };
      let path = uri.as_ref().split(['?', '#']).next()?;
      let name = path.rsplit('/').next()?;
      (!name.is_empty() && !name.contains([':', '@']) && name.len() <= 120).then_some(name)
    });
    let message = format!("{} {reason}", file.unwrap_or("Image"));
    self.problems.insert(key, message.into());
    // An image can finish during paint, after the status bar was laid out.
    let owner = self.owner;
    cx.defer(move |cx| cx.notify(owner));
  }

  pub(crate) fn problem(&self) -> Option<&gpui_kit::SharedString> {
    self.problems.values().next()
  }

  pub(crate) fn problem_details(&self) -> String {
    self
      .problems
      .iter()
      .map(|(key, message)| match self.entries.get(key) {
        Some(Entry::Failed(ImageCacheError::Io(error))) => format!("{message}: {error}"),
        Some(Entry::Failed(ImageCacheError::Other(error))) if error.chain().len() > 1 => {
          format!("{message}: {}", error.root_cause())
        },
        _ => message.to_string(),
      })
      .collect::<Vec<_>>()
      .join("\n")
  }

  /// A new preview can fix a broken image or remove its reference. Keep
  /// successfully loaded images; ask the policy again for failures still in use.
  pub(crate) fn forget_failures(&mut self) {
    self.entries.retain(|key, entry| {
      if matches!(entry, Entry::Failed(_)) {
        self.problems.remove(key);
        self.resources.remove(key);
        self.notifications.remove(key);
        false
      } else {
        true
      }
    });
  }

  fn insert_ready(&mut self, resource_hash: u64, image: Arc<RenderImage>, cx: &mut App) {
    self.ready.remove(resource_hash);
    let bytes = render_image_bytes(&image);
    self.entries.insert(resource_hash, Entry::Ready(image));
    for oldest in self.ready.insert(resource_hash, bytes, MAX_CACHE_BYTES) {
      if let Some(Entry::Ready(image)) = self.entries.remove(&oldest) {
        cx.drop_image(image, None);
        #[cfg(test)]
        RELEASED_IMAGE_COUNT.fetch_add(1, Ordering::Relaxed);
      }
    }
  }

  fn remove_ready(&mut self, resource_hash: u64, cx: &mut App) {
    if let Some(Entry::Ready(image)) = self.entries.remove(&resource_hash) {
      self.ready.remove(resource_hash);
      cx.drop_image(image, None);
      #[cfg(test)]
      RELEASED_IMAGE_COUNT.fetch_add(1, Ordering::Relaxed);
    } else {
      self.entries.remove(&resource_hash);
    }
  }

  pub(crate) fn release(&mut self, cx: &mut App) {
    for entry in std::mem::take(&mut self.entries).into_values() {
      if let Entry::Ready(image) = entry {
        cx.drop_image(image, None);
        #[cfg(test)]
        RELEASED_IMAGE_COUNT.fetch_add(1, Ordering::Relaxed);
      }
    }
    self.ready = ReadyBudget::default();
    self.resources.clear();
    self.notifications.clear();
    self.problems.clear();
  }

  #[cfg(test)]
  pub(crate) fn entry_for_test(&self, resource: &Resource) -> Option<&Entry> {
    self.entries.get(&hash(resource))
  }
}
#[cfg(test)]
pub(crate) fn reset_released_image_count_for_test() {
  RELEASED_IMAGE_COUNT.store(0, Ordering::Relaxed);
}

#[cfg(test)]
pub(crate) fn released_image_count_for_test() -> usize {
  RELEASED_IMAGE_COUNT.load(Ordering::Relaxed)
}

impl ImageCache for DocumentImageCache {
  fn load(
    &mut self,
    resource: &Resource,
    window: &mut Window,
    cx: &mut App,
  ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
    Self::load(self, resource, window, cx)
  }
}

fn decode_local(path: &Path) -> Result<Arc<RenderImage>, ImageCacheError> {
  let bytes = read_local(path)?;
  decode_bytes(&bytes, path.parent())
}

/// Decode one image; an SVG may read files under `svg_dir` only.
fn decode_bytes(bytes: &[u8], svg_dir: Option<&Path>) -> Result<Arc<RenderImage>, ImageCacheError> {
  match image_decode::decode(bytes, svg_dir) {
    Decoded::Raster(image) => Ok(image),
    Decoded::Unsupported => Err(other_error("is damaged or uses an unsupported format")),
  }
}

fn read_local(path: &Path) -> Result<Vec<u8>, ImageCacheError> {
  let path_metadata = fs::metadata(path).map_err(io_error)?;
  if !path_metadata.is_file() {
    return Err(io_error(std::io::Error::new(
      ErrorKind::InvalidInput,
      "image is not a regular file",
    )));
  }
  let file = File::open(path).map_err(io_error)?;
  let metadata = file.metadata().map_err(io_error)?;
  if !metadata.is_file() {
    return Err(io_error(std::io::Error::new(
      ErrorKind::InvalidInput,
      "image is not a regular file",
    )));
  }
  let mut bytes = Vec::new();

  file
    .take(image_decode::MAX_IMAGE_BYTES.saturating_add(1))
    .read_to_end(&mut bytes)
    .map_err(io_error)?;
  let Ok(size) = u64::try_from(bytes.len()) else {
    return Err(other_error("is too large"));
  };
  if size > image_decode::MAX_IMAGE_BYTES {
    return Err(other_error("is too large"));
  }
  Ok(bytes)
}

fn image_reason(error: &ImageCacheError) -> String {
  match error {
    ImageCacheError::Io(error) => match error.kind() {
      ErrorKind::NotFound => "not found".to_owned(),
      ErrorKind::PermissionDenied => "access denied".to_owned(),
      ErrorKind::InvalidInput => "is not a regular file".to_owned(),
      _ => format!("could not be read: {}", error.kind()),
    },
    ImageCacheError::Other(error) => error.to_string(),
    _ => "could not be loaded".to_owned(),
  }
}

fn fetch_error(error: FetchError) -> ImageCacheError {
  let message = match error {
    FetchError::Status(404 | 410) => "not found",
    FetchError::Status(401 | 403) => "access denied",
    FetchError::Status(_) => "could not be downloaded from the server",
    FetchError::RedirectLeftFamily(_) => "blocked a redirect to another site",
    FetchError::TooManyRedirects => "redirected too many times",
    FetchError::TooLarge => "is too large",
    FetchError::Transport(_) => "could not be downloaded",
  };
  ImageCacheError::Other(Arc::new(gpui_kit::private::anyhow::Error::msg(error).context(message)))
}

fn io_error(error: std::io::Error) -> ImageCacheError {
  ImageCacheError::Io(Arc::new(error))
}

fn other_error(message: impl Into<String>) -> ImageCacheError {
  ImageCacheError::Other(Arc::new(gpui_kit::private::anyhow::anyhow!(message.into())))
}

fn render_image_bytes(image: &RenderImage) -> usize {
  (0..image.frame_count())
    .filter_map(|index| image.as_bytes(index).map(<[u8]>::len))
    .sum()
}

#[derive(Default)]
struct ReadyBudget {
  order: VecDeque<u64>,
  sizes: HashMap<u64, usize>,
  total: usize,
}

impl ReadyBudget {
  fn insert(&mut self, hash: u64, bytes: usize, budget: usize) -> Vec<u64> {
    self.remove(hash);
    self.order.push_back(hash);
    self.sizes.insert(hash, bytes);
    self.total = self.total.saturating_add(bytes);
    self.evict_over(budget)
  }

  fn touch(&mut self, hash: u64) {
    if self.sizes.contains_key(&hash) {
      self.order.retain(|entry| hash != *entry);
      self.order.push_back(hash);
    }
  }

  fn remove(&mut self, hash: u64) {
    if let Some(bytes) = self.sizes.remove(&hash) {
      self.total = self.total.saturating_sub(bytes);
      self.order.retain(|entry| hash != *entry);
    }
  }

  fn evict_over(&mut self, budget: usize) -> Vec<u64> {
    let mut evicted = Vec::new();
    while self.total > budget && self.order.len() > 1 {
      let Some(oldest) = self.order.pop_front() else {
        break;
      };
      if let Some(bytes) = self.sizes.remove(&oldest) {
        self.total = self.total.saturating_sub(bytes);
        evicted.push(oldest);
      }
    }
    evicted
  }
}

#[cfg(test)]
mod ready_budget_tests {
  use super::{MAX_CACHE_BYTES, ReadyBudget};

  #[test]
  fn the_ready_cache_evicts_the_oldest_entry_over_budget() {
    let mut ready = ReadyBudget::default();
    let big = MAX_CACHE_BYTES / 2 + 1;
    let _ = ready.insert(0, big, MAX_CACHE_BYTES);
    let _ = ready.insert(1, big, MAX_CACHE_BYTES);
    let _ = ready.insert(2, big, MAX_CACHE_BYTES);
    assert!(!ready.sizes.contains_key(&0), "the oldest entry is evicted");
    assert!(ready.sizes.contains_key(&2));
    assert!(ready.total <= MAX_CACHE_BYTES + big);
  }
}

#[cfg(all(test, unix))]
mod tests {
  use std::sync::mpsc;
  use std::thread;
  use std::time::Duration;

  #[test]
  fn a_fifo_local_image_is_rejected_without_blocking() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("image.png");
    assert!(std::process::Command::new("mkfifo").arg(&path).status().unwrap().success());
    let (sender, receiver) = mpsc::channel();
    let handle = thread::spawn(move || sender.send(super::read_local(&path)).unwrap());

    let result = receiver.recv_timeout(Duration::from_secs(2)).unwrap();
    handle.join().unwrap();
    assert!(result.is_err());
  }
}
