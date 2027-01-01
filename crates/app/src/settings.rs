//! Application settings loading, serialized persistence, and change watching.

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use futures::{FutureExt as _, future::Shared};
use gpui_kit::{App, AppContext, BorrowAppContext, Global, Task};
use openit_core::settings::Settings;
use openit_core::watch::{FileWatch, Fingerprint};

const SETTINGS_SETTLE: Duration = Duration::from_millis(150);

/// How long after the last edit autosave writes.
pub const AUTOSAVE_DELAY: Duration = Duration::from_secs(1);
/// The loaded settings, shared by every window.
pub struct AppSettings(pub Settings);

impl Global for AppSettings {}

/// Shown in every window until the settings file is readable and writable.
pub(crate) fn warning(cx: &App) -> Option<gpui_kit::Div> {
  use gpui_kit::component::ActiveTheme as _;
  use gpui_kit::{ParentElement as _, Styled as _, div};

  let error = cx.try_global::<SettingsStore>()?.last_error()?;
  Some(
    div()
      .flex_shrink_0()
      .bg(cx.theme().background)
      .text_color(cx.theme().danger)
      .text_sm()
      .px_3()
      .py_1()
      .child(format!("Settings changes are not saved. {error}")),
  )
}

/// Application-wide settings persistence and self-write tracking.
pub struct SettingsStore {
  path: Option<PathBuf>,
  /// A malformed file can only be replaced by its author, never by our writer.
  blocked: bool,
  /// Bumped every time the pump loads settings from the file on disk.
  file_generation: u64,
  /// Snapshot before the first local change still waiting to reach disk.
  before_edits: Option<Settings>,
  last_write_fingerprint: Option<Fingerprint>,
  last_error: Option<String>,
  write_task: Option<Shared<Task<()>>>,
}

impl Global for SettingsStore {}

impl Default for SettingsStore {
  fn default() -> Self {
    Self::new(Settings::default_path())
  }
}

impl SettingsStore {
  /// Create a settings store writing to `path`.
  pub const fn new(path: Option<PathBuf>) -> Self {
    Self {
      path,
      blocked: false,
      file_generation: 0,
      before_edits: None,
      last_write_fingerprint: None,
      last_error: None,
      write_task: None,
    }
  }

  /// Keep the launch error visible even before the first change in the app.
  pub(crate) fn load(path: Option<PathBuf>, cx: &mut App) {
    let mut store = Self::new(path);
    let settings = match store.path.as_deref().map(Settings::load).transpose() {
      Ok(settings) => settings.unwrap_or_default(),
      Err(error) => {
        store.failed(&error);
        Settings::default()
      },
    };
    cx.set_global(AppSettings(settings));
    cx.set_global(store);
  }

  fn failed(&mut self, error: &openit_core::Error) {
    self.blocked = matches!(error, openit_core::Error::SettingsFormat { .. });
    let message = match error {
      openit_core::Error::SettingsFormat { source, .. } => {
        let detail = source.to_string();
        let location = detail.lines().next().unwrap_or_default();
        format!("settings.toml: {location}. {}", source.message())
      },
      _ => error.to_string(),
    };
    tracing::error!(%message, "settings unavailable");
    self.last_error = Some(message);
  }

  fn schedule(&mut self, cx: &App) {
    if !self.blocked
      && self.write_task.is_none()
      && let Some(path) = self.path.clone()
      && let Some(before) = self.before_edits.take()
    {
      self.write_task = Some(spawn_settings_writer(path, before, cx).shared());
    }
  }

  /// Open the actual file for editing, including when it needs repair.
  pub(crate) fn open(cx: &App) {
    let Some(path) = cx.global::<Self>().path.clone() else {
      crate::window::show_error(
        "Cannot open settings.toml".into(),
        "No configuration folder is available.".into(),
        cx,
      );
      return;
    };
    let settings = cx.global::<AppSettings>().0.clone();
    cx.spawn(async move |cx| {
      let result = cx
        .background_spawn({
          let path = path.clone();
          async move { settings.create_if_missing(&path) }
        })
        .await;
      cx.update(|cx| match result {
        Ok(()) => crate::window::apply_open_request(vec![path], cx),
        Err(error) => crate::window::show_error("Cannot open settings.toml".into(), error.to_string(), cx),
      });
    })
    .detach();
  }

