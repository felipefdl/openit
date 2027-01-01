use super::{DocumentView, Mode, schema_pick_from_settings};
use crate::actions::{RevealFile, Save, SaveAs};
use crate::image_cache::DocumentImageCache;
use crate::schema_complete;
use crate::session::{Conflict, DocumentSession, PromptKind, SaveTarget};
use gpui_kit::{Context, PromptLevel, Task, Window};
use std::path::PathBuf;

impl DocumentView {
  fn save_panel_open(&mut self, cx: &mut Context<Self>) -> bool {
    if self.session.prompt != Some(PromptKind::SaveAs) {
      return false;
    }
    self.show_notice(crate::window::SAVE_PANEL_OPEN.into(), None, cx);
    true
  }

  pub fn save(&mut self, _: &Save, window: &mut Window, cx: &mut Context<Self>) {
    if self.save_panel_open(cx) {
      return;
    }
    self.begin_save(window, cx).detach();
  }

  /// Resolve only once all panels have been answered. A close or quit must not
  /// start draining the write queue while a destination is still undecided.
  pub(crate) fn begin_save(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Task<bool> {
    if self.session.closing || self.session.prompt.is_some() || self.session.close_prompt_pending {
      return Task::ready(false);
    }
    if self.notice.take().is_some() {
      cx.notify();
    }
    if self.session.saving {
      self.session.pending_save = true;
      return Task::ready(true);
    }
    if !self.session.has_path() {
      return self.choose_destination(window, cx);
    }
    if let Some(conflict) = self.session.conflict {
      return self.resolve_conflict(conflict, window, cx);
    }
    DocumentSession::write_view(self, SaveTarget::Current, cx);
    Task::ready(true)
  }

  fn resolve_conflict(&mut self, conflict: Conflict, window: &mut Window, cx: &mut Context<Self>) -> Task<bool> {
    self.session.prompt = Some(PromptKind::Overwrite);
    let observed = self.session.observed_disk;
    let detail = match conflict {
      Conflict::Deleted => "Overwrite recreates the file. Save As lets you choose another location.",
      Conflict::Changed | Conflict::ChangedWhileClosed => {
        "Overwrite replaces the file on disk. Reload from Disk discards your edits. Save As keeps both versions."
      },
    };
    let answer = window.prompt(
      PromptLevel::Warning,
      &format!("{}: {}", self.title(), conflict.message()),
      Some(detail),
      &["Overwrite", "Reload from Disk", "Save As...", "Cancel"],
      cx,
    );
    cx.spawn_in(window, async move |this, cx| {
      let response = answer.await;
      let next = this.update_in(cx, |view, window, cx| {
        view.session.prompt = None;
        match response {
          Ok(0) => {
            DocumentSession::write_view(view, SaveTarget::Overwrite(observed), cx);
            Task::ready(true)
          },
          Ok(2) => view.choose_destination(window, cx),
          _ => {
            DocumentSession::abandon_close(view, cx);
            if response == Ok(1) {
              view.session.reload(window, cx);
            }
            Task::ready(false)
          },
        }
      });
      match next {
        Ok(next) => next.await,
        Err(_) => false,
      }
    })
  }

  pub(super) fn save_as(&mut self, _: &SaveAs, window: &mut Window, cx: &mut Context<Self>) {
    if self.save_panel_open(cx)
      || self.session.closing
      || self.session.prompt.is_some()
      || self.session.close_after_save
    {
      return;
    }
    if self.notice.take().is_some() {
      cx.notify();
    }
    self.choose_destination(window, cx).detach();
  }

  fn choose_destination(&mut self, window: &Window, cx: &Context<Self>) -> Task<bool> {
    self.session.prompt = Some(PromptKind::SaveAs);
    let directory = self
      .session
      .base_dir()
      .or_else(dirs::document_dir)
      .or_else(dirs::home_dir)
      .unwrap_or_else(|| PathBuf::from("."));
    let suggested = self
      .path()
      .file_name()
      .and_then(|name| name.to_str())
      .unwrap_or_else(|| match self.language() {
        "markdown" => "Untitled.md",
        "json" => "Untitled.json",
        _ => "Untitled.txt",
      });
    let prompt = cx.prompt_for_new_path(&directory, Some(suggested));
    let previous = self.session.chain_drained(cx);
    cx.spawn_in(window, async move |this, cx| {
      let answer = prompt.await;
      previous.await;
      this
        .update_in(cx, |view, window, cx| {
          view.session.prompt = None;
          if view
            .notice
            .as_ref()
            .is_some_and(|notice| notice.message == crate::window::SAVE_PANEL_OPEN)
          {
            view.notice = None;
            cx.notify();
          }
          view.focus_surface(window, cx);
          match answer {
            Ok(Ok(Some(path))) => {
              DocumentSession::write_view(view, SaveTarget::SaveAs(path), cx);
              return true;
            },
            Ok(Err(error)) => view.session.last_error = Some(format!("Save As failed: {error}")),
            Err(error) => tracing::debug!(%error, "save panel closed without an answer"),
            Ok(Ok(None)) => {},
          }
          DocumentSession::abandon_close(view, cx);
          cx.notify();
          false
        })
        .unwrap_or(false)
    })
  }

  /// All path-dependent UI changes happen together, only after a successful write.
  pub(crate) fn adopt_saved_path(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    self.reported_dirty = None;
    crate::app_state::record_recent(self.path(), cx);
    self.language_override = None;
    self.changes = None;
    self.schema_validate_task = None;
    self.schema_apply_task = None;
    self.schema_ask_opened = false;
    self.schema_pick = schema_pick_from_settings(self.path(), cx);
    if self.image_cache.read(cx).base_dir.as_deref() != self.path().parent() {
      self.image_cache = DocumentImageCache::new(self.session.base_dir(), self.requests.clone(), cx.entity_id(), cx);
      DocumentImageCache::observe_release(&self.image_cache, cx);
    }
    self.apply_language(window, cx);
    if let Some(editor) = &self.editor {
      let family = self.json_family();
      editor.update(cx, |state, cx| {
        state.lsp_mut().completion_provider = None;
        if let Some(family) = family {
          schema_complete::install(state, self.schema_cache.clone(), family);
        }
        state.refresh(cx);
      });
      self.apply_schema_issues(self.session.revision, Vec::new(), cx);
    }
    self.start_schema_validation(window, cx);
    if self.mode == Mode::Preview {
      self.focus_surface(window, cx);
    }
  }

  pub(super) fn reveal_file(&mut self, _: &RevealFile, _: &mut Window, cx: &mut Context<Self>) {
    cx.reveal_path(self.path());
  }
}
