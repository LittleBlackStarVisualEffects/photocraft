use craft::menu::{MenuBar, MenuRole};
use photocraft_engine::Session;
use serde_json::{Value, json};

use super::*;
use crate::control::{ControlRequest, Reply};

/// The file the AYON addon writes (`json.dump(…, ensure_ascii=False)`): ten items and two separators.
const ADDON_FILE: &str = r#"{"title": "AYON", "items": [{"id": "workfiles", "label": "Workfiles…"}, {"id": "loader", "label": "Load…"}, {"id": "publisher", "label": "Publish…"}, {"id": "sceneinventory", "label": "Manage…"}, {"id": "libraryloader", "label": "Library…"}, {"separator": true}, {"id": "timeline_work_area_shot", "label": "Timeline › Work Area = Shot Range (with handles)"}, {"id": "timeline_work_area_full", "label": "Timeline › Work Area = Full Plate"}, {"id": "timeline_shot_start", "label": "Timeline › Go to Shot Start"}, {"separator": true}, {"id": "experimental_tools", "label": "Experimental Tools…"}, {"id": "script_editor", "label": "Script Editor…"}]}"#;

fn parse(file: &Value) -> Result<HostMenu, HostMenuError> {
    HostMenu::parse(file.to_string().as_bytes())
}

fn item(id: &str, label: &str) -> Value {
    json!({"id": id, "label": label})
}

/// A menu of `count` items `i0`, `i1`, ….
fn menu_of(title: &str, count: usize) -> Value {
    json!({"title": title, "items": (0..count).map(|i| item(&format!("i{i}"), &format!("Item {i}"))).collect::<Vec<_>>()})
}

fn app_with(file: &str) -> Box<PhotocraftApp> {
    let mut app = PhotocraftApp::new(Session::new(), Default::default());
    app.set_host_menu(HostMenu::parse(file.as_bytes()).expect("a host menu"));
    app
}

/// The whole reply of a control request.
fn reply(app: &mut PhotocraftApp, method: &str, params: Value) -> Value {
    let ctx = app.ctx().clone();
    let (request, _response) = ControlRequest::new(method, params);
    let Reply::Done(answer) = crate::control::handle(app, &ctx, &request) else { panic!("{method} replies immediately") };
    answer
}

/// The result of a control request that must succeed.
fn request(app: &mut PhotocraftApp, method: &str, params: Value) -> Value {
    let answer = reply(app, method, params);
    assert_eq!(answer["ok"], true, "{method}: {answer}");
    answer["result"].clone()
}

/// The ids `host.events` hands over, oldest first.
fn collected(app: &mut PhotocraftApp) -> Vec<String> {
    let events = request(app, "host.events", json!({}));
    events["events"].as_array().expect("an events list").iter().map(|event| event["id"].as_str().expect("an id").to_owned()).collect()
}

/// The host menu's rows in `ui.menu.list`, as `(id, label, enabled)`, separators included.
fn listed(app: &mut PhotocraftApp, title: &str) -> Vec<(String, String, bool)> {
    let rows = request(app, "ui.menu.list", json!({}));
    let text = |row: &Value, key: &str| row[key].as_str().expect("a string").to_owned();
    rows.as_array()
        .unwrap()
        .iter()
        .filter(|row| row["path"] == json!([title]))
        .map(|row| (text(row, "id"), text(row, "label"), row["enabled"] == true))
        .collect()
}

/// Where the menus titled `title`, Window and Help sit in `bar`.
fn places(bar: &MenuBar, title: &str) -> (usize, usize, usize) {
    let at =
        |found: Option<usize>, what: &str| found.unwrap_or_else(|| panic!("the bar has {what}: {:?}", bar.menus.iter().map(|m| &m.title).collect::<Vec<_>>()));
    let host = bar.menus.iter().position(|menu| menu.title == title);
    let role = |role| bar.menus.iter().position(|menu| menu.role == role);
    (at(host, title), at(role(MenuRole::Window), "Window"), at(role(MenuRole::Help), "Help"))
}

