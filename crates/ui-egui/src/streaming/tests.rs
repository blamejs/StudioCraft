use std::cell::RefCell;
use std::rc::Rc;

use craft_keymap::CommandRef;
use craft_ui::testing::Fixture;
use serde_json::json;
use studiocraft_plugin::AddressOutcome;

use super::*;
use crate::store::Store;

fn app() -> StudioApp {
    StudioApp::boot(Store::memory(), None, Vec::new())
}

fn run(a: &mut StudioApp, ctx: &egui::Context, id: &str, params: Value) -> Result<Value, String> {
    a.perform(ctx, &CommandRef::with_params(id, params))
}

fn ids(a: &StudioApp) -> Vec<String> {
    a.studio.profile().stream.destinations.iter().map(|d| d.id.clone()).collect()
}

/// What the window shows: the settings, whether a stream runs and the state of its destinations,
/// the session keys held, the connection checks, and the pause.
struct Shown {
    stream: StreamSettings,
    running: bool,
    starting: bool,
    stopping: bool,
    live: Vec<DestinationState>,
    held: Vec<String>,
    checks: Vec<(String, CheckState)>,
    paused: Option<Option<u64>>,
    paused_for: Option<u64>,
}

impl Shown {
    fn of(stream: StreamSettings) -> Shown {
        Shown {
            stream,
            running: false,
            starting: false,
            stopping: false,
            live: Vec::new(),
            held: Vec::new(),
            checks: Vec::new(),
            paused: None,
            paused_for: None,
        }
    }
}

/// The window's contents for `shown` and `panel` in a fixture 600 by 1600 points, after one frame,
/// with the acts its frames push and the panel it draws with.
struct Window {
    f: Fixture,
    acts: Rc<RefCell<Vec<Act>>>,
    panel: Rc<RefCell<StreamingPanel>>,
}

impl Window {
    fn new(shown: Shown, panel: StreamingPanel) -> Window {
        let acts: Rc<RefCell<Vec<Act>>> = Rc::default();
        let panel = Rc::new(RefCell::new(panel));
        let mut f = {
            let (acts, panel) = (Rc::clone(&acts), Rc::clone(&panel));
            Fixture::new(move |ui| {
                let held = |name: &str| shown.held.iter().any(|h| h == name);
                let view = View {
                    stream: &shown.stream,
                    running: shown.running,
                    starting: shown.starting,
                    stopping: shown.stopping,
                    live: &shown.live,
                    held: &held,
                    checks: &shown.checks,
                    paused: shown.paused,
                    paused_for: shown.paused_for,
                };
                show(ui, &view, &mut panel.borrow_mut(), &mut acts.borrow_mut());
            })
        };
        f.room(egui::vec2(600.0, 1600.0)).frame(Vec::new());
        Window { f, acts, panel }
    }

    /// The texts the last frame painted.
    fn texts(&self) -> Vec<String> {
        self.f.texts().iter().map(|t| t.text.clone()).collect()
    }

    /// Whether the control named `label` is disabled.
    fn disabled(&self, label: &str) -> bool {
        let Some(t) = self.f.by_label(label) else { panic!("no control named {label}: {:?}", self.texts()) };
        self.f.tree().is_disabled_key(t.node)
    }
}

fn state(id: &str, status: DestinationStatus) -> DestinationState {
    DestinationState { id: id.into(), target: String::new(), status, bytes: 0, dropped: 0, reconnects: 0 }
}

#[test]
fn the_window_opens_and_closes_from_the_view_menu() {
    use craft_ui::runtime::overlay::{self, CloseReason, OpenFilter};
    let mut a = app();
    let ctx = crate::test_context();
    let frame = |a: &mut StudioApp| {
        let raw = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0))), ..Default::default() };
        a.before_input(&ctx);
        let mut out = ctx.run_ui(raw, |ui| a.frame(ui));
        out.textures_delta.clear();
    };
    frame(&mut a);
    assert!(!overlay::any_open(&ctx, OpenFilter::Any), "no layer is open before View › Streaming");
    assert_eq!(a.item_state("view.streaming").checked, Some(false));
    assert_eq!(run(&mut a, &ctx, "view.streaming", json!({})).unwrap(), json!({"on": true}));
    assert_eq!(a.hud()["ui"]["streaming_open"], json!(true));
    assert_eq!(a.item_state("view.streaming").checked, Some(true));
    run(&mut a, &ctx, "stream.destination_add", json!({"server": "rtmp://a.example/live/secret", "key": "none"})).unwrap();
    frame(&mut a);
    frame(&mut a);
    assert!(overlay::any_open(&ctx, OpenFilter::Any), "the Streaming window is a framework layer");
    assert_eq!(run(&mut a, &ctx, "view.streaming", json!({})).unwrap(), json!({"on": false}));
    assert_eq!(a.hud()["ui"]["streaming_open"], json!(false));
    frame(&mut a);
    assert!(!overlay::any_open(&ctx, OpenFilter::Any), "View › Streaming closes the window");
    // Closing the window turns View › Streaming off and drops the open details.
    run(&mut a, &ctx, "view.streaming", json!({})).unwrap();
    frame(&mut a);
    frame(&mut a);
    let top = overlay::top(&ctx).expect("the Streaming window takes keys");
    overlay::request_close(&ctx, top, CloseReason::Requested);
    frame(&mut a);
    assert!(a.streaming.is_none(), "closing the window closes it");
    assert_eq!(a.item_state("view.streaming").checked, Some(false));
}

#[test]
fn destinations_are_added_up_to_the_limit() {
    let mut a = app();
    let ctx = egui::Context::default();
    assert!(ids(&a).is_empty());
    // The first one is the profile's main destination with the profile's key.
    assert_eq!(run(&mut a, &ctx, "stream.destination_add", json!({})).unwrap(), json!({"id": "main"}));
    assert_eq!(a.studio.profile().stream.destinations[0].key, KeyRef::Profile);
    // Later ones have no key of their own, so the profile's key is not sent to another service.
    let r = run(&mut a, &ctx, "stream.destination_add", json!({"name": " Backup ", "server": "rtmp://b.example/app", "enabled": false})).unwrap();
    assert_eq!(r, json!({"id": "destination-2"}));
    let d = a.studio.profile().stream.destination("destination-2").cloned().unwrap();
    assert_eq!(
        d,
        Destination {
            id: "destination-2".into(),
            name: "Backup".into(),
            enabled: false,
            server: "rtmp://b.example/app".into(),
            key: KeyRef::None,
            service: String::new()
        }
    );
    a.act(&ctx, Act::run("stream.destination_add", json!({"key": "held", "held_name": "night"})));
    assert_eq!(a.studio.profile().stream.destination("destination-3").map(|d| d.key.clone()), Some(KeyRef::Held("night".into())));
    while ids(&a).len() < MAX_DESTINATIONS {
        run(&mut a, &ctx, "stream.destination_add", json!({})).unwrap();
    }
    let e = run(&mut a, &ctx, "stream.destination_add", json!({})).unwrap_err();
    assert!(e.contains("at most 16 stream destinations"), "{e}");
    assert_eq!(ids(&a).len(), MAX_DESTINATIONS);
    let mut unique = ids(&a);
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), MAX_DESTINATIONS, "every id is different");
    // An id freed by a removal is used again.
    run(&mut a, &ctx, "stream.destination_remove", json!({"id": "destination-5"})).unwrap();
    assert_eq!(run(&mut a, &ctx, "stream.destination_add", json!({})).unwrap(), json!({"id": "destination-5"}));
}

#[test]
fn bad_parameters_are_refused_and_change_nothing() {
    let mut a = app();
    let ctx = egui::Context::default();
    run(&mut a, &ctx, "stream.destination_add", json!({})).unwrap();
    let before = a.studio.profile().clone();
    let long_name = "n".repeat(MAX_NAME + 1);
    let long_server = format!("rtmp://h/{}", "s".repeat(MAX_SERVER));
    let cases = [
        ("stream.destination_add", json!({"enabled": "yes"}), "`enabled` is true or false"),
        ("stream.destination_add", json!({"name": 3}), "`name` is a string"),
        ("stream.destination_add", json!({"name": long_name}), "`name` is longer than 128 characters"),
        ("stream.destination_add", json!({"server": long_server}), "`server` is longer than 4096 bytes"),
        ("stream.destination_add", json!({"server": "rtmp://h/app\nx"}), "`server` has a control character"),
        ("stream.destination_add", json!({"server": "rtmp://h/app\n"}), "`server` has a control character"),
        ("stream.destination_add", json!({"server": "rtmp://user:pass@h/app"}), "`server` has a user name or password"),
        ("stream.destination_add", json!({"server": "rtmps://p@ss@h:443/app/key"}), "`server` has a user name or password"),
        ("stream.destination_set", json!({"id": "main", "server": "rtmp://u@h"}), "`server` has a user name or password"),
        ("stream.destination_add", json!({"name": "\tBackup"}), "`name` has a control character"),
        ("stream.destination_add", json!({"key": "secret"}), "`key` is `profile`, `held` or `none`"),
        ("stream.destination_add", json!({"held_name": "x"}), "`held_name` goes with `key`: `held`"),
        ("stream.destination_add", json!({"key": "none", "held_name": "x"}), "`held_name` goes with `key`: `held`"),
        ("stream.destination_add", json!({"key": "held", "held_name": " "}), "`held_name` is 1 to 64 bytes"),
        ("stream.destination_set", json!({}), "needs `id`"),
        ("stream.destination_set", json!({"id": "nope", "enabled": false}), "there is no stream destination `nope`"),
        ("stream.destination_set", json!({"id": "main", "enabled": 1}), "`enabled` is true or false"),
        ("stream.destination_remove", json!({"id": "nope"}), "there is no stream destination `nope`"),
        ("stream.destination_remove", json!({"id": 4}), "needs `id`"),
    ];
    for (id, params, want) in cases {
        let e = run(&mut a, &ctx, id, params.clone()).unwrap_err();
        assert!(e.contains(want), "{id} {params}: {e}");
        assert_eq!(*a.studio.profile(), before, "{id} {params}");
    }
}

#[test]
fn a_destination_is_changed_and_an_unchanged_one_is_not_saved_again() {
    let mut a = app();
    let ctx = egui::Context::default();
    run(&mut a, &ctx, "stream.destination_add", json!({})).unwrap();
    let r = run(&mut a, &ctx, "stream.destination_set", json!({"id": "main", "name": "Main", "key": "held"}));
    assert_eq!(r.unwrap(), json!({"id": "main", "changed": true}));
    a.act(&ctx, Act::run("stream.destination_set", json!({"id": "main", "server": "rtmp://m.example/live"})));
    let d = a.studio.profile().stream.destination("main").cloned().unwrap();
    assert_eq!((d.name.as_str(), d.server.as_str(), d.key), ("Main", "rtmp://m.example/live", KeyRef::Held("main".into())));
    // A held key keeps its name when `held_name` is left out, and takes a new one when it is given.
    a.act(&ctx, Act::run("stream.destination_set", json!({"id": "main", "key": "held", "held_name": "evening"})));
    run(&mut a, &ctx, "stream.destination_set", json!({"id": "main", "key": "held"})).unwrap();
    run(&mut a, &ctx, "stream.destination_set", json!({"id": "main", "key": "held", "held_name": "evening"})).unwrap();
    assert_eq!(a.studio.profile().stream.destination("main").map(|d| d.key.clone()), Some(KeyRef::Held("evening".into())));
    let r = run(&mut a, &ctx, "stream.destination_set", json!({"id": "main", "name": "Main", "enabled": true}));
    assert_eq!(r.unwrap(), json!({"id": "main", "changed": false}));
    run(&mut a, &ctx, "stream.destination_set", json!({"id": "main", "enabled": false, "key": "none"})).unwrap();
    let d = a.studio.profile().stream.destination("main").cloned().unwrap();
    assert!(!d.enabled && d.key == KeyRef::None);
}

