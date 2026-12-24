use std::path;

use crate::app_command::commands::{quit, reload};
use crate::config::AppConfig;
use crate::config::ProgramEntry;
use crate::error::{AppError, AppErrorCode, AppResult};
use crate::fs::{AppDirEntry, AppDirectoryList};
use crate::state::AppState;
use crate::ui::views::DummyListener;
use crate::ui::views::TuiTextField;
use crate::ui::AppBackend;
use crate::utils::mimetype::get_mimetype;
use crate::utils::process::{execute_and_wait, fork_execute};

use super::change_directory;

use crate::global::APP_MIMETYPE;

/// Looks up configured `open_with` programs for `path`, by extension first, falling back to
/// detected MIME type (and subtype).
fn _get_options<'a>(path: &path::Path, config: &AppConfig) -> Vec<&'a ProgramEntry> {
    let mut options: Vec<&ProgramEntry> = Vec::new();

    if let Some(entries) = path
        .extension()
        .and_then(|ext| ext.to_str())
        .and_then(|ext| {
            if config.case_insensitive_ext {
                APP_MIMETYPE.app_list_for_ext(&ext.to_lowercase())
            } else {
                APP_MIMETYPE.app_list_for_ext(ext)
            }
        })
    {
        options.extend(entries);
        return options;
    }

    if let Ok(file_mimetype) = get_mimetype(path) {
        if let Some(entry) = APP_MIMETYPE.app_list_for_mimetype(file_mimetype.get_type()) {
            match entry.subtypes.get(file_mimetype.get_subtype()) {
                Some(entries) => {
                    options.extend(entries);
                    return options;
                }
                None => {
                    let entries = &entry.app_list;
                    options.extend(entries);
                    return options;
                }
            }
        }
    }
    options
}

/// Runs `option` on `files`, forking detached if configured, or blocking with the terminal
/// released otherwise.
fn _open_with_entry<S>(
    app_state: &mut AppState,
    backend: &mut AppBackend,
    option: &ProgramEntry,
    files: &[S],
) -> std::io::Result<()>
where
    S: AsRef<std::ffi::OsStr>,
{
    if option.get_fork() {
        let (child_id, handle) = fork_execute(option, files, app_state.clone_event_tx())?;
        app_state.state.thread_pool.push_child(child_id, handle);
    } else {
        backend.terminal_drop();
        let res = execute_and_wait(option, files);
        backend.terminal_restore()?;
        res?;
    }
    Ok(())
}

/// Opens `path` via the system's `xdg-open` equivalent, optionally forking detached.
fn _open_with_xdg(
    app_state: &mut AppState,
    backend: &mut AppBackend,
    path: &path::Path,
) -> std::io::Result<()> {
    if app_state.config.xdg_open_fork {
        open::that_in_background(path);
    } else {
        backend.terminal_drop();
        let handle = open::that_in_background(path);
        let result = handle.join();
        backend.terminal_restore()?;
        if let Ok(result) = result {
            result?;
        }
    }
    Ok(())
}