  /// Update the application settings and enqueue one coalescing write.
  pub fn update(cx: &mut App, update: impl FnOnce(&mut Settings)) {
    if !cx.has_global::<AppSettings>() {
      cx.set_global(AppSettings(Settings::default()));
    }
    if !cx.has_global::<Self>() {
      cx.set_global(Self::default());
    }
    cx.update_global::<Self, _>(|store, cx| {
      if store.path.is_some() && store.write_task.is_none() && store.before_edits.is_none() {
        store.before_edits = Some(cx.global::<AppSettings>().0.clone());
      }
      cx.update_global::<AppSettings, _>(|settings, _| update(&mut settings.0));
      store.schedule(cx);
    });
  }

  #[cfg(test)]
  pub(crate) fn set_path(cx: &mut App, path: PathBuf) {
    if !cx.has_global::<Self>() {
      cx.set_global(Self::new(Some(path)));
      return;
    }
    cx.update_global::<Self, _>(|store, _| {
      store.path = Some(path);
      store.last_write_fingerprint = None;
    });
  }

  pub(crate) fn pending_write(&self) -> Option<Shared<Task<()>>> {
    self.write_task.clone()
  }

  /// How many times settings have been loaded from the settings file.
  pub(crate) const fn file_generation(&self) -> u64 {
    self.file_generation
  }

  pub(crate) fn last_error(&self) -> Option<&str> {
    self.last_error.as_deref()
  }

  fn skips_reload(&self, fingerprint: Option<Fingerprint>) -> bool {
    fingerprint.is_some() && self.last_write_fingerprint == fingerprint
  }
}

fn spawn_settings_writer(path: PathBuf, mut before: Settings, cx: &App) -> Task<()> {
  cx.spawn(async move |cx| {
    loop {
      let settings = cx.read_global::<AppSettings, _>(|app, _| app.0.clone());
      let (baseline, snapshot, result) = cx
        .background_spawn({
          let path = path.clone();
          async move {
            let result = settings.save_changes(&path, &before);
            (before, settings, result)
          }
        })
        .await;
      before = baseline;
      let again = cx.update_global::<SettingsStore, _>(|store, cx| {
        match result {
          Ok((fingerprint, merged)) => {
            store.last_write_fingerprint = Some(fingerprint);
            store.last_error = None;
            store.blocked = false;
            let latest = &cx.global::<AppSettings>().0;
            let pending = latest != &snapshot;
            if let Some(mut disk) = merged {
              if pending {
                before = disk.clone();
                disk.apply_changes(&snapshot, latest);
              }
              store.file_generation = store.file_generation.wrapping_add(1);
              cx.set_global(AppSettings(disk));
            } else if pending {
              before = snapshot;
            }
            if pending {
              return true;
            }
          },
          Err(error) => {
            store.before_edits = Some(std::mem::take(&mut before));
            store.failed(&error);
          },
        }
        store.write_task = None;
        cx.refresh_windows();
        false
      });
      if !again {
        break;
      }
    }
  })
}

#[expect(
  dead_code,
  reason = "the global keeps the settings watcher and reload task alive"
)]
pub struct SettingsWatch {
  watcher: Option<FileWatch>,
  task: Task<()>,
}

impl Global for SettingsWatch {}

/// Load settings changes from `path` after a short debounce and update the global.
pub fn watch_settings(path: PathBuf, cx: &mut App) {
  let Some(config_dir) = path.parent() else {
    tracing::warn!("settings path has no parent; settings file not watched");
    return;
  };
  if let Err(error) = fs::create_dir_all(config_dir) {
    tracing::warn!(%error, "settings directory unavailable; settings file not watched");
    return;
  }
  let (tx, rx) = async_channel::bounded::<()>(1);
  match FileWatch::new(&path, move || {
    let _ = tx.try_send(());
  }) {
    Ok(watch) => {
      let task = spawn_settings_pump(path, rx, cx);
      cx.set_global(SettingsWatch { watcher: Some(watch), task });
    },
    Err(error) => {
      tracing::warn!(%error, "settings file not watched");
    },
  }
}