#[test]
fn reconnect_settings_are_changed_listed_and_checked() {
    let mut a = app();
    let ctx = egui::Context::default();
    let defaults = json!({"enabled": true, "first_delay_s": 2, "max_delay_s": 30, "max_tries": 10});
    let listed = run(&mut a, &ctx, "stream.destinations", json!({})).unwrap();
    assert_eq!(listed["reconnect"], defaults);
    assert!(listed.get("running_reconnect").is_none(), "no stream runs");
    run(&mut a, &ctx, "app.settings", json!({})).unwrap();
    let r = run(&mut a, &ctx, "stream.reconnect_set", json!({"first_delay_s": 5, "max_delay_s": 20, "max_tries": 4})).unwrap();
    let want = json!({"enabled": true, "first_delay_s": 5, "max_delay_s": 20, "max_tries": 4});
    assert_eq!(r, json!({"changed": true, "reconnect": want}));
    assert_eq!(run(&mut a, &ctx, "stream.destinations", json!({})).unwrap()["reconnect"], want);
    assert_eq!(a.settings.as_ref().map(|w| w.draft.stream.reconnect), Some(a.studio.profile().stream.reconnect), "an open Settings window follows");
    // An unsaved edit in Settings stays when the command changes another value.
    if let Some(w) = &mut a.settings {
        w.draft.stream.reconnect.first_delay_s = 7;
    }
    run(&mut a, &ctx, "stream.reconnect_set", json!({"max_tries": 6})).unwrap();
    let draft = a.settings.as_ref().map(|w| (w.draft.stream.reconnect.first_delay_s, w.draft.stream.reconnect.max_tries));
    assert_eq!(draft, Some((7, 6)));
    assert_eq!(a.studio.profile().stream.reconnect.first_delay_s, 5, "the unsaved edit is not saved");
    // A draft the change would put out of range takes the saved settings.
    if let Some(w) = &mut a.settings {
        w.draft.stream.reconnect.first_delay_s = 40;
    }
    run(&mut a, &ctx, "stream.reconnect_set", json!({"max_delay_s": 25})).unwrap();
    assert_eq!(a.settings.as_ref().map(|w| w.draft.stream.reconnect), Some(a.studio.profile().stream.reconnect));
    run(&mut a, &ctx, "stream.reconnect_set", json!({"enabled": false})).unwrap();
    assert!(!a.studio.profile().stream.reconnect.enabled);
    assert_eq!(a.studio.profile().stream.reconnect.max_tries, 6, "values left out are kept");
    for bad in [
        json!({"first_delay_s": 0}),
        json!({"first_delay_s": 61}),
        json!({"max_delay_s": 4}),
        json!({"max_delay_s": 601}),
        json!({"max_tries": 0}),
        json!({"max_tries": 101}),
        json!({"max_tries": -1}),
        json!({"max_tries": 2.5}),
        json!({"max_tries": "4"}),
        json!({"enabled": "no"}),
        json!({"first_delay_s": 30, "max_tries": 0}),
    ] {
        let before = a.studio.profile().stream.reconnect;
        assert!(run(&mut a, &ctx, "stream.reconnect_set", bad.clone()).is_err(), "{bad}");
        assert_eq!(a.studio.profile().stream.reconnect, before, "{bad} changed nothing");
    }
    let e = run(&mut a, &ctx, "stream.reconnect_set", json!({"max_tries": 101})).unwrap_err();
    assert!(e.contains("1 to 100"), "{e}");
    assert!(crate::commands::ui_params("stream.reconnect_set").contains("max_tries?"));
}