/// Implements `open_with` (with no explicit index): prompts for a program, either picking a
/// listed option by number or running an arbitrary typed command.
fn _open_with_helper<S>(
    app_state: &mut AppState,
    backend: &mut AppBackend,
    options: Vec<&ProgramEntry>,
    files: &[S],
) -> std::io::Result<()>
where
    S: AsRef<std::ffi::OsStr>,
{
    const PROMPT: &str = "open_with ";

    let user_input: Option<String> = {
        app_state.flush_event();

        let menu_options: Vec<String> = options
            .iter()
            .enumerate()
            .map(|(i, e)| format!("  {} | {}", i, e))
            .collect();

        let mut listener = DummyListener {};
        TuiTextField::default()
            .prompt(":")
            .prefix(PROMPT)
            .menu_items(menu_options.iter().map(|s| s.as_str()))
            .get_input(app_state, backend, &mut listener)
    };
    match user_input.as_ref() {
        Some(user_input) if user_input.starts_with(PROMPT) => {
            let user_input = &user_input[PROMPT.len()..];

            match user_input.parse::<usize>() {
                Ok(n) if n >= options.len() => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "option does not exist".to_string(),
                    ))
                }
                Ok(n) => {
                    let option = &options[n];
                    _open_with_entry(app_state, backend, option, files)?;
                }
                Err(_) => {
                    let mut args_iter = user_input.split_whitespace();
                    if let Some(cmd) = args_iter.next() {
                        backend.terminal_drop();
                        let mut option = ProgramEntry::new(String::from(cmd));
                        option.args(args_iter);
                        let res = execute_and_wait(&option, files);
                        backend.terminal_restore()?;
                        res?
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// Implements `open`: changes into the current entry if it's a directory, otherwise opens it
/// (and any other selected files) with the first working configured program, `xdg-open`, or an
/// interactive prompt, in that order of preference.
pub fn open(app_state: &mut AppState, backend: &mut AppBackend) -> AppResult {
    let curr_list = app_state.state.tab_state.curr_tab_ref().curr_list_ref();
    let entry = curr_list.and_then(|s| s.curr_entry_ref().cloned());

    match entry {
        None => (),
        Some(entry) if entry.file_path().is_dir() => {
            let path = entry.file_path().to_path_buf();
            change_directory::cd(path.as_path(), app_state, true)?;
            reload::soft_reload_curr_tab(app_state)?;
        }
        Some(entry) => {
            if app_state.args.file_chooser {
                return quit::quit_with_action(app_state, quit::QuitAction::OutputSelectedFiles);
            }

            let paths = curr_list.map_or_else(Vec::new, |s| s.iter_selected().cloned().collect());
            let (path, files) = if paths.is_empty() {
                (entry.file_path(), vec![entry.file_name()])
            } else {
                (
                    paths.first().unwrap().file_path(),
                    paths.iter().map(|e| e.file_name()).collect(),
                )
            };
            let options = _get_options(path, &app_state.config);
            let option = options.iter().find(|option| option.program_exists());

            if let Some(option) = option {
                _open_with_entry(app_state, backend, option, &files)?;
            } else if app_state.config.xdg_open {
                _open_with_xdg(app_state, backend, path)?;
            } else {
                _open_with_helper(app_state, backend, options, &files)?;
            }
        }
    }
    Ok(())
}

/// Returns the entries an `open_with` command acts on: the selected entries, or the entry under
/// the cursor when nothing is selected.
fn _open_with_entries(list: Option<&AppDirectoryList>) -> Vec<AppDirEntry> {
    list.map_or_else(Vec::new, |list| {
        list.selected_or_current().into_iter().cloned().collect()
    })
}

/// Implements `open_with` with an explicit index: opens the selected files, or the entry under
/// the cursor if none are selected, with the `index`-th configured program for their type.
pub fn open_with_index(
    app_state: &mut AppState,
    backend: &mut AppBackend,
    index: usize,
) -> AppResult {
    let entries = _open_with_entries(app_state.state.tab_state.curr_tab_ref().curr_list_ref());

    if entries.is_empty() {
        return Err(AppError::new(
            AppErrorCode::Io,
            String::from("No files selected"),
        ));
    }
    let files: Vec<&str> = entries.iter().map(|e| e.file_name()).collect();
    let options = _get_options(entries[0].file_path(), &app_state.config);

    if index >= options.len() {
        return Err(AppError::new(
            AppErrorCode::Io,
            "option does not exist".to_string(),
        ));
    }

    let option = &options[index];
    _open_with_entry(app_state, backend, option, &files)?;
    Ok(())
}

/// Implements `open_with` in interactive mode: always prompts for which program to open the
/// selected files (or the entry under the cursor if none are selected) with, regardless of any
/// working configured default.
pub fn open_with_interactive(app_state: &mut AppState, backend: &mut AppBackend) -> AppResult {
    let entries = _open_with_entries(app_state.state.tab_state.curr_tab_ref().curr_list_ref());

    if entries.is_empty() {
        let err = AppError::new(AppErrorCode::Io, "No files selected".to_string());
        return Err(err);
    }
    let files: Vec<&str> = entries.iter().map(|e| e.file_name()).collect();
    let options = _get_options(entries[0].file_path(), &app_state.config);

    _open_with_helper(app_state, backend, options, &files)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DisplayOption, TabDisplayOption};
    use std::path::PathBuf;

    fn make_list(entries: &[&str]) -> (PathBuf, AppDirectoryList) {
        let dir = std::env::temp_dir().join(format!("joshuto-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in entries {
            std::fs::write(dir.join(name), "").unwrap();
        }
        let list = AppDirectoryList::from_path(
            dir.clone(),
            &DisplayOption::default(),
            &TabDisplayOption::default(),
        )
        .unwrap();
        (dir, list)
    }

    fn names(entries: &[AppDirEntry]) -> Vec<&str> {
        entries.iter().map(|e| e.file_name()).collect()
    }

    #[test]
    fn open_with_entries_falls_back_to_entry_under_cursor() {
        let (dir, mut list) = make_list(&["a", "b", "c"]);
        let b = list.get_index_from_name("b").unwrap();
        list.index = Some(b);

        let entries = _open_with_entries(Some(&list));
        assert_eq!(names(&entries), ["b"]);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn open_with_entries_prefers_explicit_selection() {
        let (dir, mut list) = make_list(&["a", "b", "c"]);
        let b = list.get_index_from_name("b").unwrap();
        let c = list.get_index_from_name("c").unwrap();
        list.index = Some(b);
        list.contents[c].set_permanent_selected(true);

        let entries = _open_with_entries(Some(&list));
        assert_eq!(names(&entries), ["c"]);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn open_with_entries_is_empty_without_a_listing() {
        assert!(_open_with_entries(None).is_empty());
    }
}
