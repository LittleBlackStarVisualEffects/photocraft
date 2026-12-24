//! The menu of the pipeline integration that started PhotoCraft (`--host-menu <file>`, `PHOTOCRAFT_HOST_MENU`): one
//! more menu, after Window, whose rows are the integration's own. A click runs nothing in PhotoCraft: it is queued
//! with the row's id and label, and the integration collects the queue over the control channel (`host.events`).
//!
//! Titles and labels are the host's text, shown as given and never translated. The rows carry the command ids
//! `host.menu.<item id>` ([`PREFIX`]); like any other row they are greyed, and their clicks refused, while a modal
//! dialog is open.

use std::collections::{HashSet, VecDeque};

use craft::menu::{MenuBar, MenuRole, Row, from_items};
use photocraft_engine::error::AutomationErrorCode;
use photocraft_engine::{EngineError, Result as EngineResult};
use serde_json::{Value, json};

use crate::PhotocraftApp;

/// The command id of a host menu row: this prefix, then the item's id.
pub const PREFIX: &str = "host.menu.";

/// The longest title, in characters.
pub const MAX_TITLE_CHARS: usize = 32;
/// The most entries a menu has, separators counted.
pub const MAX_ENTRIES: usize = 64;
/// The longest item id, in characters.
pub const MAX_ID_CHARS: usize = 64;
/// The longest label, in characters.
pub const MAX_LABEL_CHARS: usize = 80;
/// The clicks kept for the host: one more drops the oldest.
pub const MAX_PENDING_CLICKS: usize = 64;

/// The label that marks a separator row, so no item may have it.
const SEPARATOR_LABEL: &str = "---";

/// One entry of the menu, in the file's order.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Entry {
    Item { id: String, label: String },
    Separator,
}

/// A host menu that passed every rule of [`HostMenu::parse`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostMenu {
    title: String,
    entries: Vec<Entry>,
}

/// Why a menu file is not a host menu. Items are numbered from 0, as the file's `items` list is, separators counted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostMenuError {
    /// Not JSON; the parser's own message.
    Json(String),
    NotAnObject,
    NoTitle,
    /// The title is empty, too long or has a control character.
    Title,
    /// The title is one of PhotoCraft's own menus'.
    TitleTaken(String),
    NoItems,
    /// No entries, or more than [`MAX_ENTRIES`].
    ItemCount,
    OnlySeparators,
    ItemNotAnObject(usize),
    ItemNoId(usize),
    /// The id is empty, too long or has a character outside `A-Z a-z 0-9 . _ -`.
    ItemId(usize),
    ItemNoLabel(usize),
    /// The label is empty, too long, has a control character or is the separator's `---`.
    ItemLabel(usize),
    /// A second item with the id of an earlier one.
    DuplicateId(usize, String),
}

impl HostMenuError {
    /// The reason in the interface language, for the notice a launch posts.
    pub fn message(&self) -> String {
        use crate::i18n::fmt;
        let item = |template: &str, index: &usize| fmt(template, &[("index", &index.to_string())]);
        match self {
            Self::Json(error) => error.clone(),
            Self::NotAnObject => tl!("the host menu must be a JSON object").to_owned(),
            Self::NoTitle => tl!("the host menu needs a `title` string").to_owned(),
            Self::Title => fmt(tl!("the host menu `title` must be 1 to {max} printable characters"), &[("max", &MAX_TITLE_CHARS.to_string())]),
            Self::TitleTaken(title) => fmt(tl!("the host menu `title` \"{title}\" is already a PhotoCraft menu"), &[("title", title)]),
            Self::NoItems => tl!("the host menu needs an `items` list").to_owned(),
            Self::ItemCount => fmt(tl!("the host menu needs 1 to {max} `items`"), &[("max", &MAX_ENTRIES.to_string())]),
            Self::OnlySeparators => tl!("the host menu has only separators").to_owned(),
            Self::ItemNotAnObject(index) => item(tl!("host menu item {index} must be an object"), index),
            Self::ItemNoId(index) => item(tl!("host menu item {index} needs an `id` string"), index),
            Self::ItemId(index) => fmt(
                tl!("host menu item {index}: `id` must be 1 to {max} of A-Z a-z 0-9 . _ -"),
                &[("index", &index.to_string()), ("max", &MAX_ID_CHARS.to_string())],
            ),
            Self::ItemNoLabel(index) => item(tl!("host menu item {index} needs a `label` string"), index),
            Self::ItemLabel(index) => fmt(
                tl!("host menu item {index}: `label` must be 1 to {max} printable characters"),
                &[("index", &index.to_string()), ("max", &MAX_LABEL_CHARS.to_string())],
            ),
            Self::DuplicateId(index, id) => fmt(tl!("host menu item {index}: the id \"{id}\" is used twice"), &[("index", &index.to_string()), ("id", id)]),
        }
    }
}