#[test]
fn an_unchanged_set_does_not_save() {
    let dir = std::env::temp_dir().join(format!("studiocraft-ui-reconnect-save-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (store, _) = Store::open(craft_settings::Location::Dir(dir.clone()));
    let mut a = StudioApp::boot(store, None, Vec::new());
    let ctx = egui::Context::default();
    // A file where the profiles folder goes makes any save fail.
    let profiles = dir.join("profiles");
    let _ = std::fs::remove_dir_all(&profiles);
    std::fs::write(&profiles, b"").unwrap();
    let same = run(&mut a, &ctx, "stream.reconnect_set", json!({"enabled": true, "max_tries": 10}));
    let empty = run(&mut a, &ctx, "stream.reconnect_set", json!({}));
    let changed = run(&mut a, &ctx, "stream.reconnect_set", json!({"max_tries": 3}));
    let kept = a.studio.profile().stream.reconnect.max_tries;
    let _ = std::fs::remove_file(&profiles);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(same.map(|v| v["changed"].clone()), Ok(json!(false)), "nothing to save, so the failing save is not tried");
    assert_eq!(empty.map(|v| v["changed"].clone()), Ok(json!(false)));
    assert!(changed.unwrap_err().contains("could not be saved"));
    assert_eq!(kept, 10, "a change that could not be saved is put back");
}

#[test]
fn changes_reach_an_open_settings_window() {
    let mut a = app();
    let ctx = egui::Context::default();
    run(&mut a, &ctx, "app.settings", json!({})).unwrap();
    run(&mut a, &ctx, "stream.destination_add", json!({"server": "rtmp://a.example/live", "key": "none"})).unwrap();
    let draft = a.settings.as_ref().map(|w| w.draft.stream.destinations.clone()).unwrap();
    assert_eq!(draft, a.studio.profile().stream.destinations);
    // An unsaved edit in Settings stays when another destination changes.
    if let Some(w) = &mut a.settings
        && let Some(d) = w.draft.stream.destinations.first_mut()
    {
        d.server = "rtmp://typed.example/live".into();
    }
    run(&mut a, &ctx, "stream.destination_add", json!({"name": "Backup"})).unwrap();
    run(&mut a, &ctx, "stream.destination_set", json!({"id": "destination-2", "server": "rtmp://b.example/live"})).unwrap();
    let draft = a.settings.as_ref().map(|w| w.draft.stream.destinations.clone()).unwrap();
    assert_eq!(draft.len(), 2);
    assert_eq!(draft[0].server, "rtmp://typed.example/live");
    assert_eq!(a.studio.profile().stream.destinations[0].server, "rtmp://a.example/live");
    assert_eq!((draft[1].name.as_str(), draft[1].server.as_str()), ("Backup", "rtmp://b.example/live"));
    run(&mut a, &ctx, "stream.destination_remove", json!({"id": "destination-2"})).unwrap();
    let draft = a.settings.as_ref().map(|w| w.draft.stream.destinations.clone()).unwrap();
    assert_eq!(draft.iter().map(|d| d.server.as_str()).collect::<Vec<_>>(), ["rtmp://typed.example/live"]);
}

#[test]
fn destinations_start_and_stop_only_in_a_running_stream() {
    let mut a = app();
    let ctx = egui::Context::default();
    run(&mut a, &ctx, "stream.destination_add", json!({})).unwrap();
    for id in ["stream.destination_start", "stream.destination_stop"] {
        let e = run(&mut a, &ctx, id, json!({"id": "main"})).unwrap_err();
        assert!(e.contains("the stream is not running"), "{id}: {e}");
        assert!(run(&mut a, &ctx, id, json!({})).unwrap_err().contains("needs `id`"));
    }
}

#[test]
fn a_destination_is_removed_and_its_open_details_close() {
    let mut a = app();
    let ctx = egui::Context::default();
    run(&mut a, &ctx, "view.streaming", json!({})).unwrap();
    run(&mut a, &ctx, "stream.destination_add", json!({})).unwrap();
    // A destination just added opens its details.
    assert_eq!(a.streaming.as_ref().and_then(|p| p.editing.as_ref()).map(|e| e.id.as_str()), Some("main"));
    run(&mut a, &ctx, "stream.destination_add", json!({})).unwrap();
    run(&mut a, &ctx, "stream.destination_remove", json!({"id": "destination-2"})).unwrap();
    assert_eq!(ids(&a), ["main"]);
    a.streaming = Some(StreamingPanel {
        editing: a.studio.profile().stream.destination("main").map(Edit::of),
        profile: a.studio.profile().name.clone(),
        ..StreamingPanel::default()
    });
    assert_eq!(run(&mut a, &ctx, "stream.destination_remove", json!({"id": "main"})).unwrap(), json!({"removed": "main"}));
    assert!(ids(&a).is_empty());
    assert!(a.streaming.as_ref().is_some_and(|p| p.editing.is_none()));
}

#[test]
fn the_list_hides_keys_and_says_which_held_keys_are_set() {
    let mut a = app();
    let ctx = egui::Context::default();
    // The window's own action gives the first destination the profile's key with a server.
    a.act(&ctx, Act::run("stream.destination_add", json!({"server": "rtmp://a.example/live"})));
    run(&mut a, &ctx, "stream.destination_add", json!({"server": "rtmp://b.example/live/secret-key?auth=token"})).unwrap();
    a.act(&ctx, Act::run("stream.destination_add", json!({"server": "rtmp://c.example/live/room", "key": "held"})));
    let list = run(&mut a, &ctx, "stream.destinations", json!({})).unwrap();
    assert_eq!(list["running"], json!(false));
    assert_eq!(list["max"], json!(16));
    let d = list["destinations"].as_array().cloned().unwrap();
    assert_eq!(d.len(), 3);
    assert_eq!(d[0]["key"], "profile");
    // The profile's key is empty, so the address could end with a key.
    assert_eq!(d[0]["server"], "rtmp://a.example/live");
    assert_eq!(d[1]["server"], "rtmp://b.example/live/•••?•••");
    assert!(!list.to_string().contains("secret-key") && !list.to_string().contains("token"), "{list}");
    // The end of the address is hidden whichever key source the destination uses.
    assert_eq!(
        (d[2]["server"].as_str(), d[2]["held_name"].as_str(), d[2]["held"].as_bool()),
        (Some("rtmp://c.example/live/•••"), Some("destination-3"), Some(false))
    );
    assert!(!list.to_string().contains("room"), "{list}");
    assert!(d.iter().all(|d| d["status"] == "idle"));
    a.act(&ctx, Act::HoldStreamKey { name: "destination-3".into(), key: "k".into() });
    assert!(a.studio.stream_key_held("destination-3"));
    let list = run(&mut a, &ctx, "stream.destinations", json!({})).unwrap();
    assert_eq!(list["destinations"][2]["held"], json!(true));
    a.act(&ctx, Act::HoldStreamKey { name: "destination-3".into(), key: String::new() });
    assert!(!a.studio.stream_key_held("destination-3"), "an empty key forgets it");
}

#[test]
fn a_change_that_cant_be_saved_is_put_back_and_can_be_made_again() {
    let dir = std::env::temp_dir().join(format!("studiocraft-ui-streaming-save-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (store, _) = Store::open(craft_settings::Location::Dir(dir.clone()));
    let mut a = StudioApp::boot(store, None, Vec::new());
    let ctx = egui::Context::default();
    // A file where the profiles folder goes makes the save fail.
    let profiles = dir.join("profiles");
    let _ = std::fs::remove_dir_all(&profiles);
    std::fs::write(&profiles, b"").unwrap();
    let r = run(&mut a, &ctx, "stream.destination_add", json!({"server": "rtmp://a.example/live", "key": "none"}));
    let after_failure = ids(&a);
    std::fs::remove_file(&profiles).unwrap();
    let again = run(&mut a, &ctx, "stream.destination_add", json!({"server": "rtmp://a.example/live", "key": "none"}));
    let saved = a.store.load_profile(&a.studio.profile().name).map(|p| p.stream.destinations.len());
    let _ = std::fs::remove_dir_all(&dir);
    assert!(r.unwrap_err().contains("could not be saved"));
    assert!(after_failure.is_empty(), "the change was put back: {after_failure:?}");
    assert_eq!(again.unwrap(), json!({"id": "main"}));
    assert_eq!(saved, Ok(1));
}

#[test]
fn a_new_destination_does_not_take_an_id_the_running_stream_uses() {
    let state =
        |id: &str| DestinationState { id: id.into(), target: String::new(), status: DestinationStatus::Stopped, bytes: 0, dropped: 0, reconnects: 0 };
    let empty = StreamSettings { destinations: Vec::new(), ..StreamSettings::default() };
    assert_eq!(new_id(&empty, &[]), "main");
    assert_eq!(new_id(&empty, &[state("main")]), "destination-2", "`main` was removed while the stream runs");
    let one = StreamSettings { destinations: vec![Destination { id: "main".into(), ..Destination::default() }], ..StreamSettings::default() };
    assert_eq!(new_id(&one, &[state("main"), state("destination-2")]), "destination-3");
}

#[test]
fn a_change_reaches_only_its_own_destination_in_an_open_settings_draft() {
    let mut a = app();
    let ctx = egui::Context::default();
    run(&mut a, &ctx, "app.settings", json!({})).unwrap();
    // The Settings draft already holds an unsaved first destination.
    if let Some(w) = &mut a.settings {
        w.draft.stream.destinations = vec![Destination { id: "main".into(), server: "rtmp://typed.example/live".into(), ..Destination::default() }];
    }
    run(&mut a, &ctx, "stream.destination_add", json!({"server": "rtmp://a.example/live", "key": "none"})).unwrap();
    let draft = a.settings.as_ref().map(|w| w.draft.stream.destinations.clone()).unwrap();
    assert_eq!(draft, a.studio.profile().stream.destinations, "the added destination replaces the draft's one with its id");
}

#[test]
fn switching_profiles_closes_open_details() {
    let mut a = app();
    let ctx = egui::Context::default();
    run(&mut a, &ctx, "view.streaming", json!({})).unwrap();
    run(&mut a, &ctx, "stream.destination_add", json!({"server": "rtmp://a.example/live", "key": "none"})).unwrap();
    assert!(a.streaming.as_ref().is_some_and(|p| p.editing.is_some()));
    a.named(crate::Named::DuplicateProfile, "Other").unwrap();
    run(&mut a, &ctx, "stream.destinations", json!({})).unwrap();
    assert!(a.streaming.as_ref().is_some_and(|p| p.editing.is_none()), "the details belonged to the other profile");
    run(&mut a, &ctx, "stream.destination_add", json!({})).unwrap();
    assert!(a.streaming.as_ref().is_some_and(|p| p.editing.is_some() && p.profile == "Other"));
    // Renaming the profile keeps its open details.
    a.named(crate::Named::RenameProfile, "Renamed").unwrap();
    run(&mut a, &ctx, "stream.destinations", json!({})).unwrap();
    assert!(a.streaming.as_ref().is_some_and(|p| p.editing.is_some() && p.profile == "Renamed"));
    // A refused Save keeps the details open with what was typed; one that is made closes them.
    assert!(run(&mut a, &ctx, "stream.destination_set", json!({"id": "destination-2", "server": "rtmp://h/app\n"})).is_err());
    assert!(a.streaming.as_ref().is_some_and(|p| p.editing.as_ref().is_some_and(|e| e.id == "destination-2")));
    run(&mut a, &ctx, "stream.destination_set", json!({"id": "destination-2", "server": "rtmp://h/app"})).unwrap();
    assert!(a.streaming.as_ref().is_some_and(|p| p.editing.is_none()));
    // A stream that does not run belongs to no profile.
    assert_eq!(a.studio.stream_profile(), None);
}

#[test]
fn a_held_key_is_described_as_never_saved() {
    let held = panel_key_source(&KeyRef::Held("night".into()));
    assert!(held.contains("night") && held.contains("never saved"), "{held}");
    assert!(!held.contains("saved in this profile"), "{held}");
    assert_eq!(panel_key_source(&KeyRef::Profile), crate::settings::key_source(&KeyRef::Profile));
}

#[test]
fn servers_are_shown_without_their_key() {
    assert_eq!(shown_server("rtmp://h/app/key"), "rtmp://h/app/•••");
    assert_eq!(shown_server(" rtmp://h/app/key/ "), "rtmp://h/app/•••");
    assert_eq!(shown_server("rtmp://h/app"), "rtmp://h/app", "no key in the address");
    assert_eq!(shown_server("rtmp://h"), "rtmp://h");
    assert_eq!(shown_server("rtmps://h/app?auth=x"), "rtmps://h/app?•••");
    assert_eq!(shown_server(""), "");
    assert_eq!(shown_server("not a url/with/slashes"), "not a url/with/slashes");
    // A user name and password before the host are hidden up to the authority's last `@`.
    assert_eq!(shown_server("rtmp://user:pass@h/app"), "rtmp://•••@h/app");
    assert_eq!(shown_server("rtmps://u:p@ss@h:443/app/key"), "rtmps://•••@h:443/app/•••");
    assert_eq!(shown_server("rtmp://u:pa?ss@h"), "rtmp://•••@h");
    assert_eq!(shown_server("rtmp://u:pass@h?auth=x"), "rtmp://•••@h?•••");
    assert_eq!(shown_server("rtmp://h/app/a@b"), "rtmp://h/app/•••", "an `@` after the host is not a user name");
}

#[test]
fn commands_do_not_send_the_profile_key_to_a_new_server() {
    let mut a = app();
    let ctx = egui::Context::default();
    let refused = |a: &mut StudioApp, params: Value, want: &str| {
        let before = a.studio.profile().clone();
        let id = if params.get("id").is_some() { "stream.destination_set" } else { "stream.destination_add" };
        let e = run(a, &ctx, id, params.clone()).unwrap_err();
        assert!(e.contains(want), "{params}: {e}");
        assert_eq!(*a.studio.profile(), before, "{params}");
    };
    let new_server = "would send the profile's stream key to a new server";
    let only_main = "only the destination `main` takes `key`: `profile`";
    // A first destination added by a command with a server keeps the profile's key only from the window.
    refused(&mut a, json!({"server": "rtmp://other.example/live"}), new_server);
    refused(&mut a, json!({"server": "rtmp://other.example/live", "key": "profile"}), new_server);
    run(&mut a, &ctx, "stream.destination_add", json!({})).unwrap();
    assert_eq!(a.studio.profile().stream.destinations[0].key, KeyRef::Profile);
    refused(&mut a, json!({"id": "main", "server": "rtmp://other.example/live"}), new_server);
    refused(&mut a, json!({"id": "main", "server": " rtmp://other.example/live ", "key": "profile"}), new_server);
    // Other destinations never take the profile's key from a command.
    refused(&mut a, json!({"key": "profile"}), only_main);
    run(&mut a, &ctx, "stream.destination_add", json!({"server": "rtmp://b.example/live"})).unwrap();
    refused(&mut a, json!({"id": "destination-2", "key": "profile"}), only_main);
    // The primary destination's server changes with another key, and the profile's key does not come back to it.
    run(&mut a, &ctx, "stream.destination_set", json!({"id": "main", "server": "rtmp://m.example/live", "key": "none"})).unwrap();
    refused(&mut a, json!({"id": "main", "key": "profile"}), new_server);
    // Changes that leave the profile's key with the server it already goes to are made.
    a.act(&ctx, Act::run("stream.destination_set", json!({"id": "main", "key": "profile"})));
    assert_eq!(a.studio.profile().stream.destinations[0].key, KeyRef::Profile, "the window sets the key");
    let r = run(&mut a, &ctx, "stream.destination_set", json!({"id": "main", "server": "rtmp://m.example/live", "key": "profile", "name": "Main"}));
    assert_eq!(r.unwrap(), json!({"id": "main", "changed": true}));
    run(&mut a, &ctx, "stream.destination_set", json!({"id": "main", "server": ""})).unwrap();
    refused(&mut a, json!({"id": "main", "server": "rtmp://m.example/live"}), new_server);
    run(&mut a, &ctx, "stream.destination_set", json!({"id": "main", "server": "rtmp://m.example/live", "key": "none"})).unwrap();
    // The window's own Save sends the profile's key wherever the user typed.
    a.act(&ctx, Act::run("stream.destination_set", json!({"id": "destination-2", "server": "rtmp://b2.example/live", "key": "profile"})));
    let d = a.studio.profile().stream.destination("destination-2").cloned().unwrap();
    assert_eq!((d.server.as_str(), d.key), ("rtmp://b2.example/live", KeyRef::Profile));
    // A command after the window's action is a command again.
    refused(&mut a, json!({"id": "destination-2", "server": "rtmp://other.example/live"}), new_server);
}

#[test]
fn commands_do_not_send_a_held_key_to_a_new_server() {
    let mut a = app();
    let ctx = egui::Context::default();
    let refused = |a: &mut StudioApp, params: Value, want: &str| {
        let before = a.studio.profile().clone();
        let id = if params.get("id").is_some() { "stream.destination_set" } else { "stream.destination_add" };
        let e = run(a, &ctx, id, params.clone()).err().unwrap_or_else(|| panic!("{params} was made"));
        assert!(e.contains(want), "{params}: {e}");
        assert_eq!(*a.studio.profile(), before, "{params}");
    };
    let new_server = "would send its session key to a new server";
    let not_used = "does not use the session key `night`";
    let key = |a: &StudioApp, id: &str| a.studio.profile().stream.destination(id).map(|d| (d.server.clone(), d.key.clone()));
    let night = || ("rtmp://n.example/live".to_string(), KeyRef::Held("night".into()));
    a.act(&ctx, Act::run("stream.destination_add", json!({})));
    a.act(&ctx, Act::run("stream.destination_add", json!({"server": "rtmp://n.example/live", "key": "held", "held_name": "night"})));
    assert_eq!(key(&a, "destination-2"), Some(night()), "the window adds a held key with a server");
    // A new destination takes neither a held key with a server nor another destination's held key.
    refused(&mut a, json!({"server": "rtmp://other.example/live", "key": "held"}), new_server);
    refused(&mut a, json!({"key": "held", "held_name": "night"}), not_used);
    refused(&mut a, json!({"server": "rtmp://n.example/live", "key": "held", "held_name": "night"}), not_used);
    // A destination's held key does not go to a new server, and the destination does not take another held key.
    refused(&mut a, json!({"id": "destination-2", "server": "rtmp://other.example/live"}), new_server);
    refused(&mut a, json!({"id": "destination-2", "server": " rtmp://other.example/live ", "key": "held"}), new_server);
    refused(&mut a, json!({"id": "main", "key": "held", "held_name": "night"}), not_used);
    let r = run(
        &mut a,
        &ctx,
        "stream.destination_set",
        json!({"id": "destination-2", "server": " rtmp://n.example/live", "key": "held", "held_name": "night"}),
    );
    assert_eq!(r.unwrap(), json!({"id": "destination-2", "changed": false}), "the name the destination already uses is taken");
    run(&mut a, &ctx, "stream.destination_set", json!({"id": "destination-2", "name": "Night"})).unwrap();
    // An empty server and then a new one is refused.
    run(&mut a, &ctx, "stream.destination_set", json!({"id": "destination-2", "server": ""})).unwrap();
    refused(&mut a, json!({"id": "destination-2", "server": "rtmp://other.example/live"}), new_server);
    // No key and then the held key again is refused.
    a.act(&ctx, Act::run("stream.destination_set", json!({"id": "destination-2", "server": "rtmp://n.example/live"})));
    assert_eq!(key(&a, "destination-2"), Some(night()));
    run(&mut a, &ctx, "stream.destination_set", json!({"id": "destination-2", "key": "none"})).unwrap();
    refused(&mut a, json!({"id": "destination-2", "key": "held"}), new_server);
    refused(&mut a, json!({"id": "destination-2", "key": "held", "held_name": "night"}), not_used);
    // A removal and then an add with the same id is refused the held key with a server.
    run(&mut a, &ctx, "stream.destination_remove", json!({"id": "destination-2"})).unwrap();
    refused(&mut a, json!({"server": "rtmp://n.example/live", "key": "held"}), new_server);
    refused(&mut a, json!({"key": "held", "held_name": "night"}), not_used);
    assert_eq!(run(&mut a, &ctx, "stream.destination_add", json!({"key": "held"})).unwrap(), json!({"id": "destination-2"}));
    refused(&mut a, json!({"id": "destination-2", "server": "rtmp://n.example/live"}), new_server);
    // The window's own Save sends the held key wherever the user typed, and a command after it is a command again.
    a.act(
        &ctx,
        Act::run("stream.destination_set", json!({"id": "destination-2", "server": "rtmp://n.example/live", "key": "held", "held_name": "night"})),
    );
    assert_eq!(key(&a, "destination-2"), Some(night()));
    refused(&mut a, json!({"id": "destination-2", "server": "rtmp://other.example/live"}), new_server);
}

#[test]
fn each_destination_shows_its_own_status() {
    let stream = StreamSettings {
        destinations: vec![
            Destination { id: "a".into(), name: "First".into(), server: "rtmp://a.example/live/hidden-a".into(), ..Destination::default() },
            Destination {
                id: "b".into(),
                name: "Second".into(),
                server: "rtmp://b.example/live".into(),
                key: KeyRef::Held("b".into()),
                ..Destination::default()
            },
            Destination { id: "c".into(), server: "rtmp://c.example/live".into(), enabled: false, ..Destination::default() },
            Destination { id: "d".into(), server: "rtmp://d.example/live".into(), ..Destination::default() },
        ],
        ..StreamSettings::default()
    };
    let live = [
        state("a", DestinationStatus::Failed(Failure::new(Cause::RejectedPublish, "the server refused publish: NetStream.Publish.BadName"))),
        state("b", DestinationStatus::Live),
        state("c", DestinationStatus::Retrying { attempt: 3, failure: Failure::new(Cause::Lost, "the server closed the connection") }),
    ];
    let w = Window::new(Shown { running: true, live: live.to_vec(), ..Shown::of(stream.clone()) }, StreamingPanel::default());
    let texts = w.texts();
    for want in [
        "First",
        "Second",
        "c",
        "Failed: the server refused the stream; check the stream key",
        "Live",
        "Trying again (try 3): the connection was lost",
        "Not in this stream; it is sent to from the next start",
        "rtmp://a.example/live/•••",
        "No key is held for this session yet",
        "4 of 16 destinations",
    ] {
        assert!(texts.iter().any(|t| t == want), "{want} in {texts:?}");
    }
    assert!(!texts.iter().any(|t| t.contains("hidden-a")), "{texts:?}");
    // A failed destination offers Start, and the others that are sending offer Stop.
    assert_eq!(texts.iter().filter(|t| *t == "Start").count(), 1, "{texts:?}");
    assert_eq!(texts.iter().filter(|t| *t == "Stop").count(), 2, "{texts:?}");
    // A destination the stream sends to cannot be removed, and its Remove says why.
    let tree = w.f.tree();
    let mut removes: Vec<_> = tree.with_role(craft_ui::contract::Role::BUTTON).into_iter().filter(|&k| tree.name_of(k) == Some("Remove")).collect();
    // Top to bottom, in the order of the destinations.
    removes.sort_by(|&a, &b| {
        let top = |k| tree.bounds_of(k).map_or(f32::INFINITY, |r| r.top());
        top(a).total_cmp(&top(b))
    });
    assert_eq!(removes.len(), 4, "{texts:?}");
    let off: Vec<bool> = removes.iter().map(|&k| w.f.tree().is_disabled_key(k)).collect();
    assert_eq!(off, [false, true, true, false], "the failed and the unsent destinations can be removed");
    let reason = "Stop this destination before removing it";
    assert!(removes.iter().filter(|&&k| w.f.tree().is_disabled_key(k)).all(|&k| w.f.tree().description_of(k) == Some(reason)));
    assert!(w.acts.borrow().is_empty(), "drawing does nothing");
    // Without a stream each destination says whether starting the stream sends to it.
    let w = Window::new(Shown::of(stream), StreamingPanel::default());
    let texts = w.texts();
    assert_eq!(texts.iter().filter(|t| *t == "Sent to when the stream starts").count(), 3, "{texts:?}");
    assert_eq!(texts.iter().filter(|t| *t == "Off").count(), 1, "{texts:?}");
    assert!(!texts.iter().any(|t| t == "Start" || t == "Stop"), "{texts:?}");
}

#[test]
fn a_failure_is_listed_with_its_cause_and_addresses() {
    let d = Destination { id: "a".into(), server: "rtmp://a.example/live".into(), ..Destination::default() };
    let failure = Failure {
        cause: Cause::TimedOut,
        detail: "could not connect to the server: timed out; 1 other address also failed".into(),
        addresses: vec![
            AddressOutcome { address: "[2001:db8::1]:1935".into(), cause: Cause::NoRoute, detail: "network unreachable".into() },
            AddressOutcome { address: "192.0.2.1:1935".into(), cause: Cause::TimedOut, detail: "timed out".into() },
        ],
    };
    let retrying = state("a", DestinationStatus::Retrying { attempt: 2, failure: failure.clone() });
    let v = listed(&d, true, Some(&retrying), false);
    assert_eq!(v["status"], json!("retrying"));
    assert_eq!(v["error"], json!(failure.detail), "the error keeps the connection's own text");
    assert_eq!(v["cause"], json!("timed_out"));
    assert_eq!(
        v["addresses"],
        json!([
            {"address": "[2001:db8::1]:1935", "cause": "no_route", "error": "network unreachable"},
            {"address": "192.0.2.1:1935", "cause": "timed_out", "error": "timed out"},
        ])
    );
    // The row names the cause, and its hover holds the error and each address.
    assert_eq!(status_text(&d, true, Some(&retrying), false).0, "Trying again (try 2): the server did not answer in time");
    let detail = status_detail(true, Some(&retrying)).unwrap();
    assert_eq!(
        detail,
        "could not connect to the server: timed out; 1 other address also failed\n\
         [2001:db8::1]:1935: this computer has no network route to this address (network unreachable)\n\
         192.0.2.1:1935: the server did not answer in time (timed out)"
    );
    // A failure without addresses lists none, and a live destination has no cause.
    let failed = state("a", DestinationStatus::Failed(Failure::new(Cause::BadKey, "the stream key is not valid: empty")));
    let v = listed(&d, true, Some(&failed), false);
    assert_eq!((v["status"].clone(), v["cause"].clone()), (json!("failed"), json!("bad_key")));
    assert!(v.get("addresses").is_none(), "{v}");
    let live = state("a", DestinationStatus::Live);
    let v = listed(&d, true, Some(&live), false);
    assert!(v.get("cause").is_none() && v.get("error").is_none(), "{v}");
    assert!(status_detail(true, Some(&live)).is_none());
    // Every cause has its own text.
    let texts: std::collections::HashSet<&str> = Cause::ALL.iter().map(|c| cause_text(*c)).collect();
    assert_eq!(texts.len(), Cause::ALL.len());
}

#[test]
fn a_destination_waiting_for_the_network_says_so() {
    let d = Destination { id: "a".into(), server: "rtmp://a.example/live".into(), ..Destination::default() };
    let failure = Failure::new(Cause::LookupFailed, "the server's name did not resolve: no network");
    let waiting = state("a", DestinationStatus::WaitingForNetwork { attempt: 3, failure: failure.clone() });
    let v = listed(&d, true, Some(&waiting), false);
    assert_eq!(v["status"], json!("waiting_for_network"));
    assert_eq!((v["attempt"].clone(), v["cause"].clone()), (json!(3), json!("lookup_failed")));
    assert_eq!(v["error"], json!(failure.detail));
    assert_eq!(
        status_text(&d, true, Some(&waiting), false),
        ("Waiting for the network (try 3): the server's name could not be looked up".into(), Tone::Warn)
    );
    assert_eq!(status_detail(true, Some(&waiting)).as_deref(), Some("the server's name did not resolve: no network"));
}

#[test]
fn the_pause_row_pauses_resumes_and_adds_a_minute() {
    let click = |w: &mut Window, label: &str| {
        let Some(button) = w.f.by_label(label) else { panic!("no {label}: {:?}", w.texts()) };
        w.f.click(&button).frame(Vec::new());
    };
    let ran = |w: &Window| -> Vec<(String, Value)> {
        w.acts.borrow().iter().filter_map(|a| if let Act::Run(c) = a { Some((c.id.clone(), c.params.clone())) } else { None }).collect()
    };
    // Not paused: Pause pauses with the profile's settings, and +1 min is off and says why.
    let mut w = Window::new(Shown::of(StreamSettings::default()), StreamingPanel::default());
    let texts = w.texts();
    assert!(texts.iter().any(|t| t == "Pause screen") && !texts.iter().any(|t| t == "Resume"), "{texts:?}");
    assert!(w.disabled("+1 min"));
    let more = w.f.by_label("+1 min").map(|t| t.node);
    assert_eq!(more.and_then(|k| w.f.tree().description_of(k)), Some("The program is not paused"));
    assert!(ran(&w).is_empty(), "drawing does nothing");
    click(&mut w, "+1 min");
    assert!(ran(&w).is_empty(), "+1 min that is off runs nothing");
    click(&mut w, "Pause");
    assert_eq!(ran(&w), [("pause.start".to_string(), json!({}))]);
    // Paused with a countdown: the time left, Resume and +1 min.
    let counting = Shown { paused: Some(Some(272_000)), paused_for: Some(28_000), ..Shown::of(StreamSettings::default()) };
    let mut w = Window::new(counting, StreamingPanel::default());
    let texts = w.texts();
    assert!(texts.iter().any(|t| t == "4:32 left") && !texts.iter().any(|t| t == "Pause"), "{texts:?}");
    assert!(!w.disabled("+1 min"));
    click(&mut w, "+1 min");
    click(&mut w, "Resume");
    assert_eq!(ran(&w), [("pause.extend".to_string(), json!({"seconds": 60})), ("pause.stop".to_string(), json!({}))]);
    // Without a countdown the row shows the time paused, and at zero that the countdown ended.
    let open = Shown { paused: Some(None), paused_for: Some(130_400), ..Shown::of(StreamSettings::default()) };
    let texts = Window::new(open, StreamingPanel::default()).texts();
    assert!(texts.iter().any(|t| t == "Paused for 2:10"), "{texts:?}");
    let zero = Shown { paused: Some(Some(0)), paused_for: Some(300_000), ..Shown::of(StreamSettings::default()) };
    let texts = Window::new(zero, StreamingPanel::default()).texts();
    assert!(texts.iter().any(|t| t == "The countdown ended"), "{texts:?}");
    assert_eq!(pause_time(None, Some(5_000)), None, "nothing while not paused");
    assert_eq!(pause_time(Some(Some(3_723_000)), None).as_deref(), Some("1:02:03 left"));
    assert_eq!(pause_time(Some(None), None).as_deref(), Some("Paused for 0:00"));
}

#[test]
fn a_live_destination_says_it_sends_the_pause_screen_while_paused() {
    let stream = StreamSettings { destinations: vec![turned("a", true), turned("b", true), turned("c", true)], ..StreamSettings::default() };
    let live = vec![
        state("a", DestinationStatus::Live),
        state("b", DestinationStatus::Retrying { attempt: 2, failure: Failure::new(Cause::Lost, "the server closed the connection") }),
        state("c", DestinationStatus::Connecting),
    ];
    let paused = Shown { running: true, live: live.clone(), paused: Some(Some(60_000)), paused_for: Some(0), ..Shown::of(stream.clone()) };
    let texts = Window::new(paused, StreamingPanel::default()).texts();
    assert_eq!(texts.iter().filter(|t| *t == "Live · sending the pause screen").count(), 1, "{texts:?}");
    assert!(!texts.iter().any(|t| t == "Live"), "{texts:?}");
    assert!(texts.iter().any(|t| t == "Trying again (try 2): the connection was lost"), "a destination that is not live keeps its status");
    assert!(texts.iter().any(|t| t == "Connecting"), "{texts:?}");
    let shown = Window::new(Shown { running: true, live, ..Shown::of(stream) }, StreamingPanel::default()).texts();
    assert!(shown.iter().any(|t| t == "Live") && !shown.iter().any(|t| t.contains("pause screen")), "{shown:?}");
    assert_eq!(status_text(&turned("a", true), true, Some(&state("a", DestinationStatus::Live)), true).1, Tone::Good);
}

#[test]
fn the_window_shows_the_studios_pause() {
    let mut a = app();
    let ctx = crate::test_context();
    let painted = |a: &mut StudioApp| -> Vec<String> {
        fn walk(shape: &egui::Shape, texts: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(t) => texts.push(t.galley.text().to_string()),
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, texts)),
                _ => {}
            }
        }
        let mut texts = Vec::new();
        // A new window lays itself out unseen in its first frame, so the texts are of the second.
        for _ in 0..2 {
            let raw =
                egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1600.0, 1000.0))), ..Default::default() };
            a.before_input(&ctx);
            let mut out = ctx.run_ui(raw, |ui| a.frame(ui));
            out.textures_delta.clear();
            texts.clear();
            out.shapes.iter().for_each(|c| walk(&c.shape, &mut texts));
        }
        texts
    };
    run(&mut a, &ctx, "view.streaming", json!({})).unwrap();
    assert!(!painted(&mut a).iter().any(|t| t.ends_with(" left")), "nothing counts down before the pause");
    run(&mut a, &ctx, "pause.start", json!({"countdown_s": 120})).unwrap();
    let texts = painted(&mut a);
    assert!(texts.iter().any(|t| t == "2:00 left" || t == "1:59 left"), "{texts:?}");
    run(&mut a, &ctx, "pause.stop", json!({})).unwrap();
    assert!(!painted(&mut a).iter().any(|t| t.ends_with(" left")), "the row stops counting at Resume");
}

