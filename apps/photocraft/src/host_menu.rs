//! `--host-menu <file>` (`PHOTOCRAFT_HOST_MENU`): the menu file of the pipeline integration that starts PhotoCraft
//! (`photocraft_ui_egui::menus::host_menu`). The integration may delete the file's folder while the app runs, so the
//! file is read once, before the window opens, and never again. A file that gives no menu never stops the launch: the
//! app opens without the menu and a notice says why.

use std::io::Read as _;
use std::path::{Path, PathBuf};

use photocraft_ui_egui::menus::host_menu::{HostMenu, HostMenuError};
use photocraft_ui_egui::{PhotocraftApp, i18n, notices};

/// The largest menu file read, in KiB. A menu at every one of its limits is a few kilobytes.
const MAX_FILE_KIB: u64 = 256;

/// Why the file gave no menu.
#[derive(Debug)]
enum Unusable {
    Read(std::io::Error),
    TooLarge,
    Menu(HostMenuError),
}

impl Unusable {
    /// The reason in the interface language.
    fn message(&self) -> String {
        match self {
            Self::Read(error) => error.to_string(),
            Self::TooLarge => i18n::fmt(i18n::t("larger than {limit} KiB"), &[("limit", &MAX_FILE_KIB.to_string())]),
            Self::Menu(error) => error.message(),
        }
    }
}

/// The menu file of this launch, as it read at start-up.
pub(crate) struct Loaded {
    /// The file as the launch named it, for the notice.
    path: PathBuf,
    menu: Result<HostMenu, Unusable>,
}

/// Reads the menu file at `path`, at most [`MAX_FILE_KIB`] of it.
pub(crate) fn load(path: &Path) -> Loaded {
    Loaded { path: path.to_owned(), menu: read(path) }
}

fn read(path: &Path) -> Result<HostMenu, Unusable> {
    let limit = MAX_FILE_KIB * 1024;
    let mut bytes = Vec::new();
    // A pipe would hold the launch until somebody writes to it: only a regular file is a menu file.
    let file = crate::services::open_without_waiting(path).map_err(Unusable::Read)?;
    if !file.metadata().map_err(Unusable::Read)?.is_file() {
        return Err(Unusable::Read(std::io::Error::new(std::io::ErrorKind::InvalidData, "not a regular file")));
    }
    file.take(limit + 1).read_to_end(&mut bytes).map_err(Unusable::Read)?;
    if bytes.len() as u64 > limit {
        return Err(Unusable::TooLarge);
    }
    HostMenu::parse(&bytes).map_err(Unusable::Menu)
}

/// Gives `app` the menu, or posts the notice that says why the file gave none.
pub(crate) fn install(app: &mut PhotocraftApp, loaded: Loaded) {
    match loaded.menu {
        Ok(menu) => app.set_host_menu(menu),
        Err(why) => {
            let line = format!("{}: {}", loaded.path.display(), why.message());
            log::warn!("host menu not added: {line}");
            notices::post(app, i18n::t("The pipeline menu was not added"), vec![line], notices::Tone::Bad, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use photocraft_engine::Session;

    /// The file the AYON addon writes (`json.dump(…, ensure_ascii=False)`, one line, UTF-8).
    const ADDON_FILE: &str = r#"{"title": "AYON", "items": [{"id": "workfiles", "label": "Workfiles…"}, {"id": "loader", "label": "Load…"}, {"id": "publisher", "label": "Publish…"}, {"id": "sceneinventory", "label": "Manage…"}, {"id": "libraryloader", "label": "Library…"}, {"separator": true}, {"id": "timeline_work_area_shot", "label": "Timeline › Work Area = Shot Range (with handles)"}, {"id": "timeline_work_area_full", "label": "Timeline › Work Area = Full Plate"}, {"id": "timeline_shot_start", "label": "Timeline › Go to Shot Start"}, {"separator": true}, {"id": "experimental_tools", "label": "Experimental Tools…"}, {"id": "script_editor", "label": "Script Editor…"}]}"#;

    fn app() -> Box<PhotocraftApp> {
        PhotocraftApp::new(Session::new(), Default::default())
    }

    fn file(dir: &tempfile::TempDir, name: &str, text: &str) -> PathBuf {
        let path = dir.path().join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    /// A valid menu file of exactly `bytes` bytes: JSON may end in spaces.
    fn padded(bytes: u64) -> String {
        let mut text = ADDON_FILE.to_owned();
        text.push_str(&" ".repeat(usize::try_from(bytes).unwrap() - text.len()));
        text
    }

    #[test]
    fn the_menu_is_read_once_and_outlives_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let loaded = load(&file(&dir, "host_menu.json", ADDON_FILE));
        // The addon removes the folder when its own process ends, while PhotoCraft may still run.
        dir.close().unwrap();
        let mut app = app();
        let notices = app.ui.notices.len();
        install(&mut app, loaded);
        let menu = app.host_menu().expect("the addon's file is a menu");
        assert_eq!(menu.title(), "AYON");
        assert_eq!(menu.items().count(), 10, "separators are not items");
        assert_eq!(app.ui.notices.len(), notices, "a good file posts nothing");
    }

    #[test]
    fn an_unusable_file_adds_no_menu_and_says_why_without_stopping_the_launch() {
        let dir = tempfile::tempdir().unwrap();
        let limit = MAX_FILE_KIB * 1024;
        let mut unusable = vec![
            dir.path().join("missing.json"),
            dir.path().to_owned(),
            file(&dir, "broken.json", r#"{"title": "AYON", "items": ["#),
            file(&dir, "rule.json", r#"{"title": "File", "items": [{"id": "a", "label": "A"}]}"#),
            file(&dir, "large.json", &padded(limit + 1)),
        ];
        // A pipe nobody writes to: reading it as a file would wait for ever, before any window.
        #[cfg(unix)]
        {
            let pipe = dir.path().join("pipe.json");
            let status = std::process::Command::new("mkfifo").arg(&pipe).status().unwrap();
            assert!(status.success(), "mkfifo failed with {status}");
            unusable.push(pipe);
        }
        for path in unusable {
            let mut app = app();
            let before = app.ui.notices.len();
            install(&mut app, load(&path));
            assert!(app.host_menu().is_none(), "{}", path.display());
            let posted = &app.ui.notices[before..];
            assert_eq!(posted.len(), 1, "{}", path.display());
            let shown = path.display().to_string();
            let reason =
                posted[0].lines.iter().find_map(|line| line.strip_prefix(shown.as_str())).unwrap_or_else(|| panic!("the notice names {shown}: {posted:?}"));
            assert!(reason.trim_start_matches(':').trim().len() > 1, "a reason follows the file's name: {posted:?}");
        }
        // The size limit is on the file, not on the menu in it: the same menu at the limit loads.
        let mut app = app();
        install(&mut app, load(&file(&dir, "at-limit.json", &padded(limit))));
        assert!(app.host_menu().is_some());
    }
}