/// Whether `text`, already trimmed, can be a title or a label of at most `max` characters: not empty, and nothing a
/// menu cannot show on its one line (a tab, a line break or another control character).
fn shows(text: &str, max: usize) -> bool {
    !text.is_empty() && text.chars().count() <= max && !text.chars().any(char::is_control)
}

/// Whether `id` can name an item: it becomes the end of a command id, so only `A-Z a-z 0-9 . _ -`, as written.
fn names_an_item(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_ID_CHARS && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

impl HostMenu {
    /// Reads a menu file's text: `{"title": "AYON", "items": [{"id": "workfiles", "label": "Workfiles…"},
    /// {"separator": true}, …]}`. The title and the labels lose the spaces around them; keys it does not know are
    /// ignored. The first rule the file breaks is the error.
    pub fn parse(json: &[u8]) -> Result<HostMenu, HostMenuError> {
        let value: Value = serde_json::from_slice(json).map_err(|error| HostMenuError::Json(error.to_string()))?;
        let menu = value.as_object().ok_or(HostMenuError::NotAnObject)?;
        let title = menu.get("title").and_then(Value::as_str).ok_or(HostMenuError::NoTitle)?.trim();
        if !shows(title, MAX_TITLE_CHARS) {
            return Err(HostMenuError::Title);
        }
        // Rows are filed under their menu's title, so a second File would join PhotoCraft's.
        if super::TOP_MENUS.iter().any(|own| own.eq_ignore_ascii_case(title)) {
            return Err(HostMenuError::TitleTaken(title.to_owned()));
        }
        let items = menu.get("items").and_then(Value::as_array).ok_or(HostMenuError::NoItems)?;
        if items.is_empty() || items.len() > MAX_ENTRIES {
            return Err(HostMenuError::ItemCount);
        }
        let mut entries = Vec::with_capacity(items.len());
        let mut ids = HashSet::new();
        for (index, item) in items.iter().enumerate() {
            let item = item.as_object().ok_or(HostMenuError::ItemNotAnObject(index))?;
            if item.get("separator") == Some(&Value::Bool(true)) {
                entries.push(Entry::Separator);
                continue;
            }
            let id = item.get("id").and_then(Value::as_str).ok_or(HostMenuError::ItemNoId(index))?;
            if !names_an_item(id) {
                return Err(HostMenuError::ItemId(index));
            }
            let label = item.get("label").and_then(Value::as_str).ok_or(HostMenuError::ItemNoLabel(index))?.trim();
            if !shows(label, MAX_LABEL_CHARS) || label == SEPARATOR_LABEL {
                return Err(HostMenuError::ItemLabel(index));
            }
            if !ids.insert(id) {
                return Err(HostMenuError::DuplicateId(index, id.to_owned()));
            }
            entries.push(Entry::Item { id: id.to_owned(), label: label.to_owned() });
        }
        if ids.is_empty() {
            return Err(HostMenuError::OnlySeparators);
        }
        Ok(HostMenu { title: title.to_owned(), entries })
    }

    /// The menu's title in the bar.
    pub fn title(&self) -> &str {
        &self.title
    }

    /// The items as `(id, label)`, top to bottom, separators left out.
    pub fn items(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries.iter().filter_map(|entry| match entry {
            Entry::Item { id, label } => Some((id.as_str(), label.as_str())),
            Entry::Separator => None,
        })
    }

    /// The menu's rows as the model lists them, each under the title.
    fn rows(&self, app: &PhotocraftApp) -> Vec<Row> {
        let path = [self.title.as_str()];
        self.entries
            .iter()
            .map(|entry| match entry {
                Entry::Separator => Row::separator(&path),
                Entry::Item { id, label } => {
                    let command = format!("{PREFIX}{id}");
                    Row::new(&path, command.as_str(), label.as_str()).enabled(super::is_enabled(app, &command))
                }
            })
            .collect()
    }
}

/// A click the host has not collected yet.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Click {
    id: String,
    label: String,
}