#[test]
fn open_details_save_what_was_typed() {
    let d = Destination {
        id: "b".into(),
        name: "B".into(),
        server: "rtmp://b.example/live".into(),
        key: KeyRef::Held("night".into()),
        ..Destination::default()
    };
    let mut e = Edit::of(&d);
    assert_eq!((e.key, e.held_name.as_str()), (KeyChoice::Held, "night"));
    e.server = "rtmp://b2.example/live".into();
    e.held_key = "typed".into();
    let p = e.params();
    assert_eq!(p, json!({"id": "b", "service": "", "name": "B", "server": "rtmp://b2.example/live", "key": "held", "held_name": "night"}));
    assert!(!p.to_string().contains("typed"), "a key typed for the session is not a command parameter");
    e.key = KeyChoice::Profile;
    assert_eq!(e.params(), json!({"id": "b", "service": "", "name": "B", "server": "rtmp://b2.example/live", "key": "profile"}));
}

#[test]
fn open_details_show_their_fields_and_mask_the_server() {
    let d = Destination {
        id: "b".into(),
        name: "B".into(),
        server: "rtmp://b.example/live".into(),
        key: KeyRef::Held("night".into()),
        ..Destination::default()
    };
    // The details of a destination are drawn with its fields, and the server field hides its text.
    let shown = |d: &Destination| Shown {
        held: vec!["night".into()],
        ..Shown::of(StreamSettings { destinations: vec![d.clone()], ..StreamSettings::default() })
    };
    let w = Window::new(shown(&d), StreamingPanel { editing: Some(Edit::of(&d)), ..StreamingPanel::default() });
    let texts = w.texts();
    for want in ["Name", "Server", "Stream key", "Session key name", "Key for this session", "Hold", "Forget", "Save", "Cancel"] {
        assert!(texts.iter().any(|t| t == want), "{want} in {texts:?}");
    }
    // The list shows the address, and the field hides it until Show, whatever the key source.
    assert_eq!(texts.iter().filter(|t| *t == "rtmp://b.example/live").count(), 1, "{texts:?}");
    assert!(texts.iter().any(|t| t.chars().all(|c| c == '•') && !t.is_empty()), "{texts:?}");
    assert!(!texts.iter().any(|t| t == "No key is held for this session yet"), "{texts:?}");
    // A key at the end of the address is hidden in the list and in the field.
    let d = Destination { id: "c".into(), server: "rtmp://c.example/live/secret-c".into(), ..Destination::default() };
    let mut w = Window::new(shown(&d), StreamingPanel { editing: Some(Edit::of(&d)), ..StreamingPanel::default() });
    let texts = w.texts();
    assert!(!texts.iter().any(|t| t.contains("secret-c")), "{texts:?}");
    assert!(texts.iter().any(|t| t == "rtmp://c.example/live/•••"), "{texts:?}");
    if let Some(e) = &mut w.panel.borrow_mut().editing {
        e.show_server = true;
    }
    w.f.frame(Vec::new());
    let texts = w.texts();
    assert!(texts.iter().any(|t| t == "rtmp://c.example/live/secret-c"), "{texts:?}");
    assert!(w.acts.borrow().is_empty(), "drawing does nothing");
}