/// Reapply local edits on top of a repaired file, not on top of launch defaults.
fn spawn_settings_pump(path: PathBuf, rx: async_channel::Receiver<()>, cx: &App) -> Task<()> {
  cx.spawn(async move |cx| {
    while rx.recv().await.is_ok() {
      cx.background_executor().timer(SETTINGS_SETTLE).await;
      while rx.try_recv().is_ok() {}
      // Don't drop a notification that raced a write. Wait for the writer
      // to publish its merged result, then read the latest file, not a
      // snapshot that predates the write.
      let (loaded, fingerprint) = loop {
        if let Some(pending) = cx.read_global::<SettingsStore, _>(|store, _| store.pending_write()) {
          pending.await;
        }
        let last_write = cx.read_global::<SettingsStore, _>(|store, _| store.last_write_fingerprint);
        let result = cx
          .background_spawn({
            let path = path.clone();
            async move {
              let fingerprint = Fingerprint::of(&path).ok();
              (Settings::load(&path), fingerprint)
            }
          })
          .await;
        if cx.read_global::<SettingsStore, _>(|store, _| {
          store.write_task.is_none() && last_write == store.last_write_fingerprint
        }) {
          break result;
        }
      };
      cx.update_global::<SettingsStore, _>(|store, cx| {
        match loaded {
          Ok(mut settings) => {
            if store.last_error.is_none() && store.skips_reload(fingerprint) {
              return;
            }
            store.last_write_fingerprint = None;
            store.file_generation = store.file_generation.wrapping_add(1);
            store.last_error = None;
            store.blocked = false;
            if let Some(before) = store.before_edits.take() {
              let repaired = settings.clone();
              settings.apply_changes(&before, &cx.global::<AppSettings>().0);
              if repaired != settings {
                store.before_edits = Some(repaired);
                store.schedule(cx);
              }
            }
            cx.set_global(AppSettings(settings));
          },
          Err(error) => store.failed(&error),
        }
        cx.refresh_windows();
      });
    }
  })
}