#[test]
fn the_addons_file_is_a_menu_with_its_items_in_order() {
    let menu = HostMenu::parse(ADDON_FILE.as_bytes()).expect("the addon's file");
    assert_eq!(menu.title(), "AYON");
    let items: Vec<_> = menu.items().collect();
    assert_eq!(items.len(), 10);
    assert_eq!(items[0], ("workfiles", "Workfiles…"));
    assert_eq!(items[5], ("timeline_work_area_shot", "Timeline › Work Area = Shot Range (with handles)"));
    assert_eq!(items[9], ("script_editor", "Script Editor…"));
}

#[test]
fn a_file_at_every_limit_is_accepted_and_one_past_any_limit_is_not() {
    let long = |unit: &str, count: usize| unit.repeat(count);
    // Limits count characters, so text outside ASCII gets as many as ASCII does.
    for unit in ["A", "é", "…"] {
        let menu = parse(&menu_of(&long(unit, MAX_TITLE_CHARS), 1)).expect("a title at the limit");
        assert_eq!(menu.title().chars().count(), MAX_TITLE_CHARS);
        assert_eq!(parse(&menu_of(&long(unit, MAX_TITLE_CHARS + 1), 1)), Err(HostMenuError::Title));
        let label = |count| parse(&json!({"title": "Host", "items": [item("a", &long(unit, count))]}));
        assert!(label(MAX_LABEL_CHARS).is_ok());
        assert_eq!(label(MAX_LABEL_CHARS + 1), Err(HostMenuError::ItemLabel(0)));
    }
    let id = |count| parse(&json!({"title": "Host", "items": [item(&long("a", count), "A")]}));
    assert!(id(MAX_ID_CHARS).is_ok());
    assert_eq!(id(MAX_ID_CHARS + 1), Err(HostMenuError::ItemId(0)));

    assert_eq!(parse(&menu_of("Host", MAX_ENTRIES)).expect("a full menu").items().count(), MAX_ENTRIES);
    assert_eq!(parse(&menu_of("Host", MAX_ENTRIES + 1)), Err(HostMenuError::ItemCount));
    // Separators take entries too.
    let mut with_separator = menu_of("Host", MAX_ENTRIES);
    with_separator["items"].as_array_mut().unwrap().push(json!({"separator": true}));
    assert_eq!(parse(&with_separator), Err(HostMenuError::ItemCount));
}