#[test]
fn the_key_cards_offer_each_source_with_where_its_key_is_kept() {
    let d = Destination { id: "main".into(), server: "rtmp://a.example/live".into(), ..Destination::default() };
    let shown = Shown::of(StreamSettings { destinations: vec![d.clone()], ..StreamSettings::default() });
    let w = Window::new(shown, StreamingPanel { editing: Some(Edit::of(&d)), ..StreamingPanel::default() });
    let texts = w.texts();
    // Each source has a card named by its label, with the text that says where its key is kept,
    // in `KeyChoice::ALL` order: side by side from the start, or one under the other.
    let mut cards = Vec::new();
    for c in KeyChoice::ALL {
        let Some(card) = w.f.by_label(c.label()) else { panic!("no card for {}: {texts:?}", c.label()) };
        assert!(texts.iter().any(|t| t == c.description()), "{} in {texts:?}", c.description());
        cards.push(card.rect);
    }
    for pair in cards.windows(2) {
        assert!(pair[1].left() > pair[0].right() || pair[1].top() > pair[0].bottom(), "{cards:?}");
    }
    assert!(KeyChoice::Profile.description().contains("plain text"), "the profile's key is said to be kept as plain text");
    assert!(!texts.iter().any(|t| t.contains("Recommended")), "no card is recommended: {texts:?}");
    // The key choice is the cards; no list opens over the details.
    assert!(!texts.iter().any(|t| t == "None (a key at the end of the server address)"), "{texts:?}");
    assert!(w.acts.borrow().is_empty(), "drawing does nothing");
}

#[test]
fn a_key_card_chooses_its_source_and_save_sends_it() {
    let d = Destination { id: "b".into(), server: "rtmp://b.example/live".into(), ..Destination::default() };
    let shown = Shown::of(StreamSettings { destinations: vec![d.clone()], ..StreamSettings::default() });
    let mut w = Window::new(shown, StreamingPanel { editing: Some(Edit::of(&d)), ..StreamingPanel::default() });
    let key = |w: &Window| w.panel.borrow().editing.as_ref().map(|e| e.key);
    assert_eq!(key(&w), Some(KeyChoice::None));
    assert!(!w.texts().iter().any(|t| t == "Session key name"), "no session key fields for another source");
    // A click on the session card chooses it and shows its fields; nothing is saved yet.
    let Some(held) = w.f.by_label(KeyChoice::Held.label()) else { panic!("no session key card: {:?}", w.texts()) };
    w.f.click(&held).frame(Vec::new());
    assert_eq!(key(&w), Some(KeyChoice::Held));
    assert!(w.texts().iter().any(|t| t == "Session key name"), "{:?}", w.texts());
    assert!(w.acts.borrow().is_empty(), "choosing a card saves nothing");
    // A click on the profile card chooses it, and Save sends it.
    let Some(profile) = w.f.by_label(KeyChoice::Profile.label()) else { panic!("no profile key card: {:?}", w.texts()) };
    w.f.click(&profile).frame(Vec::new());
    assert_eq!(key(&w), Some(KeyChoice::Profile));
    assert!(!w.texts().iter().any(|t| t == "Session key name"), "{:?}", w.texts());
    let Some(save) = w.f.by_label("Save") else { panic!("no Save") };
    w.f.click(&save);
    let acts = w.acts.borrow();
    assert!(
        matches!(acts.as_slice(), [Act::Run(cmd)] if cmd.id == "stream.destination_set" && cmd.params["key"] == json!("profile")),
        "{}",
        acts.len()
    );
}

#[test]
fn hold_is_off_until_a_session_key_name_and_a_key_are_typed() {
    let d = Destination { id: "b".into(), server: "rtmp://b.example/live".into(), key: KeyRef::Held("night".into()), ..Destination::default() };
    let shown = Shown::of(StreamSettings { destinations: vec![d.clone()], ..StreamSettings::default() });
    let mut w = Window::new(shown, StreamingPanel { editing: Some(Edit::of(&d)), ..StreamingPanel::default() });
    assert!(w.disabled("Hold"), "no key is typed");
    assert!(w.disabled("Forget"), "no key is held under the name");
    let set = |w: &mut Window, name: &str, key: &str| {
        if let Some(e) = &mut w.panel.borrow_mut().editing {
            e.held_name = name.into();
            e.held_key = key.into();
        }
        w.f.frame(Vec::new());
    };
    set(&mut w, "night", "k");
    assert!(!w.disabled("Hold"), "a name and a key are typed");
    set(&mut w, " ", "k");
    assert!(w.disabled("Hold"), "a name of spaces is no name");
    set(&mut w, "night", "");
    assert!(w.disabled("Hold"), "an empty key");
    // Hold takes the key out of the field and holds it under the trimmed name.
    set(&mut w, " night ", "k");
    let Some(hold) = w.f.by_label("Hold") else { panic!("no Hold") };
    w.f.click(&hold).frame(Vec::new());
    let acts = w.acts.borrow();
    assert!(matches!(acts.as_slice(), [Act::HoldStreamKey { name, key }] if name == "night" && key == "k"), "{}", acts.len());
    assert!(w.panel.borrow().editing.as_ref().is_some_and(|e| e.held_key.is_empty()));
    drop(acts);
    // The key field takes a key of any length.
    set(&mut w, "night", &"k".repeat(1024));
    let Some(field) = w.f.by_label("Key for this session") else { panic!("no key field") };
    w.f.click(&field).type_text("x").frame(Vec::new());
    assert_eq!(w.panel.borrow().editing.as_ref().map(|e| e.held_key.len()), Some(1025));
}

/// The preset of the service `id`.
fn preset(id: &str) -> &'static services::Service {
    services::service(id).unwrap_or_else(|| panic!("no {id} preset"))
}

#[test]
fn a_destination_added_for_a_service_takes_its_documented_server() {
    let mut a = app();
    let ctx = egui::Context::default();
    let twitch = preset("twitch");
    // The preset's server counts as a new server for the profile's key.
    let e = run(&mut a, &ctx, "stream.destination_add", json!({"service": "twitch"})).unwrap_err();
    assert!(e.contains("would send the profile's stream key to a new server"), "{e}");
    assert!(ids(&a).is_empty());
    run(&mut a, &ctx, "stream.destination_add", json!({"service": "twitch", "key": "none"})).unwrap();
    let d = a.studio.profile().stream.destinations[0].clone();
    assert_eq!((d.service.as_str(), Some(d.server.as_str()), d.name.as_str()), ("twitch", twitch.server, ""));
    // A service that shows each account its own server leaves the server empty.
    run(&mut a, &ctx, "stream.destination_add", json!({"service": "youtube"})).unwrap();
    let d = a.studio.profile().stream.destination("destination-2").cloned().unwrap();
    assert_eq!((d.service.as_str(), d.server.as_str()), ("youtube", ""));
    // A server given with the service is used.
    run(&mut a, &ctx, "stream.destination_add", json!({"service": "facebook", "server": "rtmp://mine.example/live"})).unwrap();
    let d = a.studio.profile().stream.destination("destination-3").cloned().unwrap();
    assert_eq!((d.service.as_str(), d.server.as_str()), ("facebook", "rtmp://mine.example/live"));
    let e = run(&mut a, &ctx, "stream.destination_add", json!({"service": "unknown"})).unwrap_err();
    assert!(e.contains("`service` is empty or one of") && e.contains("twitch"), "{e}");
    let e = run(&mut a, &ctx, "stream.destination_add", json!({"service": 3})).unwrap_err();
    assert!(e.contains("`service` is a string"), "{e}");
    assert_eq!(ids(&a).len(), 3);
    let list = run(&mut a, &ctx, "stream.destinations", json!({})).unwrap();
    let services: Vec<&str> = list["destinations"].as_array().unwrap().iter().filter_map(|d| d["service"].as_str()).collect();
    assert_eq!(services, ["twitch", "youtube", "facebook"]);
}

#[test]
fn changing_the_service_replaces_a_preset_server_and_keeps_a_typed_one() {
    let mut a = app();
    let ctx = egui::Context::default();
    let (twitch, facebook) = (preset("twitch"), preset("facebook"));
    run(&mut a, &ctx, "stream.destination_add", json!({"service": "twitch", "key": "none"})).unwrap();
    let main = |a: &StudioApp| a.studio.profile().stream.destinations[0].clone();
    run(&mut a, &ctx, "stream.destination_set", json!({"id": "main", "service": "facebook"})).unwrap();
    assert_eq!((main(&a).service.as_str(), Some(main(&a).server.as_str())), ("facebook", facebook.server));
    // A service without a shared server clears the preset's and turns the destination off.
    run(&mut a, &ctx, "stream.destination_set", json!({"id": "main", "service": "youtube"})).unwrap();
    assert_eq!((main(&a).server.as_str(), main(&a).enabled), ("", false));
    // A server and `enabled` given with the service win.
    run(&mut a, &ctx, "stream.destination_set", json!({"id": "main", "service": "kick", "server": "rtmp://k.example/app", "enabled": true})).unwrap();
    assert_eq!((main(&a).service.as_str(), main(&a).server.as_str(), main(&a).enabled), ("kick", "rtmp://k.example/app", true));
    // A server the user typed is kept through every change of service.
    for id in ["twitch", "youtube", ""] {
        run(&mut a, &ctx, "stream.destination_set", json!({"id": "main", "service": id})).unwrap();
        assert_eq!((main(&a).server.as_str(), main(&a).enabled), ("rtmp://k.example/app", true), "{id}");
    }
    assert_eq!(main(&a).service, "");
    run(&mut a, &ctx, "stream.destination_set", json!({"id": "main", "server": ""})).unwrap();
    run(&mut a, &ctx, "stream.destination_set", json!({"id": "main", "service": "twitch"})).unwrap();
    assert_eq!(Some(main(&a).server.as_str()), twitch.server, "an empty server takes the preset's");
    let e = run(&mut a, &ctx, "stream.destination_set", json!({"id": "main", "service": "unknown"})).unwrap_err();
    assert!(e.contains("`service` is empty or one of"), "{e}");
    // A key going with a preset's server counts as a new server.
    let e = run(&mut a, &ctx, "stream.destination_set", json!({"id": "main", "service": "facebook", "key": "held"})).unwrap_err();
    assert!(e.contains("would send its session key to a new server"), "{e}");
    assert_eq!(Some(main(&a).server.as_str()), twitch.server, "a refused change changes nothing");
    // A service without a shared server, saved with the account's server, stays on.
    assert!(main(&a).enabled);
    let mut e = Edit::of(&main(&a));
    e.set_service("youtube");
    assert_eq!(e.server, "");
    e.server = "rtmp://y.example/live".into();
    a.act(&ctx, Act::run("stream.destination_set", e.params()));
    assert_eq!((main(&a).service.as_str(), main(&a).server.as_str(), main(&a).enabled), ("youtube", "rtmp://y.example/live", true));
}