#[cfg(test)]
pub(crate) fn watch_settings_for_test(path: PathBuf, cx: &gpui_kit::TestAppContext) -> async_channel::Sender<()> {
  let (tx, rx) = async_channel::bounded::<()>(1);
  let task = cx.update(|cx| spawn_settings_pump(path, rx, cx));
  cx.update(|cx| {
    cx.set_global(SettingsWatch { watcher: None, task });
  });
  tx
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::time::Duration;

  use gpui_kit::TestAppContext;
  use openit_core::settings::Settings;

  use super::{AppSettings, SettingsStore, watch_settings_for_test};

  #[gpui_kit::test]
  fn startup_typo_preserves_the_file_and_edits_resume_on_repair(cx: &TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    let broken = "autosave = true\nallow_remote = ?\n";
    fs::write(&path, broken).unwrap();
    cx.update(|cx| {
      gpui_kit::init(cx);
      SettingsStore::load(Some(path.clone()), cx);
      crate::attach_shell_actions(cx);
      cx.dispatch_action(&crate::actions::ToggleWrapCode);
    });
    cx.run_until_parked();
    assert_eq!(fs::read_to_string(&path).unwrap(), broken);
    assert!(cx.read_global::<SettingsStore, _>(|store, _| store.last_error().unwrap().contains("line 2")));
    assert!(cx.read_global::<AppSettings, _>(|settings, _| settings.0.wrap_code));

    let sender = watch_settings_for_test(path.clone(), cx);
    fs::write(&path, "autosave = true\nallow_remote = false\n").unwrap();
    sender.try_send(()).unwrap();
    cx.executor().advance_clock(Duration::from_millis(150));
    cx.run_until_parked();
    let saved = Settings::load(&path).unwrap();
    assert!(saved.wrap_code && saved.autosave);
    assert!(cx.read_global::<SettingsStore, _>(|store, _| store.last_error().is_none()));
  }

  #[gpui_kit::test]
  fn live_typo_keeps_the_last_good_settings_and_blocks_writes(cx: &TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    fs::write(&path, "wrap_code = true\n").unwrap();
    cx.update(|cx| {
      gpui_kit::init(cx);
      SettingsStore::load(Some(path.clone()), cx);
      crate::attach_shell_actions(cx);
    });
    let sender = watch_settings_for_test(path.clone(), cx);
    let broken = "wrap_code = true\nautosave = 3\n";
    fs::write(&path, broken).unwrap();
    sender.try_send(()).unwrap();
    cx.executor().advance_clock(Duration::from_millis(150));
    cx.run_until_parked();
    assert!(cx.read_global::<SettingsStore, _>(|store, _| store.last_error().unwrap().contains("line 2")));
    cx.update(|cx| cx.dispatch_action(&crate::actions::ToggleAutosave));
    cx.run_until_parked();
    assert!(cx.read_global::<AppSettings, _>(|settings, _| settings.0.wrap_code && settings.0.autosave));
    assert_eq!(fs::read_to_string(&path).unwrap(), broken);
  }

  #[expect(
    clippy::needless_pass_by_ref_mut,
    reason = "GPUI test setup uses a mutable application context"
  )]
  #[gpui_kit::test]
  fn settings_reload_updates_the_global_after_a_file_change(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    cx.update(|cx| {
      cx.set_global(AppSettings(Settings::default()));
      cx.set_global(SettingsStore::new(None));
    });
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    let sender = watch_settings_for_test(path.clone(), cx);

    fs::write(&path, "autosave = true\n").unwrap();
    sender.try_send(()).unwrap();
    cx.executor().advance_clock(Duration::from_millis(150));
    cx.run_until_parked();

    assert!(cx.read_global::<AppSettings, _>(|settings, _| settings.0.autosave));
  }

  #[gpui_kit::test]
  fn a_watcher_event_for_the_store_write_does_not_replace_global_settings(cx: &TestAppContext) {
    cx.update(gpui_kit::init);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    cx.update(|cx| {
      cx.set_global(AppSettings(Settings::default()));
      cx.set_global(SettingsStore::new(Some(path.clone())));
      SettingsStore::update(cx, |settings| settings.autosave = true);
    });
    cx.run_until_parked();
    assert!(Settings::load(&path).unwrap().autosave);

    cx.update(|cx| cx.set_global(AppSettings(Settings::default())));
    let sender = watch_settings_for_test(path.clone(), cx);
    sender.try_send(()).unwrap();
    cx.executor().advance_clock(Duration::from_millis(150));
    cx.run_until_parked();

    assert!(!cx.read_global::<AppSettings, _>(|settings, _| settings.0.autosave));

    fs::write(&path, "autosave = true\nallow_remote = true\n").unwrap();
    sender.try_send(()).unwrap();
    cx.executor().advance_clock(Duration::from_millis(150));
    cx.run_until_parked();

    assert!(cx.read_global::<AppSettings, _>(|settings, _| settings.0.allow_remote));
  }

  #[gpui_kit::test]
  fn a_pending_settings_write_merges_an_external_edit_before_the_watcher_runs(cx: &TestAppContext) {
    cx.update(gpui_kit::init);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    let family = openit_core::resource::DomainFamily::of_host("example.org");
    cx.update(|cx| {
      cx.set_global(AppSettings(Settings::default()));
      cx.set_global(SettingsStore::new(Some(path.clone())));
      SettingsStore::update(cx, |settings| settings.allow_family(&family));
    });
    let sender = watch_settings_for_test(path.clone(), cx);
    fs::write(&path, "allow_remote = true\n").unwrap();
    sender.try_send(()).unwrap();
    cx.executor().advance_clock(Duration::from_millis(150));
    cx.run_until_parked();

    let settings = Settings::load(&path).unwrap();
    assert!(settings.allow_remote);
    assert_eq!(settings, cx.read_global::<AppSettings, _>(|app, _| app.0.clone()));
    assert!(settings.allowed_domains.iter().any(|domain| domain == "example.org"));
    assert!(cx.read_global::<AppSettings, _>(|settings, _| {
      settings.0.allowed_domains.iter().any(|domain| domain == "example.org")
    }));
  }

  #[cfg(unix)]
  #[gpui_kit::test]
  fn a_failed_settings_write_is_visible_and_clears_after_success(cx: &TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;

    cx.update(gpui_kit::init);
    let dir = tempfile::tempdir().unwrap();
    let read_only = dir.path().join("read-only");
    fs::create_dir(&read_only).unwrap();
    let path = read_only.join("settings.toml");
    fs::create_dir(&path).unwrap();
    fs::set_permissions(&read_only, fs::Permissions::from_mode(0o555)).unwrap();
    cx.update(|cx| {
      cx.set_global(AppSettings(Settings::default()));
      cx.set_global(SettingsStore::new(Some(path.clone())));
      SettingsStore::update(cx, |settings| settings.allow_remote = true);
    });
    cx.run_until_parked();

    assert!(cx.read_global::<SettingsStore, _>(|store, _| store.last_error().is_some()));

    fs::set_permissions(&read_only, fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_dir(&path).unwrap();
    cx.update(|cx| SettingsStore::update(cx, |settings| settings.allow_remote = true));
    cx.run_until_parked();

    assert!(cx.read_global::<SettingsStore, _>(|store, _| store.last_error().is_none()));
    assert!(Settings::load(&path).unwrap().allow_remote);
  }
}