#[test]
fn each_broken_rule_is_refused_with_its_own_reason() {
    use HostMenuError as E;
    let one = || json!([item("a", "A")]);
    let items = |items: Value| json!({"title": "Host", "items": items});
    let cases = [
        (json!(["Host"]), E::NotAnObject),
        (json!({"items": one()}), E::NoTitle),
        (json!({"title": 7, "items": one()}), E::NoTitle),
        (json!({"title": "", "items": one()}), E::Title),
        (json!({"title": "   ", "items": one()}), E::Title),
        (json!({"title": "Two\nLines", "items": one()}), E::Title),
        (json!({"title": "Tab\tbed", "items": one()}), E::Title),
        // One of PhotoCraft's own menus, however it is cased or padded.
        (json!({"title": "File", "items": one()}), E::TitleTaken("File".into())),
        (json!({"title": "window", "items": one()}), E::TitleTaken("window".into())),
        (json!({"title": " HELP ", "items": one()}), E::TitleTaken("HELP".into())),
        (json!({"title": "Host"}), E::NoItems),
        (json!({"title": "Host", "items": {"id": "a", "label": "A"}}), E::NoItems),
        (items(json!([])), E::ItemCount),
        (items(json!([{"separator": true}, {"separator": true}])), E::OnlySeparators),
        (items(json!(["a"])), E::ItemNotAnObject(0)),
        (items(json!([{"label": "A"}])), E::ItemNoId(0)),
        (items(json!([{"id": 5, "label": "A"}])), E::ItemNoId(0)),
        // Only `true` makes a separator.
        (items(json!([item("a", "A"), {"separator": false}])), E::ItemNoId(1)),
        (items(json!([item("", "A")])), E::ItemId(0)),
        (items(json!([item("a b", "A")])), E::ItemId(0)),
        (items(json!([item(" a", "A")])), E::ItemId(0)),
        (items(json!([item("a/b", "A")])), E::ItemId(0)),
        (items(json!([item("é", "A")])), E::ItemId(0)),
        (items(json!([{"id": "a"}])), E::ItemNoLabel(0)),
        (items(json!([{"id": "a", "label": 5}])), E::ItemNoLabel(0)),
        (items(json!([item("a", "")])), E::ItemLabel(0)),
        (items(json!([item("a", "  ")])), E::ItemLabel(0)),
        (items(json!([item("a", "Two\nLines")])), E::ItemLabel(0)),
        // A row labelled `---` would be drawn as a separator.
        (items(json!([item("a", "---")])), E::ItemLabel(0)),
        // Items are numbered as the file lists them, separators counted.
        (items(json!([item("a", "A"), {"separator": true}, item("a", "Again")])), E::DuplicateId(2, "a".into())),
        (items(json!([{"separator": true}, item("b?", "B")])), E::ItemId(1)),
    ];
    for (file, expected) in cases {
        assert_eq!(parse(&file), Err(expected.clone()), "{file}");
        let message = expected.message();
        assert!(!message.is_empty() && !message.contains('{'), "every placeholder of the reason is filled in: {message}");
    }
    for text in ["", "{\"title\": \"Host\", \"items\": [", "\u{feff}{}"] {
        assert!(matches!(HostMenu::parse(text.as_bytes()), Err(E::Json(_))), "{text:?}");
    }
    assert!(matches!(HostMenu::parse(b"{\"title\": \"Caf\xe9\", \"items\": []}"), Err(E::Json(_))), "not UTF-8");
}

#[test]
fn text_is_trimmed_and_ids_are_kept_as_written() {
    let menu = parse(&json!({
        "title": "  Studio Tools ",
        "version": 2,
        "items": [
            {"separator": true},
            {"id": "a.b-c_D.9", "label": "  Padded  ", "shortcut": "Ctrl+1"},
            {"id": "A.b-c_D.9", "label": "Padded"},
            {"separator": true, "id": "ignored", "label": "ignored"},
        ],
    }))
    .expect("unknown keys are ignored, ids differ by case, labels may repeat");
    assert_eq!(menu.title(), "Studio Tools");
    assert_eq!(menu.items().collect::<Vec<_>>(), [("a.b-c_D.9", "Padded"), ("A.b-c_D.9", "Padded")]);
}

#[test]
fn the_menu_sits_between_window_and_help_in_the_window_and_on_macos() {
    let mut app = app_with(ADDON_FILE);
    let ctx = app.ctx().clone();
    let (host, window, help) = places(&crate::menus::model(&mut app, &ctx).bar, "AYON");
    assert_eq!((host, help), (window + 1, window + 2), "in-window bar");
    let (host, window, help) = places(&crate::menus::native_menu::laid_out(&mut app, &ctx).bar, "AYON");
    assert_eq!((host, help), (window + 1, window + 2), "macOS bar");

    let rows = listed(&mut app, "AYON");
    let expected: Vec<(String, String, bool)> = ADDON_ROWS.iter().map(|(id, label)| ((*id).to_owned(), (*label).to_owned(), true)).collect();
    assert_eq!(rows, expected, "one row per entry, in the file's order, each available");
}

/// The addon's menu as `ui.menu.list` rows: the command id and the label.
const ADDON_ROWS: [(&str, &str); 12] = [
    ("host.menu.workfiles", "Workfiles…"),
    ("host.menu.loader", "Load…"),
    ("host.menu.publisher", "Publish…"),
    ("host.menu.sceneinventory", "Manage…"),
    ("host.menu.libraryloader", "Library…"),
    ("", "---"),
    ("host.menu.timeline_work_area_shot", "Timeline › Work Area = Shot Range (with handles)"),
    ("host.menu.timeline_work_area_full", "Timeline › Work Area = Full Plate"),
    ("host.menu.timeline_shot_start", "Timeline › Go to Shot Start"),
    ("", "---"),
    ("host.menu.experimental_tools", "Experimental Tools…"),
    ("host.menu.script_editor", "Script Editor…"),
];