#[test]
fn saving_the_details_of_a_service_destination_keeps_it_on() {
    let mut a = app();
    let ctx = egui::Context::default();
    run(&mut a, &ctx, "stream.destination_add", json!({"service": "youtube"})).unwrap();
    let d = a.studio.profile().stream.destinations[0].clone();
    assert!(d.enabled && d.server.is_empty());
    let mut e = Edit::of(&d);
    e.name = "Channel".into();
    a.act(&ctx, Act::run("stream.destination_set", e.params()));
    let d = a.studio.profile().stream.destinations[0].clone();
    assert_eq!(
        (d.name.as_str(), d.service.as_str(), d.server.as_str(), d.enabled),
        ("Channel", "youtube", "", true),
        "the same service changes nothing"
    );
    // A service this version does not know is kept as it is.
    let cmd = CommandRef::with_params("stream.destination_set", json!({"service": "future"}));
    assert_eq!(service_param(&cmd, Some("future")).ok(), Some(Some("future".to_string())));
    assert!(service_param(&cmd, Some("")).is_err());
}

#[test]
fn the_details_change_the_server_with_the_service_and_link_to_its_page() {
    let (twitch, kick) = (preset("twitch"), preset("kick"));
    let d = Destination { id: "main".into(), service: "twitch".into(), server: twitch.server.unwrap_or_default().into(), ..Destination::default() };
    let mut e = Edit::of(&d);
    e.set_service("kick");
    assert_eq!((e.service.as_str(), e.server.as_str()), ("kick", ""));
    e.server = "rtmp://typed.example/app".into();
    e.set_service("twitch");
    assert_eq!(e.server, "rtmp://typed.example/app", "a typed server is kept");
    // A row names the service, and the details of a service without a shared server say where to
    // find the account's server and key.
    let d = Destination { id: "main".into(), service: "kick".into(), ..Destination::default() };
    let shown = Shown::of(StreamSettings { destinations: vec![d.clone()], ..StreamSettings::default() });
    let w = Window::new(shown, StreamingPanel { editing: Some(Edit::of(&d)), ..StreamingPanel::default() });
    let texts = w.texts();
    let stream_to = craft_i18n::fmt(tl!("Stream to {service}"), &[("service", kick.name)]);
    let find = craft_i18n::fmt(tl!("{service} shows the server and key for your account."), &[("service", kick.name)]);
    for want in [kick.name, stream_to.as_str(), "Service", find.as_str(), "Where to find them", "Add Destination"] {
        assert!(texts.iter().any(|t| t == want), "{want} in {texts:?}");
    }
    assert!(w.acts.borrow().is_empty(), "drawing does nothing");
    // A service this version does not know stays the destination's choice.
    let choices = service_choices("future");
    assert_eq!(choices.len(), SERVICES.len() + 2);
    let future = Entry::new("future".to_string(), "future".to_string());
    assert!(choices.contains(&future), "{future:?} in {choices:?}");
    assert_eq!(service_choices("kick").len(), SERVICES.len() + 1);
    assert_eq!(service_choices("").len(), SERVICES.len() + 1);
}

#[test]
fn the_add_row_has_a_tile_per_service_in_order_then_a_custom_server() {
    let tiles = add_tiles();
    let services: Vec<&str> = tiles.iter().map(|t| t.service).collect();
    let mut want: Vec<&str> = SERVICES.iter().map(|s| s.id).collect();
    want.push("");
    assert_eq!(services, want);
    let w = Window::new(Shown::of(StreamSettings::default()), StreamingPanel::default());
    let texts = w.texts();
    let mut at = Vec::new();
    for t in &tiles {
        assert!(texts.contains(&t.label), "{} in {texts:?}", t.label);
        let Some(target) = w.f.by_label(&t.name) else { panic!("no tile named {}: {texts:?}", t.name) };
        assert!(!w.disabled(&t.name), "{} is on", t.name);
        at.push(target.rect.min);
    }
    // The tiles read in the order of the list: along a line, then onto the next.
    for pair in at.windows(2) {
        assert!(pair[0].y < pair[1].y || (pair[0].y == pair[1].y && pair[0].x < pair[1].x), "{at:?}");
    }
    let twitch = preset("twitch");
    assert_eq!(tiles[0].name, craft_i18n::fmt(tl!("Add a destination to stream to {service}"), &[("service", twitch.name)]));
    assert_eq!(tiles.last().map(|t| t.name.as_str()), Some("Add a destination for a custom server"));
    assert!(w.acts.borrow().is_empty(), "drawing does nothing");
}

#[test]
fn a_click_on_a_tile_adds_a_destination_for_its_service() {
    for t in add_tiles() {
        let mut w = Window::new(Shown::of(StreamSettings::default()), StreamingPanel::default());
        let Some(target) = w.f.by_label(&t.name) else { panic!("no tile named {}", t.name) };
        w.f.click(&target).frame(Vec::new());
        let acts = w.acts.borrow();
        let want = if t.service.is_empty() { json!({}) } else { json!({"service": t.service}) };
        assert_eq!(acts.len(), 1, "{}", t.name);
        assert!(matches!(&acts[0], Act::Run(c) if c.id == "stream.destination_add" && c.params == want), "{}", t.name);
    }
    // The command a tile runs adds a destination set up for its service.
    let mut a = app();
    let ctx = egui::Context::default();
    for t in add_tiles() {
        let mut params = t.params();
        params["key"] = json!("none");
        run(&mut a, &ctx, "stream.destination_add", params).unwrap();
    }
    let added: Vec<String> = a.studio.profile().stream.destinations.iter().map(|d| d.service.clone()).collect();
    let want: Vec<String> = add_tiles().iter().map(|t| t.service.to_string()).collect();
    assert_eq!(added, want);
}

#[test]
fn every_tile_is_off_when_the_profile_holds_its_most_destinations() {
    let full: Vec<Destination> = (0..MAX_DESTINATIONS).map(|i| Destination { id: format!("destination-{i}"), ..Destination::default() }).collect();
    let mut w = Window::new(Shown::of(StreamSettings { destinations: full, ..StreamSettings::default() }), StreamingPanel::default());
    for t in add_tiles() {
        assert!(w.disabled(&t.name), "{} is off", t.name);
        let Some(target) = w.f.by_label(&t.name) else { panic!("no tile named {}", t.name) };
        w.f.click(&target).frame(Vec::new());
    }
    assert!(w.acts.borrow().is_empty(), "a full profile adds nothing");
    // One fewer leaves every tile on.
    let one_fewer: Vec<Destination> =
        (1..MAX_DESTINATIONS).map(|i| Destination { id: format!("destination-{i}"), ..Destination::default() }).collect();
    let w = Window::new(Shown::of(StreamSettings { destinations: one_fewer, ..StreamSettings::default() }), StreamingPanel::default());
    for t in add_tiles() {
        assert!(!w.disabled(&t.name), "{} is on", t.name);
    }
}

#[test]
fn a_service_without_a_logo_it_can_show_has_its_badge_on_its_tile_row_and_details() {
    let count = |texts: &[String], letter: &str| texts.iter().filter(|t| *t == letter).count();
    // The add row: one service's logo fits a tile, two logos do not, and the other four services
    // have none, so six tiles show a badge; the badge of the service named "X" stands over its name.
    let w = Window::new(Shown::of(StreamSettings::default()), StreamingPanel::default());
    let texts = w.texts();
    for letter in ["Y", "F", "K", "L", "T"] {
        assert_eq!(count(&texts, letter), 1, "{letter} in {texts:?}");
    }
    assert_eq!(count(&texts, "X"), 2, "{texts:?}");
    assert_eq!(count(&texts, "C"), 0, "a custom server has the plain tile: {texts:?}");
    // A destination for the "kick" preset shows the badge on its row and, with its details open,
    // in their header, which links to the service's page about streaming.
    let kick = preset("kick");
    let d = Destination { id: "main".into(), service: "kick".into(), ..Destination::default() };
    let shown = |d: &Destination| Shown::of(StreamSettings { destinations: vec![d.clone()], ..StreamSettings::default() });
    let w = Window::new(shown(&d), StreamingPanel::default());
    assert_eq!(count(&w.texts(), "K"), 2, "the add tile and the row: {:?}", w.texts());
    let mut w = Window::new(shown(&d), StreamingPanel { editing: Some(Edit::of(&d)), ..StreamingPanel::default() });
    assert_eq!(count(&w.texts(), "K"), 3, "the add tile, the row and the details: {:?}", w.texts());
    let hint = craft_i18n::fmt(tl!("Where {service} shows your server and key"), &[("service", kick.name)]);
    let Some(link) = w.f.by_label(&hint) else { panic!("no link named {hint}: {:?}", w.texts()) };
    assert!(link.rect.width() >= HEADER_TILE && link.rect.height() >= HEADER_TILE, "{:?}", link.rect);
    w.f.click(&link).frame(Vec::new());
    assert!(matches!(w.acts.borrow().as_slice(), [Act::OpenUrl(url)] if url.as_str() == kick.source), "{:?}", w.acts.borrow().len());
    // A destination for a custom server has no tile on its row and no header in its details.
    let custom = Destination { id: "own".into(), server: "rtmp://own.example/app".into(), ..Destination::default() };
    let w = Window::new(shown(&custom), StreamingPanel { editing: Some(Edit::of(&custom)), ..StreamingPanel::default() });
    assert_eq!(count(&w.texts(), "K"), 1, "only the add tile: {:?}", w.texts());
}

/// A finished check of `host` with `verdict`, which ran by itself when `automatic`.
fn diagnosis(verdict: Verdict, automatic: bool) -> Diagnosis {
    Diagnosis {
        verdict,
        host: "ingest.example".into(),
        port: 1935,
        tls: false,
        service: None,
        other: None,
        component: None,
        status: None,
        reason: None,
        detail: String::new(),
        evidence: vec![
            Evidence { check: Check::DefaultRoute, target: String::new(), outcome: Outcome::Ok, detail: String::new() },
            Evidence {
                check: Check::Connect,
                target: "192.0.2.1:1935".into(),
                outcome: Outcome::Failed(Cause::TimedOut),
                detail: "timed out".into(),
            },
            Evidence { check: Check::Connect443, target: "192.0.2.1:443".into(), outcome: Outcome::Unfinished, detail: String::new() },
        ],
        at: UNIX_EPOCH + Duration::from_millis(1_700_000_000_123),
        automatic,
    }
}

#[test]
fn a_check_is_listed_and_shown_under_its_destination() {
    let d = diagnosis(Verdict::PortNotAnswering443Does, true);
    let v = listed_check(&CheckState::Done(Box::new(d.clone())));
    assert_eq!(
        (v["state"].clone(), v["automatic"].clone(), v["verdict"].clone()),
        (json!("done"), json!(true), json!("port_not_answering_443_does"))
    );
    assert_eq!(v["message"], json!("ingest.example answers on port 443 but not on port 1935. This network or the server may be blocking port 1935"));
    assert_eq!(v["template"], json!("{host} answers on port 443 but not on port {port}. This network or the server may be blocking port {port}"));
    assert_eq!(v["args"], json!({"host": "ingest.example", "port": "1935"}));
    assert_eq!(v["at_ms"], json!(1_700_000_000_123u64));
    assert_eq!(v["evidence"][1], json!({"check": "connect", "target": "192.0.2.1:1935", "outcome": "timed_out", "detail": "timed out"}));
    assert_eq!(v["evidence"][2]["outcome"], json!("unfinished"));
    assert_eq!(listed_check(&CheckState::Running { automatic: false }), json!({"state": "running", "automatic": false}));
    let lines: Vec<String> = d.evidence.iter().map(evidence_text).collect();
    assert_eq!(
        lines,
        [
            "Route to any address: works",
            "Connection to 192.0.2.1:1935: the server did not answer in time (timed out)",
            "Secure connection on port 443 to 192.0.2.1:443: not finished in time",
        ]
    );
    // The window shows the verdict, that it ran by itself, and the button that runs another.
    let dest = Destination { id: "main".into(), server: "rtmp://ingest.example/live".into(), ..Destination::default() };
    let stream = StreamSettings { destinations: vec![dest.clone()], ..StreamSettings::default() };
    let checks = vec![("main".to_string(), CheckState::Done(Box::new(d.clone())))];
    let w = Window::new(Shown { checks, ..Shown::of(stream.clone()) }, StreamingPanel::default());
    let texts = w.texts();
    for want in [d.english().as_str(), "Checked by itself after the destination failed", "What the check found", "Check Connection"] {
        assert!(texts.iter().any(|t| t == want), "{want} in {texts:?}");
    }
    assert!(!w.disabled("Check Connection"));
    assert!(w.acts.borrow().is_empty(), "drawing does nothing");
    // While a check runs, the window says so, and another cannot start.
    let checks = vec![("main".to_string(), CheckState::Running { automatic: false })];
    let w = Window::new(Shown { checks, ..Shown::of(stream) }, StreamingPanel::default());
    let texts = w.texts();
    assert!(texts.iter().any(|t| t == "Checking the connection…"), "{texts:?}");
    assert!(texts.iter().all(|t| *t != d.english()), "{texts:?}");
    assert!(w.disabled("Check Connection"));
    // A destination without a server cannot be checked.
    let empty = StreamSettings { destinations: vec![Destination { id: "main".into(), ..Destination::default() }], ..StreamSettings::default() };
    assert!(Window::new(Shown::of(empty), StreamingPanel::default()).disabled("Check Connection"));
}