/// The app's side of the host menu: the menu of this launch, if any, and the clicks waiting for `host.events`.
#[derive(Default)]
pub(crate) struct HostMenuState {
    menu: Option<HostMenu>,
    /// Oldest first, at most [`MAX_PENDING_CLICKS`].
    clicks: VecDeque<Click>,
    /// Moves when the menu is set: the menu model is built again then ([`super::facts::MenuFacts`]).
    revision: u64,
}

impl HostMenuState {
    /// What the menu model and the title bar key on.
    pub(super) fn revision(&self) -> u64 {
        self.revision
    }

    /// Queues a click on item `id`; when the queue is full the oldest click is dropped.
    fn click(&mut self, id: &str) -> Result<(), String> {
        let menu = self.menu.as_ref().ok_or("PhotoCraft was started without a host menu")?;
        let (_, label) = menu.items().find(|(item, _)| *item == id).ok_or_else(|| format!("the {} menu has no item \"{id}\"", menu.title))?;
        let click = Click { id: id.to_owned(), label: label.to_owned() };
        if self.clicks.len() >= MAX_PENDING_CLICKS {
            self.clicks.pop_front();
        }
        self.clicks.push_back(click);
        Ok(())
    }
}

impl PhotocraftApp {
    /// Shows `menu` after Window for the rest of the run: the desktop app sets it once, at launch. Clicks queued for
    /// an earlier menu are dropped with it.
    pub fn set_host_menu(&mut self, menu: HostMenu) {
        let state = &mut self.host_menu;
        state.menu = Some(menu);
        state.clicks.clear();
        state.revision += 1;
    }

    /// The launching integration's menu, when it gave one.
    pub fn host_menu(&self) -> Option<&HostMenu> {
        self.host_menu.menu.as_ref()
    }
}

/// Adds the host menu to a model being built: its rows after every other row, and its menu right after Window
/// (before Help), in the in-window bar and the macOS bar alike. Called once the rows and titles are translated, so
/// the host's text stays as given even where it reads like one of PhotoCraft's own labels.
pub(super) fn add(app: &PhotocraftApp, rows: &mut Vec<Row>, bar: &mut MenuBar) {
    let Some(menu) = app.host_menu() else { return };
    let own = menu.rows(app);
    let after_window = bar.menus.iter().position(|placed| placed.role == MenuRole::Window).map_or(bar.menus.len(), |at| at + 1);
    bar.menus.splice(after_window..after_window, from_items(&[menu.title()], &own).menus);
    rows.extend(own);
}

/// The click of command `id` when it is a host menu row's (`None` for every other command): the item is queued for
/// `host.events` and named in the reply. An id of no item, and any when no menu was given, is an error: to automation
/// an unknown command, as no such row exists.
pub(super) fn click(app: &mut PhotocraftApp, id: &str) -> Option<EngineResult<Value>> {
    let item = id.strip_prefix(PREFIX)?;
    let no_row = |message| EngineError::Automation { code: AutomationErrorCode::UnknownCommand, message };
    Some(app.host_menu.click(item).map(|()| json!({"queued": item})).map_err(no_row))
}

/// `host.events`: the clicks since the last call, oldest first, as `{events: [{id, label}]}`; the queue is empty
/// after it. Without a host menu there are never any. The web build has no control channel to ask over.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn take_events(app: &mut PhotocraftApp) -> Value {
    let events: Vec<Value> = app.host_menu.clicks.drain(..).map(|click| json!({"id": click.id, "label": click.label})).collect();
    json!({"events": events})
}

#[cfg(test)]
mod tests;