#[test]
fn a_menu_set_after_the_menus_were_built_shows_up() {
    let mut app = PhotocraftApp::new(Session::new(), Default::default());
    let ctx = app.ctx().clone();
    assert!(listed(&mut app, "AYON").is_empty());
    let before = crate::menus::holdings(&app);
    assert_eq!(crate::menus::model(&mut app, &ctx).bar.menus.iter().filter(|menu| menu.title == "AYON").count(), 0);
    app.set_host_menu(HostMenu::parse(ADDON_FILE.as_bytes()).unwrap());
    assert_eq!(listed(&mut app, "AYON").len(), ADDON_ROWS.len());
    assert_eq!(crate::menus::model(&mut app, &ctx).bar.menus.iter().filter(|menu| menu.title == "AYON").count(), 1);
    assert_ne!(crate::menus::holdings(&app), before, "the title bar draws its menus again");
}

/// The host's words are not PhotoCraft's: a title or label that reads like one of the catalogue's is still shown
/// as the host wrote it in every interface language.
#[test]
fn host_text_is_never_translated() {
    if !crate::i18n::needs_catalogs() {
        return;
    }
    let ja = crate::i18n::Lang::from_code("ja").expect("registered language");
    for word in ["Layers", "Open…", "Timeline"] {
        assert_ne!(crate::i18n::tr(ja, word), word, "the fixture needs words PhotoCraft translates");
    }
    let _lang = crate::i18n::language_scope(ja);
    let mut app = app_with(r#"{"title": "Layers", "items": [{"id": "open", "label": "Open…"}, {"id": "timeline", "label": "Timeline"}]}"#);
    let ctx = app.ctx().clone();
    assert_eq!(
        listed(&mut app, "Layers"),
        [("host.menu.open".to_owned(), "Open…".to_owned(), true), ("host.menu.timeline".to_owned(), "Timeline".to_owned(), true)]
    );
    let bar = &crate::menus::model(&mut app, &ctx).bar;
    let (host, window, _) = places(bar, "Layers");
    assert_eq!(host, window + 1);
    assert_ne!(bar.menus[window].title, "Window", "PhotoCraft's own titles are translated beside it");
    let labels: Vec<&str> =
        bar.menus[host].children.iter().filter_map(|node| if let craft::menu::Node::Item(item) = node { Some(item.label.as_str()) } else { None }).collect();
    assert_eq!(labels, ["Open…", "Timeline"]);
}

#[test]
fn a_click_is_queued_for_the_host_and_handed_over_once_oldest_first() {
    let mut app = app_with(ADDON_FILE);
    let ctx = app.ctx().clone();
    assert!(collected(&mut app).is_empty(), "nothing was clicked yet");

    // The menu bar's click, automation's click and automation's command all end the same way.
    assert_eq!(crate::menus::invoke(&mut app, &ctx, "host.menu.loader", json!({})), Ok(json!({"queued": "loader"})));
    assert_eq!(request(&mut app, "ui.menu.invoke", json!({"id": "host.menu.workfiles"})), json!({"queued": "workfiles"}));
    assert_eq!(
        request(&mut app, "engine.execute", json!({"command": "host.menu.script_editor", "params": {"ignored": 1}})),
        json!({"queued": "script_editor"})
    );
    let events = request(&mut app, "host.events", json!({}));
    assert_eq!(
        events,
        json!({"events": [
            {"id": "loader", "label": "Load…"},
            {"id": "workfiles", "label": "Workfiles…"},
            {"id": "script_editor", "label": "Script Editor…"},
        ]})
    );
    assert_eq!(request(&mut app, "host.events", json!({})), json!({"events": []}), "the first call emptied the queue");
}

#[test]
fn the_queue_keeps_the_newest_clicks_when_the_host_does_not_collect_them() {
    let mut app = app_with(&menu_of("Host", MAX_ENTRIES).to_string());
    let extra = 3;
    let clicked: Vec<String> = (0..MAX_PENDING_CLICKS + extra).map(|click| format!("i{}", click % 7)).collect();
    for id in &clicked {
        request(&mut app, "ui.menu.invoke", json!({"id": format!("{PREFIX}{id}")}));
    }
    assert_eq!(collected(&mut app), clicked[extra..], "the oldest clicks were dropped, the rest keep their order");
}

#[test]
fn a_click_on_no_item_is_an_error_and_queues_nothing() {
    let mut app = app_with(ADDON_FILE);
    for id in ["host.menu.nope", "host.menu.", "host.menu.---", "host.menu.Loader"] {
        for (method, key) in [("ui.menu.invoke", "id"), ("engine.execute", "command")] {
            let answer = reply(&mut app, method, json!({key: id}));
            assert_eq!(answer["ok"], false, "{method} {id}: {answer}");
            assert!(answer["error"].as_str().is_some_and(|error| error.contains("AYON")), "the error names the menu: {answer}");
        }
    }
    assert!(collected(&mut app).is_empty());

    // Without a host menu the method still answers, so a host can ask; a click says there is no menu.
    let mut app = PhotocraftApp::new(Session::new(), Default::default());
    assert_eq!(request(&mut app, "host.events", json!({})), json!({"events": []}));
    let answer = reply(&mut app, "ui.menu.invoke", json!({"id": "host.menu.loader"}));
    assert_eq!(answer["ok"], false, "{answer}");
    assert!(answer["error"].as_str().is_some_and(|error| error.contains("without a host menu")), "{answer}");
    assert_eq!(request(&mut app, "host.events", json!({})), json!({"events": []}));
}

#[test]
fn a_click_and_its_collection_run_nothing_in_photocraft() {
    let mut app = app_with(ADDON_FILE);
    let ctx = app.ctx().clone();
    app.run("file.new", json!({"width": 32, "height": 32})).unwrap();
    let state = |app: &PhotocraftApp| {
        let document = app.session.active().expect("a document");
        (document.revision, document.is_dirty(), app.commands_run, app.ui.status.clone())
    };
    let before = state(&app);
    crate::menus::invoke(&mut app, &ctx, "host.menu.publisher", json!({})).unwrap();
    assert_eq!(state(&app), before, "the click");
    // The host polls a few times a second: a poll must not count as a command, which would redraw every region.
    assert_eq!(collected(&mut app), ["publisher"]);
    assert!(collected(&mut app).is_empty());
    assert_eq!(state(&app), before, "the polls");
}

#[test]
fn behind_a_modal_dialog_the_rows_are_greyed_and_clicks_refused_but_the_host_can_still_ask() {
    let mut app = app_with(ADDON_FILE);
    request(&mut app, "ui.menu.invoke", json!({"id": "host.menu.loader"}));
    request(&mut app, "ui.menu.invoke", json!({"id": "file.new"}));
    assert!(app.dialog_open(), "New Document is a modal dialog");

    let rows = listed(&mut app, "AYON");
    assert_eq!(rows.len(), ADDON_ROWS.len());
    assert!(rows.iter().all(|(id, _, enabled)| id.is_empty() || !enabled), "every item is greyed: {rows:?}");
    for (method, key) in [("ui.menu.invoke", "id"), ("engine.execute", "command")] {
        let answer = reply(&mut app, method, json!({key: "host.menu.publisher"}));
        assert_eq!(answer["ok"], false, "{method}: {answer}");
        assert!(answer["error"].as_str().is_some_and(|error| error.contains("modal dialog")), "{answer}");
    }
    assert_eq!(collected(&mut app), ["loader"], "the click from before the dialog is handed over, the refused ones were not queued");
}