#[test]
fn a_certificate_verdict_names_the_reason_in_the_interface_language() {
    let d = Diagnosis { reason: Some(Cause::CertificateExpired), tls: true, ..diagnosis(Verdict::CertificateNotAccepted, false) };
    assert_eq!(verdict_msg(&d).english(), d.english(), "the window's reason is the same English text");
    assert!(d.english().contains("(the server's certificate has expired)"), "{}", d.english());
    let texts: std::collections::HashSet<&str> =
        [Outcome::Ok, Outcome::Set, Outcome::Problem, Outcome::Unknown, Outcome::Unfinished].into_iter().map(outcome_text).collect();
    assert_eq!(texts.len(), 5, "every outcome has its own text");
}

#[test]
fn every_check_message_has_an_english_row() {
    let en = include_str!("../../i18n/locales/en/studiocraft.tsv");
    let rows: std::collections::HashSet<(&str, &str)> =
        en.lines().filter_map(|l| l.split('\t').collect::<Vec<_>>().get(..2).map(|c| (c[0], c[1]))).collect();
    let templates = studiocraft_studio::diagnose::templates();
    assert_eq!(templates.len(), 17);
    let missing: Vec<String> = templates.iter().filter(|t| !rows.contains(&("@msg", **t))).map(|t| format!("@msg\t{t}\t{t}")).collect();
    assert!(missing.is_empty(), "check messages with no @msg row:\n{}", missing.join("\n"));
}

#[test]
fn check_connection_runs_a_check_and_the_service_setting_is_changed() {
    let mut a = app();
    let ctx = egui::Context::default();
    // An address with nothing behind it on this computer: the check stays on this computer.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = closed.local_addr().unwrap();
    drop(closed);
    run(&mut a, &ctx, "stream.destination_add", json!({"server": format!("rtmp://{addr}/live"), "key": "none"})).unwrap();
    run(&mut a, &ctx, "stream.destination_add", json!({"key": "none"})).unwrap();
    assert!(run(&mut a, &ctx, "stream.diagnose", json!({"id": "nope"})).unwrap_err().contains("no stream destination `nope`"));
    assert!(run(&mut a, &ctx, "stream.diagnose", json!({"id": "destination-2"})).unwrap_err().contains("has no server"));
    assert!(run(&mut a, &ctx, "stream.diagnose", json!({})).is_err());
    assert_eq!(run(&mut a, &ctx, "stream.diagnose", json!({"id": "main"})).unwrap(), json!({"id": "main", "started": true}));
    let listed = run(&mut a, &ctx, "stream.destinations", json!({})).unwrap();
    let state = listed["destinations"][0]["diagnosis"]["state"].clone();
    assert!(state == json!("running") || state == json!("done"), "{listed}");
    assert!(listed["destinations"][1].get("diagnosis").is_none(), "{listed}");
    // Another server drops the check of the one before it, finished or not.
    run(&mut a, &ctx, "stream.destination_set", json!({"id": "main", "server": "rtmp://127.0.0.1:1/live"})).unwrap();
    let listed = run(&mut a, &ctx, "stream.destinations", json!({})).unwrap();
    assert!(listed["destinations"][0].get("diagnosis").is_none(), "{listed}");
    // Whether the check after a failure contacts the service's other hosts: off by default.
    assert_eq!(listed["check_service"], json!(false));
    run(&mut a, &ctx, "app.settings", json!({})).unwrap();
    let r = run(&mut a, &ctx, "stream.check_service_set", json!({"enabled": true})).unwrap();
    assert_eq!(r, json!({"changed": true, "check_service": true}));
    assert!(a.studio.profile().stream.check_service);
    assert_eq!(a.settings.as_ref().map(|w| w.draft.stream.check_service), Some(true), "an open Settings window follows");
    assert_eq!(run(&mut a, &ctx, "stream.check_service_set", json!({"enabled": true})).unwrap()["changed"], json!(false));
    for bad in [json!({}), json!({"enabled": "yes"}), json!({"enabled": 1})] {
        assert!(run(&mut a, &ctx, "stream.check_service_set", bad.clone()).is_err(), "{bad}");
        assert!(a.studio.profile().stream.check_service, "{bad} changed nothing");
    }
    assert_eq!(crate::commands::ui_params("stream.diagnose"), "id: string");
    assert!(crate::commands::ui_params("stream.check_service_set").starts_with("enabled: boolean"));
}

/// A destination `id` that is on when `enabled`.
fn turned(id: &str, enabled: bool) -> Destination {
    Destination { id: id.into(), server: format!("rtmp://{id}.example/live"), enabled, ..Destination::default() }
}

#[test]
fn go_live_to_n_counts_the_destinations_that_are_on_and_asks_for_the_check() {
    let stream = StreamSettings { destinations: vec![turned("a", true), turned("b", false), turned("c", true)], ..StreamSettings::default() };
    let mut w = Window::new(Shown::of(stream.clone()), StreamingPanel::default());
    assert!(!w.disabled("Go Live to 2"), "{:?}", w.texts());
    let Some(button) = w.f.by_label("Go Live to 2") else { panic!("no Go Live to 2: {:?}", w.texts()) };
    w.f.click(&button).frame(Vec::new());
    assert!(w.panel.borrow().go_live, "the click asks the window to run the check");
    assert!(w.acts.borrow().is_empty(), "the button runs no command from the drawing");
    let busy_streams = [
        (Shown { starting: true, ..Shown::of(stream.clone()) }, "The stream is starting"),
        (Shown { starting: true, running: true, ..Shown::of(stream.clone()) }, "The stream is starting"),
        (Shown { running: true, ..Shown::of(stream.clone()) }, "The stream is running"),
        (Shown { stopping: true, ..Shown::of(stream) }, "Stopping…"),
    ];
    for (busy, reason) in busy_streams {
        let mut w = Window::new(busy, StreamingPanel::default());
        assert!(w.disabled("Go Live to 2"));
        let button = w.f.by_label("Go Live to 2").unwrap();
        assert_eq!(w.f.tree().description_of(button.node), Some(reason));
        w.f.click(&button).frame(Vec::new());
        assert!(!w.panel.borrow().go_live);
    }
    let off = StreamSettings { destinations: vec![turned("a", false)], ..StreamSettings::default() };
    let mut w = Window::new(Shown::of(off), StreamingPanel::default());
    assert!(w.disabled("Go Live to 0"));
    let Some(button) = w.f.by_label("Go Live to 0") else { panic!("no Go Live to 0: {:?}", w.texts()) };
    w.f.click(&button).frame(Vec::new());
    assert!(!w.panel.borrow().go_live, "a button that is off asks for nothing");
    let empty = Window::new(Shown::of(StreamSettings::default()), StreamingPanel::default());
    assert!(empty.disabled("Go Live to 0"), "no destinations");
    // While the check runs, the button is off and the row says so.
    let on = StreamSettings { destinations: vec![turned("a", true)], ..StreamSettings::default() };
    let checking = StreamingPanel { checking: Some(Instant::now()), ..StreamingPanel::default() };
    let mut w = Window::new(Shown::of(on), checking);
    assert!(w.disabled("Go Live to 1"));
    assert!(w.texts().iter().any(|t| t == "Running the Go-live check…"), "{:?}", w.texts());
    let Some(button) = w.f.by_label("Go Live to 1") else { panic!("no Go Live to 1: {:?}", w.texts()) };
    w.f.click(&button).frame(Vec::new());
    assert!(!w.panel.borrow().go_live, "a running check is not started again");
}

/// An item of `golive.check` in `state`.
fn item(state: &str, template: &str, fix: Option<&str>) -> Value {
    json!({"id": "x", "state": state, "text": template, "template": template, "args": {"name": "Main"}, "fix": fix})
}

#[test]
fn the_go_live_check_is_read_without_taking_anything_unknown_as_a_pass() {
    let unknown = item("unknown", "Destination {name} has not connected yet", None);
    let pass = item("pass", "Every source is working", None);
    // Unknown items do not stop the stream and are listed as not confirmed.
    let c = GoLiveCheck::of(&json!({"ready": false, "problems": 0, "unknown": 1, "more_sources": 0, "items": [pass, unknown]}));
    assert!(c.ready(), "{c:?}");
    assert_eq!(c.unknown.len(), 1);
    assert!(c.problems.is_empty());
    assert_eq!(c.unknown[0].args, [("name".to_string(), "Main".to_string())]);
    assert_eq!(c.unknown[0].text(), craft_i18n::fmt("Destination {name} has not connected yet", &[("name", "Main")]));
    // A problem stops it, with the command that fixes it.
    let problem = item("problem", "Destination {name} has no server", Some("view.streaming"));
    let c = GoLiveCheck::of(&json!({"problems": 1, "items": [problem]}));
    assert!(!c.ready());
    assert_eq!(c.problems[0].fix.as_deref(), Some("view.streaming"));
    assert!(c.error.is_none());
    // A state the window does not know is a problem, never a pass.
    let c = GoLiveCheck::of(&json!({"problems": 1, "items": [item("maybe", "x", None)]}));
    assert!(!c.ready());
    assert_eq!(c.problems.len(), 1);
    let c = GoLiveCheck::of(&json!({"problems": 1, "items": [{"id": "x"}]}));
    assert!(!c.ready(), "an item without a state is a problem");
    // A result the window cannot read stops it too.
    for bad in [
        json!({}),
        json!({"problems": 0}),
        json!({"problems": 0, "items": "none"}),
        json!({"items": []}),
        json!({"problems": 1, "items": []}),
        json!({"problems": -1, "items": []}),
        json!({"problems": 0, "items": [item("problem", "x", None)]}),
    ] {
        let c = GoLiveCheck::of(&bad);
        assert!(!c.ready(), "{bad}");
        assert!(c.error.is_some(), "{bad}");
    }
    // A long list is cut, and the count still stops the stream.
    let many: Vec<Value> = (0..200).map(|_| item("problem", "x", None)).collect();
    let c = GoLiveCheck::of(&json!({"problems": 200, "items": many}));
    assert_eq!(c.problems.len(), MAX_CHECK_LINES);
    assert_eq!(c.more_problems, 200 - MAX_CHECK_LINES);
    assert!(!c.ready());
    assert!(c.error.is_none());
    let many: Vec<Value> = (0..70).map(|_| item("unknown", "x", None)).collect();
    let c = GoLiveCheck::of(&json!({"problems": 0, "items": many}));
    assert_eq!(c.unknown.len(), MAX_CHECK_LINES);
    assert_eq!(c.more_unknown, 70 - MAX_CHECK_LINES);
    assert!(c.ready());
}

#[test]
fn the_window_counts_the_items_it_does_not_list() {
    let many: Vec<Value> = (0..200).map(|_| item("problem", "x", None)).chain((0..70).map(|_| item("unknown", "y", None))).collect();
    let check = GoLiveCheck::of(&json!({"problems": 200, "items": many}));
    let stream = StreamSettings { destinations: vec![turned("a", true)], ..StreamSettings::default() };
    let w = Window::new(Shown::of(stream), StreamingPanel { golive: Some(check), ..StreamingPanel::default() });
    let texts = w.texts();
    let more = |n: usize| craft_i18n::fmt("And {n} more", &[("n", &n.to_string())]);
    assert!(texts.contains(&more(200 - MAX_CHECK_LINES)), "{texts:?}");
    assert!(texts.contains(&more(70 - MAX_CHECK_LINES)), "{texts:?}");
    assert!(!texts.iter().any(|t| t.contains("Sources not listed")), "{texts:?}");
}

