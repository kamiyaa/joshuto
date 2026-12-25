use std::collections::HashMap;
use std::error::Error;
use std::path::{self, PathBuf};
use std::process::{self, Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::sync::Mutex;
use std::time::SystemTime;
use std::{io, thread};

use allmytoes::{ThumbSize, AMT};
use lazy_static::lazy_static;
use ratatui::layout::Rect;
use ratatui_image::picker::Picker;
use ratatui_image::protocol::Protocol;
use ratatui_image::Resize;

use crate::config::AppConfig;
use crate::config::PreviewOption;
use crate::state::AppState;
use crate::tasks::preview::preview_file::source_modified;
use crate::tasks::{AppEvent, PreviewData};
use crate::tasks::{FilePreview, PreviewFileState};
use crate::ui::{views, AppBackend, PreviewArea};

use super::{TabState, UiState};

lazy_static! {
    static ref GUARD: Mutex<()> = Mutex::new(());
}

/// Cached/in-progress file preview state, keyed by path.
type FilePreviewMetadata = HashMap<path::PathBuf, PreviewFileState>;

/// Manages background threads that generate script- and image-based file previews, plus the
/// cache of their results and the external preview hook state.
pub struct PreviewState {
    // the last preview area (or None if now preview shown) to check if a preview hook script needs
    // to be called
    pub preview_area: Option<PreviewArea>,
    // hashmap of cached previews
    pub previews: FilePreviewMetadata,
    pub image_preview: Option<(PathBuf, Box<Protocol>)>,
    pub sender_script: Sender<(PathBuf, Rect, Option<SystemTime>)>,
    pub sender_image: Option<Sender<(PathBuf, Rect)>>,
    // for telling main thread when previews are ready
    pub event_tx: Sender<AppEvent>,
}

impl PreviewState {
    /// Spawns the script- and (if `picker` is set) image-preview worker threads and returns
    /// the resulting `PreviewState`.
    pub fn new(
        picker: Option<Picker>,
        script: Option<PathBuf>,
        allmytoes: Option<AMT>,
        xdg_thumb_size: ThumbSize,
        event_tx: Sender<AppEvent>,
    ) -> PreviewState {
        let (sender_script, receiver) = mpsc::channel::<(PathBuf, Rect, Option<SystemTime>)>();
        let thread_script_event_tx = event_tx.clone();
        thread::spawn(move || {
            if let Some(ref script) = script {
                for (path, rect, cached_modified) in receiver {
                    PreviewState::spawn_command(
                        path,
                        script.to_path_buf(),
                        rect,
                        cached_modified,
                        thread_script_event_tx.clone(),
                    );
                }
            }
        });

        let (sender_image, receiver) = mpsc::channel::<(PathBuf, Rect)>();
        let sender_image = picker.map(|picker| {
            let thread_image_event_tx = event_tx.clone();
            thread::spawn(move || loop {
                // Get last, or block for next.
                if let Some((path, rect)) = receiver
                    .try_iter()
                    .last()
                    .or_else(|| receiver.iter().next())
                {
                    let thumb_path = if let Some(amt) = &allmytoes {
                        let thumb_result = amt.get(&path, xdg_thumb_size);
                        if let Ok(thumb) = thumb_result {
                            PathBuf::from(thumb.path)
                        } else {
                            path.clone()
                        }
                    } else {
                        path.clone()
                    };
                    let proto = image::ImageReader::open(thumb_path.as_path())
                        .and_then(|reader| reader.decode().map_err(Self::map_io_err))
                        .and_then(|dyn_img| {
                            picker
                                .new_protocol(dyn_img, rect.as_size(), Resize::Fit(None))
                                .map_err(|err| io::Error::other(format!("{err}")))
                        });
                    if let Ok(proto) = proto {
                        let ev = AppEvent::PreviewFile {
                            path,
                            res: Ok(PreviewData::Image(Box::new(proto))),
                        };
                        let _ = thread_image_event_tx.send(ev);
                    }
                } else {
                    // Closed.
                    return;
                }
            });
            sender_image
        });

        PreviewState {
            preview_area: None,
            previews: HashMap::new(),
            image_preview: None,
            sender_script,
            sender_image,
            event_tx,
        }
    }

    /// Kicks off loading both the image and script preview for `path`. A cached script preview is
    /// re-checked against the source file's mtime and regenerated if the file changed.
    pub fn load_preview(&mut self, config: &AppConfig, backend: &AppBackend, path: path::PathBuf) {
        // always load image without cache
        self.set_image_preview(None);
        self.load_preview_image(config, backend, path.clone());

        if !self.previews.contains_key(path.as_path()) {
            // add to loading state
            self.previews
                .insert(path.clone(), PreviewFileState::Loading);
            self.load_preview_script(config, backend, path, None);
            return;
        }

        if let Some(PreviewFileState::Success(preview)) = self.previews.get(path.as_path()) {
            let cached_modified = preview.modified;
            self.load_preview_script(config, backend, path, Some(cached_modified));
        }
    }

    fn spawn_command(
        path: PathBuf,
        script: PathBuf,
        rect: Rect,
        cached_modified: Option<SystemTime>,
        thread_event_tx: Sender<AppEvent>,
    ) {
        let modified = source_modified(&path);
        if cached_modified == Some(modified) {
            return;
        }

        let output = Command::new(script)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .arg("--path")
            .arg(path.as_path())
            .arg("--preview-width")
            .arg(rect.width.to_string())
            .arg("--preview-height")
            .arg(rect.height.to_string())
            .output();

        let res = match output {
            Ok(output) => {
                if output.status.success() {
                    let preview = FilePreview::from_output(output, modified);
                    AppEvent::PreviewFile {
                        path,
                        res: Ok(PreviewData::Script(Box::new(preview))),
                    }
                } else {
                    AppEvent::PreviewFile {
                        path,
                        res: Err(io::Error::other("nonzero status")),
                    }
                }
            }
            Err(err) => AppEvent::PreviewFile {
                path,
                res: Err(io::Error::other(format!("{err}"))),
            },
        };
        let _ = thread_event_tx.send(res);
    }

    /// Returns the cached rendered image preview for `other`, if it's the currently-loaded one.
    pub fn image_preview_ref(&self, other: &path::Path) -> Option<&Protocol> {
        match &self.image_preview {
            Some((path, protocol)) if path == other => Some(protocol.as_ref()),
            _ => None,
        }
    }
    /// Sets (or clears) the currently-loaded image preview.
    pub fn set_image_preview(&mut self, preview: Option<(path::PathBuf, Box<Protocol>)>) {
        self.image_preview = preview;
    }

    /// Requests a script-generated preview for `path`, sizing it to the current preview pane.
    pub fn load_preview_script(
        &self,
        config: &AppConfig,
        backend: &AppBackend,
        path: path::PathBuf,
        cached_modified: Option<SystemTime>,
    ) {
        if let Err(err) = Self::backend_rect(config, backend).and_then(|rect| {
            self.sender_script
                .send((path.clone(), rect, cached_modified))
                .map_err(Self::map_io_err)
        }) {
            let ev = AppEvent::PreviewFile {
                path,
                res: Err(err),
            };
            let _ = self.event_tx.send(ev);
        }
    }

    /// Requests an image preview for `path`, sizing it to the current preview pane, if an
    /// image picker is configured.
    pub fn load_preview_image(
        &self,
        config: &AppConfig,
        backend: &AppBackend,
        path: path::PathBuf,
    ) {
        if let Some(sender) = &self.sender_image {
            if let Err(err) = Self::backend_rect(config, backend)
                .and_then(|rect| sender.send((path.clone(), rect)).map_err(Self::map_io_err))
            {
                let ev = AppEvent::PreviewFile {
                    path,
                    res: Err(err),
                };
                let _ = self.event_tx.send(ev);
            }
        }
    }

    /// Records `preview_area` as the last preview communicated to external preview hook scripts.
    pub fn update_external_preview(&mut self, preview_area: Option<PreviewArea>) {
        self.preview_area = preview_area;
    }

    /// Computes the rectangle the preview pane occupies within `backend`'s current terminal size.
    fn backend_rect(config: &AppConfig, backend: &AppBackend) -> io::Result<Rect> {
        let size = backend.terminal_ref().size()?;
        let area = Rect {
            x: 0,
            y: 1,
            height: size.height - 2,
            width: size.width,
        };

        let display_options = &config.display_options;
        let constraints = &display_options.default_layout;
        let layout = if display_options.show_borders {
            views::calculate_layout_with_borders(area, constraints)
        } else {
            views::calculate_layout(area, constraints)
        };
        Ok(layout[2])
    }

    #[inline]
    fn map_io_err(err: impl Error) -> io::Error {
        io::Error::other(format!("{err}"))
    }
}

/// Calls the "preview removed hook script" if it's configured.
pub fn call_preview_removed_hook(preview_options: &PreviewOption) {
    let preview_removed_hook_script = preview_options.preview_removed_hook_script.as_ref();
    if let Some(hook_script) = preview_removed_hook_script {
        let hook_script = hook_script.to_path_buf();
        let _ = thread::spawn(|| {
            let _ = process::Command::new(hook_script).status();
        });
    }
}

/// Updates the external preview to the current preview in Joshuto.
///
/// The function checks if the current preview content is the same as the preview content which
/// has been last communicated to an external preview logic with the preview hook scripts.
/// If the preview content has changed, one of the hook scripts is called. Either the "preview
/// shown hook", if a preview is shown in Joshuto, or the "preview removed hook", if Joshuto has
/// changed from an entry with preview to an entry without a preview.
///
/// This function shall be called each time a change of Joshuto's preview can be expected.
/// (As of now, it's called in each cycle of the main loop.)
pub fn calculate_external_preview(
    tab_state: &TabState,
    preview_state: &PreviewState,
    ui_state: &UiState,
    preview_options: &PreviewOption,
) -> Option<PreviewArea> {
    let layout = &ui_state.layout;
    let preview_area = views::calculate_preview(tab_state, preview_state, layout[2]);
    match preview_area.as_ref() {
        Some(new_preview_area) => {
            let should_preview = if let Some(old) = &preview_state.preview_area {
                new_preview_area.file_preview_path != old.file_preview_path
                    || new_preview_area.preview_area != old.preview_area
            } else {
                true
            };
            if should_preview {
                call_preview_shown_hook(new_preview_area.clone(), preview_options)
            }
        }
        None => {
            if preview_state.preview_area.is_some() {
                call_preview_removed_hook(preview_options)
            }
        }
    }
    preview_area
}
/// Calls the "preview shown hook script" if it's configured.
///
/// This method takes the current preview area as argument to check for both, the path of the
/// currently previewed file and the geometry of the preview area.
fn call_preview_shown_hook(preview_area: PreviewArea, preview_options: &PreviewOption) {
    let preview_shown_hook_script = preview_options.preview_shown_hook_script.as_ref();
    if let Some(hook_script) = preview_shown_hook_script {
        let hook_script = hook_script.to_path_buf();
        let _ = thread::spawn(move || {
            let _ = process::Command::new(hook_script.as_path())
                .arg(preview_area.file_preview_path.as_path())
                .arg(preview_area.preview_area.x.to_string())
                .arg(preview_area.preview_area.y.to_string())
                .arg(preview_area.preview_area.width.to_string())
                .arg(preview_area.preview_area.height.to_string())
                .status();
        });
    }
}

/// Remove the external preview, if any is present.
///
/// If the last preview hook script called was the "preview shown hook", this function will
/// call the "preview removed hook" to remove any external preview.
/// Otherwise it won't do anything.
///
/// To restore the external preview, `update_external_preview` is called which will detect the
/// difference and call the "preview shown hook" again for the current preview (if any).
///
/// This function can be called if an external preview shall be temporarily removed, for example
/// when entering the help screen.
pub fn remove_external_preview(app_state: &mut AppState) {
    if app_state.state.preview_state.preview_area.take().is_some() {
        let preview_options = &app_state.config.preview_options;
        call_preview_removed_hook(preview_options);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    use ratatui::layout::Rect;

    use super::*;

    fn next_preview(rx: &mpsc::Receiver<AppEvent>) -> FilePreview {
        match rx.try_recv().expect("expected a preview event") {
            AppEvent::PreviewFile {
                res: Ok(PreviewData::Script(preview)),
                ..
            } => *preview,
            event => panic!("unexpected event: {event:?}"),
        }
    }

    #[test]
    fn file_preview_reloads_after_source_changes() {
        let dir =
            std::env::temp_dir().join(format!("joshuto-preview-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();

        let file = dir.join("file.txt");
        fs::write(&file, "first").unwrap();

        let script = dir.join("preview.sh");
        fs::write(&script, "#!/bin/sh\ncat \"$2\"\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let (tx, rx) = mpsc::channel();
        let rect = Rect::new(0, 0, 80, 24);

        // Initial load generates the preview and records the source file's mtime.
        PreviewState::spawn_command(file.clone(), script.clone(), rect, None, tx.clone());
        let first = next_preview(&rx);
        assert_eq!(first.output, "first");
        let original_modified = source_modified(&file);
        assert_eq!(first.modified, original_modified);

        // Re-checking an unchanged file does not regenerate the preview.
        PreviewState::spawn_command(
            file.clone(),
            script.clone(),
            rect,
            Some(original_modified),
            tx.clone(),
        );
        assert!(rx.try_recv().is_err());

        // Editing the file regenerates the cached preview and records the new mtime.
        fs::write(&file, "second").unwrap();
        let changed_modified = original_modified + Duration::from_secs(1);
        fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(changed_modified)
            .unwrap();

        PreviewState::spawn_command(
            file.clone(),
            script.clone(),
            rect,
            Some(original_modified),
            tx,
        );
        let second = next_preview(&rx);
        assert_eq!(second.output, "second");
        assert_eq!(second.modified, changed_modified);

        fs::remove_dir_all(&dir).unwrap();
    }
}