#[test]
fn the_window_lists_each_problem_with_a_button_for_its_fix() {
    let line = |id: &str, template: &str, fix: Option<&str>, source: Option<u64>| CheckLine {
        id: id.into(),
        template: template.into(),
        args: vec![("name".into(), "Cam".into())],
        fix: fix.map(str::to_string),
        source,
    };
    let check = GoLiveCheck {
        problems: vec![
            line("destination:a", "Destination {name} has no server", Some("view.streaming"), None),
            line("encoder", "The stream cannot start: {error}", Some("app.settings"), None),
            line("source:7", "The source {name} is not working: {error}", Some("selection.properties"), Some(7)),
            line("captions", "Live captions are off, and a Live Captions source is in the scenes", Some("captions.toggle"), None),
        ],
        unknown: vec![line("destination:b", "Destination {name} has not connected yet", None, None)],
        more_sources: 3,
        ..GoLiveCheck::default()
    };
    let stream = StreamSettings { destinations: vec![turned("a", true)], ..StreamSettings::default() };
    let panel = || StreamingPanel { golive: Some(check.clone()), ..StreamingPanel::default() };
    let w = Window::new(Shown::of(stream.clone()), panel());
    let texts = w.texts();
    for want in ["The stream was not started. Fix these first:", "Not confirmed yet", "Open Settings", "Open Properties", "Turn On Live Captions"] {
        assert!(texts.iter().any(|t| t == want), "{want} in {texts:?}");
    }
    for l in check.problems.iter().chain(&check.unknown) {
        assert!(texts.contains(&l.text()), "{} in {texts:?}", l.text());
    }
    assert!(texts.iter().any(|t| t.contains("Sources not listed that are not working")), "{texts:?}");
    assert!(w.acts.borrow().is_empty(), "drawing does nothing");
    // Each button runs its fix. Turn On Live Captions starts captions, so a second click does not
    // stop them; Open Properties opens that source's properties.
    let mut w = Window::new(Shown::of(stream.clone()), panel());
    let Some(b) = w.f.by_label("Turn On Live Captions") else { panic!("no Turn On Live Captions") };
    w.f.click(&b);
    assert!(matches!(w.acts.borrow().as_slice(), [Act::Run(c)] if c.id == "captions.start"));
    let mut w = Window::new(Shown::of(stream.clone()), panel());
    let Some(b) = w.f.by_label("Open Properties") else { panic!("no Open Properties") };
    w.f.click(&b);
    assert!(matches!(w.acts.borrow().as_slice(), [Act::Properties(studiocraft_model::SourceId(7))]));
    // Open Settings opens the Stream tab for the encoder and the Output tab for the recording folder.
    let mut w = Window::new(Shown::of(stream.clone()), panel());
    let Some(b) = w.f.by_label("Open Settings") else { panic!("no Open Settings") };
    w.f.click(&b);
    assert!(w.acts.borrow().is_empty());
    assert_eq!(w.panel.borrow().open_settings, Some(Tab::Stream));
    let space = line("recording_space", "Only {free} is free for recordings in {folder}", Some("app.settings"), None);
    assert!(matches!(fix_act(&space), Some(FixAct::Settings(Tab::Output))));
    assert!(fix_act(&line("source:8", "x", Some("selection.properties"), None)).is_none(), "no source to open");
    assert!(fix_act(&line("x", "x", Some("view.streaming"), None)).is_none(), "this window");
    // A started stream and an error say so.
    let started = StreamingPanel { golive: Some(GoLiveCheck { started: true, ..GoLiveCheck::default() }), ..StreamingPanel::default() };
    assert!(Window::new(Shown::of(stream.clone()), started).texts().iter().any(|t| t == "The stream is starting"));
    let failed = GoLiveCheck { error: Some(Msg::plain("no encoder")), ..GoLiveCheck::default() };
    let w = Window::new(Shown::of(stream), StreamingPanel { golive: Some(failed), ..StreamingPanel::default() });
    let want = craft_i18n::fmt("The stream was not started: {error}", &[("error", "no encoder")]);
    assert!(w.texts().contains(&want), "{:?}", w.texts());
}

#[test]
fn go_live_runs_the_check_and_starts_nothing_while_it_finds_a_problem() {
    let mut a = app();
    let ctx = crate::test_context();
    let frame = |a: &mut StudioApp| {
        let raw = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0))), ..Default::default() };
        a.before_input(&ctx);
        let mut out = ctx.run_ui(raw, |ui| a.frame(ui));
        out.textures_delta.clear();
    };
    a.studio.set_golive_space_reader(std::sync::Arc::new(|_p: &std::path::Path| Ok(u64::MAX)));
    run(&mut a, &ctx, "view.streaming", json!({})).unwrap();
    frame(&mut a);
    // With no destination on, the check finds a problem and the stream is not started.
    if let Some(p) = &mut a.streaming {
        p.go_live = true;
    }
    frame(&mut a);
    assert!(!a.streaming.as_ref().is_some_and(|p| p.go_live), "the request is taken");
    finish_check(&mut a, &ctx);
    let Some(check) = a.streaming.as_ref().and_then(|p| p.golive.clone()) else { panic!("the window ran no check") };
    assert!(check.problems.iter().any(|p| p.template == "No stream destination is turned on"), "{check:?}");
    assert!(!check.started, "{check:?}");
    assert!(check.error.is_none(), "{check:?}");
    assert!(!a.stream_running());
    // A destination that has not connected is listed as not confirmed. Any problem the check
    // finds on this computer, such as a missing graphics device, keeps the stream from starting.
    // The server is a closed port on this computer, so a stream that starts contacts nothing else.
    run(&mut a, &ctx, "stream.destination_add", json!({"server": "rtmp://127.0.0.1:1/live/secret", "key": "none"})).unwrap();
    a.go_live(&ctx, Instant::now());
    finish_check(&mut a, &ctx);
    let Some(check) = a.streaming.as_ref().and_then(|p| p.golive.clone()) else { panic!("no check") };
    assert!(check.unknown.iter().any(|u| u.template == "Destination {name} has not connected yet"), "{check:?}");
    if !check.problems.is_empty() {
        assert!(!check.started, "{check:?}");
        assert!(!a.stream_running(), "{check:?}");
    }
    if a.stream_running() {
        run(&mut a, &ctx, "stream.stop", json!({})).unwrap();
    }
    // Every sentence the check gave has an English row for its translations.
    let en = include_str!("../../i18n/locales/en/studiocraft.tsv");
    for l in check.problems.iter().chain(&check.unknown) {
        assert!(en.contains(&format!("@msg\t{}\t", l.template)), "no @msg row for {}", l.template);
    }
    // A problem's Open Settings opens Settings at the tab it asked for.
    assert!(a.settings.is_none());
    if let Some(p) = &mut a.streaming {
        p.open_settings = Some(Tab::Output);
    }
    frame(&mut a);
    assert_eq!(a.settings.as_ref().map(|w| w.tab), Some(Tab::Output), "Settings opened at the Output tab");
    assert!(a.streaming.as_ref().is_some_and(|p| p.open_settings.is_none()), "the request is taken");
    // An open Settings window switches to the tab asked for.
    if let Some(p) = &mut a.streaming {
        p.open_settings = Some(Tab::Stream);
    }
    frame(&mut a);
    assert_eq!(a.settings.as_ref().map(|w| w.tab), Some(Tab::Stream));
    // A list of problems stays while the stream is not running, and "The stream is starting" goes
    // once the stream is not starting.
    assert!(!a.stream_running());
    assert!(a.streaming.as_ref().is_some_and(|p| p.golive.is_some()), "the problems stay");
    if let Some(p) = &mut a.streaming {
        p.golive = Some(GoLiveCheck { started: true, ..GoLiveCheck::default() });
    }
    frame(&mut a);
    assert!(a.streaming.as_ref().is_some_and(|p| p.golive.is_none()), "a stream that is not starting is not reported as starting");
    if let Some(p) = &mut a.streaming {
        p.golive = Some(GoLiveCheck::default());
    }
    // Another profile drops what the check found.
    if let Some(p) = &mut a.streaming {
        p.profile = "another".into();
    }
    a.sync_streaming_profile();
    assert!(a.streaming.as_ref().is_some_and(|p| p.golive.is_none()));
}

/// Look at the running Go-live check until it ends, each time at the moment it started, so the
/// check waits for the free space however long the test takes.
fn finish_check(a: &mut StudioApp, ctx: &egui::Context) {
    while let Some(since) = a.streaming.as_ref().and_then(|p| p.checking) {
        std::thread::yield_now();
        a.poll_go_live(ctx, since);
    }
}

fn checking(a: &StudioApp) -> Option<Instant> {
    a.streaming.as_ref().and_then(|p| p.checking)
}

#[test]
fn go_live_does_not_wait_for_the_free_space_and_drops_a_check_the_window_no_longer_shows() {
    let mut a = app();
    let ctx = crate::test_context();
    // The free space answers only when the test lets it.
    let (go, gate) = std::sync::mpsc::channel::<()>();
    let gate = std::sync::Mutex::new(gate);
    a.studio.set_golive_space_reader(std::sync::Arc::new(move |_p: &std::path::Path| {
        let _ = gate.lock().unwrap().recv();
        Ok(u64::MAX)
    }));
    run(&mut a, &ctx, "view.streaming", json!({})).unwrap();
    let t = Instant::now();
    a.go_live(&ctx, t);
    assert_eq!(checking(&a), Some(t), "the click returns while the free space is read");
    assert!(a.streaming.as_ref().is_some_and(|p| p.golive.is_none()));
    for _ in 0..100 {
        a.poll_go_live(&ctx, t);
        assert_eq!(checking(&a), Some(t), "nothing waits for the free space");
    }
    // Once `golive.check`'s wait has passed, the check ends with the free space not confirmed.
    a.poll_go_live(&ctx, t + studiocraft_studio::GOLIVE_SPACE_WAIT);
    assert_eq!(checking(&a), None);
    let Some(check) = a.streaming.as_ref().and_then(|p| p.golive.clone()) else { panic!("no check") };
    assert!(check.unknown.iter().any(|u| u.id == "recording_space"), "{check:?}");
    assert!(check.problems.iter().any(|p| p.template == "No stream destination is turned on"), "{check:?}");
    assert!(!check.started && !a.stream_running(), "{check:?}");
    // A check whose profile changed, or whose window closed, is dropped.
    a.go_live(&ctx, t);
    if let Some(p) = &mut a.streaming {
        p.profile = "another".into();
    }
    a.sync_streaming_profile();
    assert_eq!(checking(&a), None);
    a.poll_go_live(&ctx, t);
    assert!(a.streaming.as_ref().is_some_and(|p| p.golive.is_none()), "the dropped check gives no result");
    a.go_live(&ctx, t);
    run(&mut a, &ctx, "view.streaming", json!({})).unwrap();
    assert!(a.streaming.is_none());
    a.poll_go_live(&ctx, t);
    run(&mut a, &ctx, "view.streaming", json!({})).unwrap();
    assert_eq!(checking(&a), None, "a new window has no check running");
    // The free space answers, and the next check reads it.
    go.send(()).unwrap();
    drop(go);
    a.go_live(&ctx, t);
    finish_check(&mut a, &ctx);
    let Some(check) = a.streaming.as_ref().and_then(|p| p.golive.clone()) else { panic!("no check") };
    assert!(!check.unknown.iter().chain(&check.problems).any(|l| l.id == "recording_space"), "{check:?}");
}

#[test]
fn a_profile_switch_drops_a_running_go_live_check_even_when_the_profile_comes_back() {
    let mut a = app();
    let ctx = crate::test_context();
    // The free space answers only when the test lets it, so the check stays running.
    let (go, gate) = std::sync::mpsc::channel::<()>();
    let gate = std::sync::Mutex::new(gate);
    a.studio.set_golive_space_reader(std::sync::Arc::new(move |_p: &std::path::Path| {
        let _ = gate.lock().unwrap().recv();
        Ok(u64::MAX)
    }));
    let first = a.studio.profile().name.clone();
    a.named(crate::Named::DuplicateProfile, "Other").unwrap();
    run(&mut a, &ctx, "profile.switch", json!({"name": first})).unwrap();
    run(&mut a, &ctx, "view.streaming", json!({})).unwrap();
    let t = Instant::now();
    a.go_live(&ctx, t);
    assert_eq!(checking(&a), Some(t));
    // A switch to another profile and back, before the window's next frame.
    run(&mut a, &ctx, "profile.switch", json!({"name": "Other"})).unwrap();
    run(&mut a, &ctx, "profile.switch", json!({"name": first})).unwrap();
    assert_eq!(checking(&a), None, "the switch dropped the check");
    a.poll_go_live(&ctx, t + studiocraft_studio::GOLIVE_SPACE_WAIT);
    assert!(a.streaming.as_ref().is_some_and(|p| p.golive.is_none()), "the dropped check gives no result");
    // A new or duplicated profile is a switch too.
    a.go_live(&ctx, t);
    a.named(crate::Named::NewProfile, "Third").unwrap();
    assert_eq!(checking(&a), None, "a new profile dropped the check");
    a.go_live(&ctx, t);
    a.named(crate::Named::DuplicateProfile, "Fourth").unwrap();
    assert_eq!(checking(&a), None, "a duplicated profile dropped the check");
    // Renaming the profile keeps the check.
    a.go_live(&ctx, t);
    a.named(crate::Named::RenameProfile, "Renamed").unwrap();
    assert_eq!(checking(&a), Some(t), "a rename is not a switch");
    go.send(()).unwrap();
    drop(go);
}
