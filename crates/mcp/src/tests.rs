use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use serde_json::{Value, json};
use studiocraft_engine::links;
use studiocraft_studio::StudioError;

use crate::headless::{STREAMING_REFUSED, VIRTUAL_CAMERA_REFUSED, starts_virtual_camera};
use crate::{Backend, Headless, MAX_BATCH_STEPS, McpError, Remote, Roots, Server, ServerOptions};

const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

const TOOLS: [&str; 36] = [
    "command_list",
    "command_run",
    "command_batch",
    "doc_inspect",
    "render_preview",
    "undo",
    "redo",
    "scene_add",
    "scene_select",
    "source_add",
    "item_transform",
    "source_audio",
    "transition_set",
    "studio_transition",
    "collection_open",
    "collection_save",
    "app_links",
    "source_schema",
    "app_audio",
    "app_audio_route",
    "record_start",
    "record_stop",
    "record_marker",
    "stream_start",
    "stream_stop",
    "pause_start",
    "pause_stop",
    "replay_start",
    "replay_stop",
    "replay_save",
    "audio_loudness",
    "audio_tracks_status",
    "audio_tracks_repair",
    "audio_tracks_open_last",
    "audio_tracks_marker",
    "output_status",
];

const UI_TOOLS: [&str; 10] =
    ["ui_inspect", "ui_screenshot", "ui_click", "ui_drag", "ui_key", "ui_type", "ui_menu_list", "ui_menu_invoke", "ui_dialog", "app_quit"];

fn server() -> Server {
    Server::new(Box::new(Headless::with_gpu(None).unwrap())).unwrap()
}

fn ask(s: &mut Server, msg: Value) -> Value {
    serde_json::from_str(&s.handle_line(msg.to_string().as_bytes()).unwrap()).unwrap()
}

/// A `tools/call` reply.
fn call(s: &mut Server, name: &str, args: Value) -> Value {
    ask(s, json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}}))
}

/// A successful tool result's text, as JSON.
fn ok_json(reply: &Value) -> Value {
    let r = &reply["result"];
    assert_eq!(r["isError"], false, "{reply}");
    serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap()
}

/// A failed tool result's text.
fn error_text(reply: &Value) -> String {
    let r = &reply["result"];
    assert_eq!(r["isError"], true, "{reply}");
    r["content"][0]["text"].as_str().unwrap().to_owned()
}

fn scene_names(s: &mut Server) -> Vec<String> {
    let doc = ok_json(&call(s, "doc_inspect", json!({})));
    doc["collection"]["scenes"].as_array().unwrap().iter().map(|sc| sc["name"].as_str().unwrap().to_owned()).collect()
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("studiocraft-mcp-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn initialize_names_the_server_the_backend_and_the_community() {
    let mut s = server();
    let init = ask(
        &mut s,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": craft_mcp::PROTOCOL_VERSION, "capabilities": {}, "clientInfo": {"name": "test", "version": "1"},
        }}),
    );
    let r = &init["result"];
    assert_eq!(r["serverInfo"]["name"], "studiocraft");
    assert_eq!(r["protocolVersion"], craft_mcp::PROTOCOL_VERSION);
    assert!(r["capabilities"]["tools"].is_object() && r["capabilities"]["resources"].is_object(), "{r}");
    assert!(r["capabilities"]["prompts"].is_object() && r["capabilities"]["completions"].is_object(), "{r}");
    let text = r["instructions"].as_str().unwrap();
    assert!(text.contains("Backend: headless"), "{text}");
    assert!(text.contains("studiocraft://plugin/{kind}") && text.contains("completion/complete"), "{text}");
    assert!(text.contains(links::DISCORD) && text.contains(links::GITHUB), "{text}");
    assert!(!text.contains('\u{2014}'), "no em dash");
}

#[test]
fn every_tool_is_listed_once_with_a_title_and_annotations() {
    let mut s = server();
    let list = ask(&mut s, json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
    let tools = list["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    let unique: BTreeSet<&str> = names.iter().copied().collect();
    assert_eq!(unique.len(), names.len(), "{names:?}");
    assert_eq!(unique, TOOLS.iter().copied().collect::<BTreeSet<_>>());
    for t in tools {
        assert!(t["title"].is_string(), "{} has no title", t["name"]);
        assert!(t["description"].is_string());
        assert_eq!(t["inputSchema"]["type"], "object");
        for h in ["readOnlyHint", "destructiveHint", "idempotentHint", "openWorldHint"] {
            assert!(t["annotations"][h].is_boolean(), "{} lacks {h}", t["name"]);
        }
    }
    let ro = |n: &str| tools.iter().find(|t| t["name"] == n).map(|t| t["annotations"]["readOnlyHint"].clone());
    assert_eq!((ro("command_list"), ro("command_run"), ro("render_preview")), (Some(json!(true)), Some(json!(false)), Some(json!(true))));
}

#[test]
fn command_run_adds_a_scene_that_doc_inspect_shows() {
    let mut s = server();
    let r = ok_json(&call(&mut s, "command_run", json!({"id": "scene.add", "params": {"name": "Intro"}})));
    assert!(r["scene"].is_u64(), "{r}");
    assert!(scene_names(&mut s).contains(&"Intro".to_owned()));
    // The convenience tool runs the same command.
    ok_json(&call(&mut s, "scene_add", json!({"name": "Outro"})));
    assert!(scene_names(&mut s).contains(&"Outro".to_owned()));
    ok_json(&call(&mut s, "scene_select", json!({"scene": "Intro"})));
    let doc = ok_json(&call(&mut s, "doc_inspect", json!({"detail": "full"})));
    assert_eq!(doc["program_scene"], r["scene"]);
}

#[test]
fn command_list_filters_and_keeps_enabled_commands() {
    let mut s = server();
    let all = ok_json(&call(&mut s, "command_list", json!({"filter": "scene."})));
    assert!(all.as_array().unwrap().iter().all(|c| c["id"].as_str().unwrap().contains("scene")), "{all}");
    let undo = |s: &mut Server| {
        let list = ok_json(&call(s, "command_list", json!({"filter": "edit.undo", "enabled_only": true})));
        list.as_array().unwrap().len()
    };
    assert_eq!(undo(&mut s), 0, "nothing to undo yet");
    ok_json(&call(&mut s, "scene_add", json!({})));
    assert_eq!(undo(&mut s), 1);
}

#[test]
fn command_list_marks_a_transition_that_changes_nothing_as_disabled() {
    let mut s = server();
    let program = ok_json(&call(&mut s, "doc_inspect", json!({})))["collection"]["program_scene"].clone();
    let other = ok_json(&call(&mut s, "scene_add", json!({})))["scene"].clone();
    let select = |s: &mut Server, scene: &Value| ok_json(&call(s, "command_run", json!({"id": "scene.select", "params": {"scene": scene}})));
    let enabled = |s: &mut Server| ok_json(&call(s, "command_list", json!({"filter": "studio.transition"})))[0]["enabled"].clone();
    select(&mut s, &program);
    assert_eq!(enabled(&mut s), json!(false), "studio mode is off");
    ok_json(&call(&mut s, "command_run", json!({"id": "studio.toggle"})));
    assert_eq!(enabled(&mut s), json!(false), "the preview and the program show the same scene");
    select(&mut s, &other);
    assert_eq!(enabled(&mut s), json!(true));
    ok_json(&call(&mut s, "studio_transition", json!({"kind": "cut"})));
    assert_eq!(enabled(&mut s), json!(false), "the program shows the preview's scene");
}

#[test]
fn command_list_marks_starts_the_server_refuses_as_disabled() {
    let enabled = |s: &mut Server| -> BTreeSet<String> {
        let list = ok_json(&call(s, "command_list", json!({"enabled_only": true})));
        list.as_array().unwrap().iter().map(|c| c["id"].as_str().unwrap().to_owned()).collect()
    };
    let gated = ["stream.start", "stream.toggle", "vcam.start", "vcam.toggle"];
    let mut s = server();
    let on = enabled(&mut s);
    for id in gated {
        assert!(!on.contains(id), "{id}");
    }
    assert!(on.contains("stream.stop") && on.contains("vcam.stop"), "{on:?}");
    let mut s = headless_with(ServerOptions { allow_streaming: true, allow_virtual_camera: true, roots: None });
    let on = enabled(&mut s);
    for id in gated {
        assert!(on.contains(id), "{id}");
    }
}

#[test]
fn command_batch_stops_at_the_first_bad_step_and_reports_each_step() {
    let mut s = server();
    let reply = call(
        &mut s,
        "command_batch",
        json!({"steps": [
            {"id": "scene.add", "params": {"name": "A"}},
            {"id": "scene.fly"},
            {"id": "scene.add", "params": {"name": "B"}},
        ]}),
    );
    let report: Value = serde_json::from_str(&error_text(&reply)).unwrap();
    assert_eq!((report["completed"].as_u64(), report["failed"].as_u64(), report["skipped"].as_u64()), (Some(1), Some(1), Some(1)), "{report}");
    let steps = report["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 2);
    assert_eq!((steps[0]["ok"].as_bool(), steps[1]["ok"].as_bool()), (Some(true), Some(false)));
    assert!(steps[1]["error"].as_str().unwrap().contains("scene.fly"), "{report}");
    let names = scene_names(&mut s);
    assert!(names.contains(&"A".to_owned()) && !names.contains(&"B".to_owned()), "{names:?}");
    // Without stop_on_error every step runs.
    let reply =
        call(&mut s, "command_batch", json!({"stop_on_error": false, "steps": [{"id": "scene.fly"}, {"id": "scene.add", "params": {"name": "B"}}]}));
    let report: Value = serde_json::from_str(&error_text(&reply)).unwrap();
    assert_eq!((report["completed"].as_u64(), report["failed"].as_u64()), (Some(1), Some(1)));
    assert!(scene_names(&mut s).contains(&"B".to_owned()));
}

#[test]
fn a_batch_over_the_cap_runs_nothing() {
    let mut s = server();
    let before = scene_names(&mut s).len();
    let steps: Vec<Value> = (0..=MAX_BATCH_STEPS).map(|i| json!({"id": "scene.add", "params": {"name": format!("S{i}")}})).collect();
    let text = error_text(&call(&mut s, "command_batch", json!({"steps": steps})));
    assert!(text.contains("1001") && text.contains("1000"), "{text}");
    assert_eq!(scene_names(&mut s).len(), before);
    // A malformed step also stops the batch before anything runs.
    error_text(&call(&mut s, "command_batch", json!({"steps": [{"id": "scene.add"}, {"command": "scene.add"}]})));
    assert_eq!(scene_names(&mut s).len(), before);
}

#[test]
fn undo_takes_back_scene_add_and_redo_makes_it_again() {
    let mut s = server();
    ok_json(&call(&mut s, "scene_add", json!({"name": "Temporary"})));
    assert!(scene_names(&mut s).contains(&"Temporary".to_owned()));
    ok_json(&call(&mut s, "undo", json!({})));
    assert!(!scene_names(&mut s).contains(&"Temporary".to_owned()));
    ok_json(&call(&mut s, "redo", json!({})));
    assert!(scene_names(&mut s).contains(&"Temporary".to_owned()));
}

#[test]
fn source_add_with_an_unknown_kind_is_a_tool_error() {
    let mut s = server();
    let text = error_text(&call(&mut s, "source_add", json!({"kind": "hologram"})));
    assert!(text.contains("hologram"), "{text}");
    error_text(&call(&mut s, "source_add", json!({"kind": 5})));
    let added = ok_json(&call(
        &mut s,
        "source_add",
        json!({"kind": "color", "name": "Backdrop", "settings": {"color": "#202830ff", "width": 640, "height": 360}}),
    ));
    assert!(added.is_object(), "{added}");
    ok_json(&call(&mut s, "item_transform", json!({"item": "Backdrop", "transform": {"rotation": 15.0}})));
    let doc = ok_json(&call(&mut s, "doc_inspect", json!({})));
    let items = doc["collection"]["scenes"][0]["items"].as_array().unwrap();
    assert!(items.iter().any(|i| i["transform"]["rotation"] == json!(15.0)), "{doc}");
    ok_json(&call(&mut s, "item_transform", json!({"item": "Backdrop", "transform": {"flip_horizontal": true}})));
    let doc = ok_json(&call(&mut s, "doc_inspect", json!({})));
    let items = doc["collection"]["scenes"][0]["items"].as_array().unwrap();
    assert!(items.iter().any(|i| i["transform"]["flip_horizontal"] == json!(true) && i["transform"]["flip_vertical"] == json!(false)), "{doc}");
    error_text(&call(&mut s, "item_transform", json!({"item": "Backdrop", "transform": {"flip_vertical": 1}})));
    ok_json(&call(&mut s, "item_transform", json!({"item": "Backdrop", "transform": {}, "fit": "fill"})));
    let doc = ok_json(&call(&mut s, "doc_inspect", json!({})));
    assert!(doc["collection"]["scenes"][0]["items"].as_array().unwrap().iter().any(|i| i["fit"] == json!("fill")), "{doc}");
    error_text(&call(&mut s, "item_transform", json!({"item": "Backdrop", "transform": {}, "fit": "cover"})));
}

#[test]
fn source_schema_lists_a_camera_sources_fields() {
    let mut s = server();
    let r = ok_json(&call(&mut s, "source_schema", json!({"kind": "camera", "settings": {"device": "Desk\u{1f}1"}})));
    let fields = r["schema"]["fields"].as_array().unwrap();
    let keys: Vec<&str> = fields.iter().filter_map(|f| f["key"].as_str()).collect();
    assert_eq!(keys, ["device", "format"], "{r}");
    assert_eq!(fields[1]["kind"]["options"][0]["value"], "", "the default format comes first");
    assert!(error_text(&call(&mut s, "source_schema", json!({"kind": "hologram"}))).contains("hologram"));
    error_text(&call(&mut s, "source_schema", json!({})));
}

#[test]
fn app_audio_reports_the_systems_support_and_lists() {
    let mut s = server();
    let status = ok_json(&call(&mut s, "app_audio", json!({"action": "status"})));
    let supported = status["support"]["supported"].as_bool().unwrap();
    assert_eq!(status["max_captures"], 32, "{status}");
    let list = ok_json(&call(&mut s, "app_audio", json!({"action": "list"})));
    assert_eq!(list["supported"], supported);
    assert!(list["apps"].is_array(), "{list}");
    if !supported {
        assert!(list["error"].as_str().is_some_and(|e| !e.is_empty()), "an unsupported system says why: {list}");
    }
    assert!(error_text(&call(&mut s, "app_audio", json!({"action": "capture"}))).contains("capture"));
    error_text(&call(&mut s, "app_audio", json!({})));
    let lanes = ok_json(&call(&mut s, "app_audio", json!({"action": "lanes"})));
    assert_eq!(lanes["supported"], supported);
    let mics: Vec<&Value> = lanes["lanes"].as_array().unwrap().iter().filter(|l| l["kind"] == "microphone").collect();
    assert_eq!(mics.len(), 1, "the new collection's microphone: {lanes}");
    assert_eq!(mics[0]["routed"], true, "a global audio source is heard: {lanes}");
}

#[test]
fn app_audio_route_checks_its_arguments_and_the_application() {
    let mut s = server();
    let before = ok_json(&call(&mut s, "doc_inspect", json!({})));
    error_text(&call(&mut s, "app_audio_route", json!({"routed": true})));
    error_text(&call(&mut s, "app_audio_route", json!({"app": "player.exe"})));
    error_text(&call(&mut s, "app_audio_route", json!({"app": "player.exe", "routed": "yes"})));
    error_text(&call(&mut s, "app_audio_route", json!({"app": "", "routed": true})));
    error_text(&call(&mut s, "app_audio_route", json!({"app": "apps/player.exe", "routed": true})));
    // An application that is not running with audio and has no source is refused either way, and
    // nothing changes.
    let unknown = format!("zz-not-running-{}.exe|c:\\none\\zz.exe", std::process::id());
    for routed in [true, false] {
        error_text(&call(&mut s, "app_audio_route", json!({"app": unknown, "routed": routed})));
    }
    assert_eq!(ok_json(&call(&mut s, "doc_inspect", json!({})))["collection"], before["collection"]);
}

#[test]
fn source_audio_sets_the_sync_offset() {
    let mut s = server();
    let set = ok_json(&call(&mut s, "source_audio", json!({"source": "Microphone", "sync_offset_ms": 180})));
    assert_eq!(set["audio"]["sync_offset_ms"], 180, "{set}");
    assert_eq!(set["name"], "Microphone");
    let id = set["source"].clone();
    let read = ok_json(&call(&mut s, "source_audio", json!({"source": id})));
    assert_eq!(read["audio"]["sync_offset_ms"], 180, "without a value it only reads: {read}");
    for ms in [json!(5001), json!(-1), json!(2.5), json!("late")] {
        error_text(&call(&mut s, "source_audio", json!({"source": "Microphone", "sync_offset_ms": ms})));
    }
    let read = ok_json(&call(&mut s, "source_audio", json!({"source": "Microphone"})));
    assert_eq!(read["audio"]["sync_offset_ms"], 180, "a refused value changes nothing");
    error_text(&call(&mut s, "source_audio", json!({"source": "ghost", "sync_offset_ms": 10})));
    error_text(&call(&mut s, "source_audio", json!({"source": "ghost"})));
    error_text(&call(&mut s, "source_audio", json!({"source": true})));
}

#[test]
fn source_audio_reports_how_long_the_source_s_filters_delay_it() {
    let mut s = server();
    let latency = |s: &mut Server| {
        let read = ok_json(&call(s, "source_audio", json!({"source": "Microphone"})));
        (read["filter_latency_frames"].clone(), read["filter_latency_ms"].clone())
    };
    assert_eq!(latency(&mut s), (json!(0), json!(0)), "no filters");
    let add = |s: &mut Server, kind: &str| {
        let out = ok_json(&call(s, "command_run", json!({"id": "filter.add", "params": {"source": "Microphone", "kind": kind}})));
        out["filter"].as_u64().unwrap_or_else(|| panic!("{out}"))
    };
    add(&mut s, "compressor");
    assert_eq!(latency(&mut s), (json!(0), json!(0)), "a compressor does not delay the audio");
    let limiter = add(&mut s, "limiter");
    assert_eq!(latency(&mut s), (json!(248), json!(5.2)));
    add(&mut s, "limiter");
    assert_eq!(latency(&mut s), (json!(496), json!(10.3)), "two limiters");
    ok_json(&call(&mut s, "command_run", json!({"id": "filter.remove", "params": {"source": "Microphone", "filter": limiter}})));
    assert_eq!(latency(&mut s), (json!(248), json!(5.2)));
    // Another audio source is not delayed by the microphone's filters.
    let other = ok_json(&call(&mut s, "source_audio", json!({"source": "Desktop audio"})));
    assert_eq!(other["filter_latency_frames"], json!(0), "{other}");
}

/// A sink with no devices, so the tests play nothing.
struct NoDevices;

impl studiocraft_studio::AudioSink for NoDevices {
    fn play(
        &self,
        _: &str,
        _: studiocraft_studio::Fill,
        _: studiocraft_studio::OnError,
    ) -> Result<Box<dyn studiocraft_studio::Playing>, studiocraft_studio::PlatformError> {
        Err(studiocraft_studio::PlatformError::Unsupported)
    }
}

#[test]
fn source_audio_sets_the_monitoring_mode() {
    let mut h = Headless::with_gpu(None).unwrap();
    h.studio_mut().set_audio_sink(Arc::new(NoDevices));
    let mut s = Server::new(Box::new(h)).unwrap();
    let set = ok_json(&call(&mut s, "source_audio", json!({"source": "Microphone", "monitor": "monitor_only"})));
    assert_eq!(set["audio"]["monitor"], "monitor_only", "{set}");
    let both = ok_json(&call(&mut s, "source_audio", json!({"source": "Microphone", "monitor": "monitor_and_output", "sync_offset_ms": 40})));
    assert_eq!((both["audio"]["monitor"].clone(), both["audio"]["sync_offset_ms"].clone()), (json!("monitor_and_output"), json!(40)), "{both}");
    for mode in [json!("loud"), json!(1), json!(true)] {
        error_text(&call(&mut s, "source_audio", json!({"source": "Microphone", "monitor": mode, "sync_offset_ms": 99})));
    }
    let read = ok_json(&call(&mut s, "source_audio", json!({"source": "Microphone"})));
    assert_eq!(
        (read["audio"]["monitor"].clone(), read["audio"]["sync_offset_ms"].clone()),
        (json!("monitor_and_output"), json!(40)),
        "a refused value changes nothing"
    );
    error_text(&call(&mut s, "source_audio", json!({"source": "ghost", "monitor": "off"})));
}

#[test]
fn source_audio_sets_whether_the_source_records_its_own_track() {
    let mut h = Headless::with_gpu(None).unwrap();
    h.studio_mut().set_audio_sink(Arc::new(NoDevices));
    let mut s = Server::new(Box::new(h)).unwrap();
    let read = ok_json(&call(&mut s, "source_audio", json!({"source": "Microphone"})));
    assert_eq!(read["audio"]["record_track"], Value::Null, "{read}");
    let set = ok_json(&call(&mut s, "source_audio", json!({"source": "Microphone", "record_track": false})));
    assert_eq!(set["audio"]["record_track"], false, "{set}");
    for bad in [json!("yes"), json!(1), Value::Null] {
        error_text(&call(&mut s, "source_audio", json!({"source": "Microphone", "record_track": bad, "sync_offset_ms": 99})));
    }
    let read = ok_json(&call(&mut s, "source_audio", json!({"source": "Microphone"})));
    assert_eq!(
        (read["audio"]["record_track"].clone(), read["audio"]["sync_offset_ms"].clone()),
        (json!(false), json!(0)),
        "a refused value changes nothing"
    );
    let loudness = ok_json(&call(&mut s, "audio_loudness", json!({})));
    assert_eq!(loudness["target"], json!({"low_lufs": -18.0, "high_lufs": -14.0}), "{loudness}");
    assert!(loudness["generation"].is_u64() && loudness.get("integrated_lufs").is_some(), "{loudness}");
    let extra = call(&mut s, "audio_loudness", json!({"reset": true}));
    assert_eq!(extra["error"]["code"], json!(-32602), "an unknown argument is invalid params: {extra}");
    let status = ok_json(&call(&mut s, "audio_tracks_status", json!({})));
    assert_eq!((status["enabled"].clone(), status["active"].clone()), (json!(false), json!(false)), "{status}");
    error_text(&call(&mut s, "audio_tracks_repair", json!({})));
    let none = error_text(&call(&mut s, "audio_tracks_open_last", json!({})));
    assert!(none.contains("no take of audio tracks has ended"), "{none}");
    let idle = error_text(&call(&mut s, "audio_tracks_marker", json!({"name": "Goal"})));
    assert!(idle.contains("no take of audio tracks is running"), "{idle}");
    let bad = error_text(&call(&mut s, "audio_tracks_marker", json!({"name": ""})));
    assert!(bad.contains("a marker's name is 1 to 256 characters"), "{bad}");
    let null = error_text(&call(&mut s, "audio_tracks_marker", json!({"name": null})));
    assert!(null.contains("audio_tracks.marker"), "a null name is refused, not numbered: {null}");
}

#[test]
fn audio_tracks_writes_are_held_to_the_write_roots() {
    let dir = root_folders("tracks-roots");
    let roots = Roots::new(&[dir.join("in")], &[dir.join("out")]).unwrap();
    let mut h = Headless::with_options(None, ServerOptions { allow_streaming: true, roots: Some(roots), ..Default::default() }).unwrap();
    let mut profile = h.studio().profile().clone();
    profile.output.folder = text_of(&dir.join("outside"));
    profile.audio_tracks.enabled = true;
    profile.audio_tracks.when = studiocraft_model::AudioTracksWhen::Either;
    h.studio_mut().set_profile(profile).unwrap();
    let mut s = Server::new(Box::new(h)).unwrap();
    let outside = text_of(&dir.join("in"));
    for (tool, args) in [
        ("audio_tracks_repair", json!({"folder": outside})),
        ("command_run", json!({"id": "audio_tracks.repair", "params": {"folder": outside}})),
        ("stream_start", json!({})),
    ] {
        let text = error_text(&call(&mut s, tool, args.clone()));
        assert!(text.contains("outside the write roots"), "{tool} {args}: {text}");
    }
    // Inside a write root but outside the recording folder, the studio refuses it.
    let text = error_text(&call(&mut s, "audio_tracks_repair", json!({"folder": text_of(&dir.join("out"))})));
    assert!(text.contains("not inside the recording folder"), "{text}");
    let roots = Roots::new(&[dir.join("in")], &[dir.join("out")]).unwrap();
    let mut h = Headless::with_options(None, ServerOptions { roots: Some(roots), ..Default::default() }).unwrap();
    let mut profile = h.studio().profile().clone();
    profile.output.folder = text_of(&dir.join("out"));
    h.studio_mut().set_profile(profile).unwrap();
    let mut s = Server::new(Box::new(h)).unwrap();
    let inside = ok_json(&call(&mut s, "audio_tracks_repair", json!({"folder": text_of(&dir.join("out"))})));
    assert_eq!(inside["started"], json!(true), "{inside}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_stream_copy_is_held_to_the_write_roots() {
    let dir = root_folders("copy-roots");
    let roots = Roots::new(&[dir.join("in")], &[dir.join("out")]).unwrap();
    let mut h = Headless::with_options(None, ServerOptions { allow_streaming: true, roots: Some(roots), ..Default::default() }).unwrap();
    let mut profile = h.studio().profile().clone();
    profile.output.folder = text_of(&dir.join("outside"));
    profile.audio_tracks.enabled = false;
    profile.stream.save_copy = true;
    profile.stream.keyframe_interval_s = 2;
    h.studio_mut().set_profile(profile).unwrap();
    let mut s = Server::new(Box::new(h)).unwrap();
    for (tool, args) in [("stream_start", json!({})), ("command_run", json!({"id": "stream.start"})), ("command_run", json!({"id": "stream.toggle"}))]
    {
        let text = error_text(&call(&mut s, tool, args.clone()));
        assert!(text.contains("outside the write roots"), "{tool} {args}: {text}");
    }
    let copies = std::fs::read_dir(dir.join("outside")).unwrap().flatten().filter(|e| e.path().extension().is_some_and(|x| x == "mkv")).count();
    assert_eq!(copies, 0, "no copy is made outside the write roots");
    // A keyframe interval longer than a recording's starts the stream without a copy, so the
    // recording folder is not checked.
    let roots = Roots::new(&[dir.join("in")], &[dir.join("out")]).unwrap();
    let mut h = Headless::with_options(None, ServerOptions { allow_streaming: true, roots: Some(roots), ..Default::default() }).unwrap();
    let mut profile = h.studio().profile().clone();
    profile.output.folder = text_of(&dir.join("outside"));
    profile.audio_tracks.enabled = false;
    profile.stream.save_copy = true;
    profile.stream.keyframe_interval_s = 4;
    h.studio_mut().set_profile(profile).unwrap();
    let mut s = Server::new(Box::new(h)).unwrap();
    let text = error_text(&call(&mut s, "stream_start", json!({})));
    assert!(!text.contains("outside the write roots"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn audio_tracks_open_last_is_held_to_the_read_roots() {
    let dir = root_folders("tracks-open-roots");
    // A take that made its own folder, cut short before its first file: its repair writes a
    // session with no tracks.
    let take = dir.join("out").join("Show Audio").join("Audio Files");
    std::fs::create_dir_all(&take).unwrap();
    let start = json!({"start": {"version": 1, "sample_rate": 48000, "channels": 2, "anchor": "recording", "origin_tick": 0, "offset_frames": 0, "started_unix_ms": null, "session": true}});
    std::fs::write(take.join("take.journal"), format!("{start}\n")).unwrap();
    let roots = Roots::new(&[dir.join("in")], &[dir.join("out")]).unwrap();
    let mut h = Headless::with_options(None, ServerOptions { roots: Some(roots), ..Default::default() }).unwrap();
    // Repair works only inside the recording folder.
    let mut profile = h.studio().profile().clone();
    profile.output.folder = text_of(&dir.join("out"));
    h.studio_mut().set_profile(profile).unwrap();
    h.studio_mut().run("audio_tracks.repair", &json!({"folder": text_of(&take)})).unwrap();
    let mut spins = 0u64;
    while h.studio().audio_tracks_last_session().is_none() {
        spins += 1;
        assert!(spins < 10_000_000, "the repair never ended");
        h.studio_mut().tick();
        std::thread::yield_now();
    }
    assert_eq!(h.studio().audio_tracks_last_session(), Some(dir.join("out").join("Show Audio").join("Show.scraft").as_path()));
    let mut s = Server::new(Box::new(h)).unwrap();
    for (tool, args) in [("audio_tracks_open_last", json!({})), ("command_run", json!({"id": "audio_tracks.open_last"}))] {
        let text = error_text(&call(&mut s, tool, args.clone()));
        assert!(text.contains("outside the read roots"), "{tool} {args}: {text}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn recordings_list_is_held_to_the_read_roots() {
    let dir = root_folders("recordings-roots");
    let roots = Roots::new(&[dir.join("in")], &[dir.join("out")]).unwrap();
    let mut h = Headless::with_options(None, ServerOptions { roots: Some(roots), ..Default::default() }).unwrap();
    let mut profile = h.studio().profile().clone();
    profile.output.folder = text_of(&dir.join("out"));
    h.studio_mut().set_profile(profile).unwrap();
    let mut s = Server::new(Box::new(h)).unwrap();
    let text = error_text(&call(&mut s, "command_run", json!({"id": "recordings.list"})));
    assert!(text.contains("outside the read roots"), "a write root is not enough to list its files: {text}");
    let roots = Roots::new(&[dir.join("in")], &[dir.join("out")]).unwrap();
    let mut h = Headless::with_options(None, ServerOptions { roots: Some(roots), ..Default::default() }).unwrap();
    let mut profile = h.studio().profile().clone();
    profile.output.folder = text_of(&dir.join("in"));
    h.studio_mut().set_profile(profile).unwrap();
    let mut s = Server::new(Box::new(h)).unwrap();
    let r = ok_json(&call(&mut s, "command_run", json!({"id": "recordings.list"})));
    assert_eq!(r["folder"], json!(text_of(&dir.join("in"))), "{r}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_pause_tools_pause_and_resume_the_program() {
    let mut s = server();
    let paused = ok_json(&call(&mut s, "pause_start", json!({"countdown_s": 120, "at_zero": "resume", "media": null})));
    assert_eq!((paused["paused"].clone(), paused["countdown"]["total_s"].clone()), (json!(true), json!(120)), "{paused}");
    assert_eq!(paused["countdown"]["at_zero"], json!("resume"));
    assert!(error_text(&call(&mut s, "pause_start", json!({"countdown_s": 43_201}))).contains("43200"));
    assert!(error_text(&call(&mut s, "pause_start", json!({"at_zero": "later"}))).contains("at_zero"));
    assert!(error_text(&call(&mut s, "pause_start", json!({"media": "song.mp3"}))).contains("picture or video"));
    // The look of the pause screen and the scene's audio can be given too, and each is checked.
    for (key, bad, word) in [
        ("text", json!("Back soon"), "{time}"),
        ("zero_text", json!("x".repeat(201)), "text at zero"),
        ("anchor", json!("middle"), "anchor"),
        ("size_pct", json!(16), "size_pct"),
        ("fit", json!("contain"), "fit"),
        ("background", json!("red"), "background"),
        ("mute_scene", json!("yes"), "boolean"),
    ] {
        let err = error_text(&call(&mut s, "pause_start", json!({key: bad})));
        assert!(err.contains(word), "{key}: {err}");
    }
    let given = json!({
        "text": "Live in {time}", "zero_text": "Now", "anchor": "top_right", "size_pct": 10, "fit": "stretch",
        "background": "#000000", "mute_scene": false
    });
    assert_eq!(ok_json(&call(&mut s, "pause_start", given))["paused"], json!(true));
    assert_eq!(ok_json(&call(&mut s, "pause_stop", json!({}))), json!({"paused": false}));
    assert!(error_text(&call(&mut s, "pause_stop", json!({}))).contains("not paused"));
}

#[test]
fn the_pause_media_is_held_to_the_read_roots() {
    let dir = root_folders("pause-roots");
    let outside = text_of(&dir.join("outside").join("break.png"));
    let roots = Roots::new(&[dir.join("in")], &[dir.join("out")]).unwrap();
    let mut h = Headless::with_options(None, ServerOptions { roots: Some(roots), ..Default::default() }).unwrap();
    let mut profile = h.studio().profile().clone();
    profile.pause.media = outside.clone();
    h.studio_mut().set_profile(profile).unwrap();
    let mut s = Server::new(Box::new(h)).unwrap();
    for (tool, args) in [
        ("pause_start", json!({"media": outside})),
        ("pause_start", json!({})),
        ("command_run", json!({"id": "pause.toggle"})),
        ("command_run", json!({"id": "pause.start", "params": {"media": outside}})),
    ] {
        let text = error_text(&call(&mut s, tool, args.clone()));
        assert!(text.contains("outside the read roots"), "{tool} {args}: {text}");
    }
    // A pause without media, or with a picture inside the roots, starts.
    let inside = text_of(&dir.join("in").join("break.png"));
    let paused = ok_json(&call(&mut s, "pause_start", json!({"media": inside})));
    assert_eq!(paused["paused"], json!(true), "{paused}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `p` relative to the working directory, when both are on the same drive or root.
fn relative_to_cwd(p: &std::path::Path) -> Option<std::path::PathBuf> {
    let cwd = std::fs::canonicalize(std::env::current_dir().ok()?).ok()?;
    let p = std::fs::canonicalize(p).ok()?;
    let (from, to): (Vec<_>, Vec<_>) = (cwd.components().collect(), p.components().collect());
    if from.first() != to.first() {
        return None;
    }
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut rel: std::path::PathBuf = std::iter::repeat_n(std::path::Component::ParentDir, from.len() - common).collect();
    rel.extend(&to[common..]);
    Some(rel)
}

#[test]
fn a_pause_without_its_own_media_opens_the_file_the_roots_checked() {
    let dir = root_folders("pause-held");
    std::fs::create_dir_all(dir.join("in").join("sub")).unwrap();
    std::fs::write(dir.join("in").join("break.png"), b"not a picture").unwrap();
    let checked = resolved_text(&dir.join("in").join("break.png"));
    let mut given = vec![text_of(&dir.join("in").join("sub").join("..").join("break.png"))];
    given.extend(relative_to_cwd(&dir.join("in").join("break.png")).map(|p| text_of(&p)));
    for media in &given {
        for id in ["pause.start", "pause.toggle"] {
            let roots = Roots::new(&[dir.join("in")], &[]).unwrap();
            let mut h = Headless::with_options(None, ServerOptions { roots: Some(roots), ..Default::default() }).unwrap();
            let mut profile = h.studio().profile().clone();
            profile.pause.media.clone_from(media);
            h.studio_mut().set_profile(profile).unwrap();
            // A refused pause leaves the setting as it was.
            if id == "pause.start" {
                assert!(h.call("engine.execute", json!({"command": id, "params": {"countdown_s": 43_201}})).is_err());
                assert_eq!(&h.studio().profile().pause.media, media, "{media}");
            }
            let status = h.call("engine.execute", json!({"command": id, "params": {}})).unwrap();
            assert_eq!(status["media"].as_str(), Some(checked.as_str()), "{id} with {media}: {status}");
            assert_eq!(h.studio().profile().pause.media, checked, "{id} with {media}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_linked_pause_media_file_is_held_to_the_read_roots() {
    let dir = root_folders("pause-link");
    std::fs::write(dir.join("outside").join("break.png"), b"not a picture").unwrap();
    let link = dir.join("in").join("break.png");
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink(dir.join("outside").join("break.png"), &link);
    // Windows lets only some accounts create links; without the right the case is skipped.
    #[cfg(windows)]
    let made = std::os::windows::fs::symlink_file(dir.join("outside").join("break.png"), &link);
    if made.is_err() {
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }
    let roots = Roots::new(&[dir.join("in")], &[]).unwrap();
    let mut h = Headless::with_options(None, ServerOptions { roots: Some(roots), ..Default::default() }).unwrap();
    let mut profile = h.studio().profile().clone();
    profile.pause.media = text_of(&link);
    h.studio_mut().set_profile(profile).unwrap();
    let mut s = Server::new(Box::new(h)).unwrap();
    for (tool, args) in [("pause_start", json!({})), ("command_run", json!({"id": "pause.toggle"}))] {
        let text = error_text(&call(&mut s, tool, args.clone()));
        assert!(text.contains("outside the read roots"), "{tool} {args}: {text}");
    }
    // A link inside the roots whose target the screen would not show as a picture or video is
    // refused, given or from the profile.
    std::fs::write(dir.join("in").join("blob"), b"not a picture").unwrap();
    let named = dir.join("in").join("named.png");
    #[cfg(unix)]
    std::os::unix::fs::symlink(dir.join("in").join("blob"), &named).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(dir.join("in").join("blob"), &named).unwrap();
    let roots = Roots::new(&[dir.join("in")], &[]).unwrap();
    let mut h = Headless::with_options(None, ServerOptions { roots: Some(roots), ..Default::default() }).unwrap();
    let mut profile = h.studio().profile().clone();
    profile.pause.media = text_of(&named);
    h.studio_mut().set_profile(profile).unwrap();
    let mut s = Server::new(Box::new(h)).unwrap();
    for (tool, args) in
        [("pause_start", json!({})), ("command_run", json!({"id": "pause.toggle"})), ("pause_start", json!({"media": text_of(&named)}))]
    {
        let text = error_text(&call(&mut s, tool, args.clone()));
        assert!(text.contains("not a picture or video file"), "{tool} {args}: {text}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn transition_tools_set_the_kind_and_length() {
    let mut s = server();
    ok_json(&call(&mut s, "transition_set", json!({"kind": "cut", "ms": 450})));
    let doc = ok_json(&call(&mut s, "doc_inspect", json!({})));
    assert_eq!((doc["collection"]["transition"]["kind"].as_str(), doc["collection"]["transition"]["duration_ms"].as_u64()), (Some("cut"), Some(450)));
    error_text(&call(&mut s, "transition_set", json!({"kind": "teleport"})));
    // A bad length changes nothing, the kind included.
    for ms in [json!(1_000_000), json!(-5), json!(2.5), json!("long")] {
        error_text(&call(&mut s, "transition_set", json!({"kind": "fade", "ms": ms})));
    }
    let doc = ok_json(&call(&mut s, "doc_inspect", json!({})));
    assert_eq!(doc["collection"]["transition"]["kind"].as_str(), Some("cut"));
    let text = error_text(&call(&mut s, "studio_transition", json!({})));
    assert!(text.contains("studio mode"), "{text}");
    ok_json(&call(&mut s, "command_run", json!({"id": "studio.toggle"})));
    ok_json(&call(&mut s, "studio_transition", json!({"kind": "cut"})));
}

/// A server on the system's graphics device whose `render_preview` waits for the picture however
/// long the compositor takes to draw it.
fn drawing_server() -> Server {
    Server::new(Box::new(Headless::new().unwrap().without_preview_time_limits())).unwrap()
}

#[test]
fn render_preview_returns_an_image_or_says_nothing_is_drawn() {
    let mut s = drawing_server();
    let reply = call(&mut s, "render_preview", json!({"max_side": 64}));
    let r = &reply["result"];
    if r["isError"] == true {
        assert_eq!(r["content"][0]["text"], StudioError::NoGpu.to_string(), "{reply}");
    } else {
        assert_eq!(r["content"][0]["type"], "image", "{reply}");
        assert_eq!(r["content"][0]["mimeType"], "image/png");
        assert!(!r["content"][0]["data"].as_str().unwrap().is_empty());
    }
    error_text(&call(&mut s, "render_preview", json!({"max_side": 5000})));
    error_text(&call(&mut s, "render_preview", json!({"view": "side"})));
}

#[test]
fn render_preview_waits_for_the_transition_and_new_sources() {
    let mut s = drawing_server();
    ok_json(&call(&mut s, "transition_set", json!({"kind": "fade", "ms": 1000})));
    ok_json(&call(&mut s, "scene_add", json!({"name": "Intro"})));
    let fill = json!({"color": "#ff0000ff", "width": 1920, "height": 1080});
    ok_json(&call(&mut s, "source_add", json!({"kind": "color", "scene": "Intro", "settings": fill})));
    let reply = call(&mut s, "render_preview", json!({"max_side": 64}));
    let r = &reply["result"];
    if r["isError"] == true {
        assert_eq!(r["content"][0]["text"], StudioError::NoGpu.to_string(), "{reply}");
        return;
    }
    let png = base64::engine::general_purpose::STANDARD.decode(r["content"][0]["data"].as_str().unwrap()).unwrap();
    let picture = image::load_from_memory(&png).unwrap().to_rgba8();
    let center = picture.get_pixel(picture.width() / 2, picture.height() / 2).0;
    assert_eq!(center, [255, 0, 0, 255], "the 1 s fade has ended and the new source is drawn");
}

#[test]
fn window_calls_refuse_in_the_headless_studio() {
    let mut s = server();
    let list = ask(&mut s, json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
    assert!(list["result"]["tools"].as_array().unwrap().iter().all(|t| !t["name"].as_str().unwrap().starts_with("ui_")));
    for id in ["view.stats", "app.exit", "app.settings"] {
        let text = error_text(&call(&mut s, "command_run", json!({"id": id})));
        assert!(text.contains("studiocraft --control"), "{id}: {text}");
    }
    let mut h = Headless::with_gpu(None).unwrap();
    assert!(!h.has_ui());
    assert!(h.describe().starts_with("headless"));
    match h.call("ui.inspect", json!({})) {
        Err(McpError::NeedsApp(text)) => assert!(text.contains("studiocraft-cli mcp"), "{text}"),
        other => panic!("expected NeedsApp, got {other:?}"),
    }
    assert!(matches!(h.call("ui.fly", json!({})), Err(McpError::NeedsApp(_))));
    assert!(matches!(h.call("document.inspect", json!([1])), Err(McpError::Invalid(_))));
}

#[test]
fn collection_save_and_open_round_trip() {
    let dir = temp_dir("round");
    let path = dir.join("show.json");
    let path_text = path.to_string_lossy().into_owned();
    let mut s = server();
    ok_json(&call(&mut s, "scene_add", json!({"name": "Saved"})));
    ok_json(&call(&mut s, "collection_save", json!({"path": path_text})));
    assert!(path.is_file());
    ok_json(&call(&mut s, "command_run", json!({"id": "scene.remove", "params": {"scene": "Saved"}})));
    ok_json(&call(&mut s, "scene_add", json!({"name": "Later"})));
    ok_json(&call(&mut s, "collection_open", json!({"path": path_text})));
    let names = scene_names(&mut s);
    assert!(names.contains(&"Saved".to_owned()) && !names.contains(&"Later".to_owned()), "{names:?}");
    let text = error_text(&call(&mut s, "collection_open", json!({"path": dir.join("absent.json").to_string_lossy()})));
    assert!(text.contains("absent.json"), "{text}");
    error_text(&call(&mut s, "collection_save", json!({"path": " "})));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resources_list_and_read() {
    let mut s = server();
    let list = ask(&mut s, json!({"jsonrpc": "2.0", "id": 1, "method": "resources/list"}));
    let uris: Vec<&str> = list["result"]["resources"].as_array().unwrap().iter().map(|r| r["uri"].as_str().unwrap()).collect();
    assert_eq!(uris, ["studiocraft://document", "studiocraft://commands"]);
    let read = |s: &mut Server, uri: &str| ask(s, json!({"jsonrpc": "2.0", "id": 2, "method": "resources/read", "params": {"uri": uri}}));
    let doc = read(&mut s, "studiocraft://document");
    let content = &doc["result"]["contents"][0];
    assert_eq!(content["mimeType"], "application/json");
    let state: Value = serde_json::from_str(content["text"].as_str().unwrap()).unwrap();
    // The full document carries source settings.
    assert!(state["collection"]["sources"][0]["settings"].is_object(), "{state}");
    let commands = read(&mut s, "studiocraft://commands");
    let list: Value = serde_json::from_str(commands["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert!(list.as_array().unwrap().iter().any(|c| c["id"] == "scene.add"));
    assert_eq!(read(&mut s, "studiocraft://elsewhere")["error"]["code"], -32002);
    assert_eq!(ask(&mut s, json!({"jsonrpc": "2.0", "id": 3, "method": "resources/read", "params": {}}))["error"]["code"], -32602);
}

fn rpc(s: &mut Server, method: &str, params: Value) -> Value {
    ask(s, json!({"jsonrpc": "2.0", "id": 9, "method": method, "params": params}))
}

/// A `resources/read` reply's text as JSON, or the error code.
fn read_resource(s: &mut Server, uri: &str) -> Result<Value, i64> {
    let reply = rpc(s, "resources/read", json!({"uri": uri}));
    match reply["error"]["code"].as_i64() {
        Some(code) => Err(code),
        None => Ok(serde_json::from_str(reply["result"]["contents"][0]["text"].as_str().unwrap()).unwrap()),
    }
}

fn complete(s: &mut Server, reference: Value, name: &str, value: &str) -> Value {
    rpc(s, "completion/complete", json!({"ref": reference, "argument": {"name": name, "value": value}}))["result"]["completion"].clone()
}

#[test]
fn resource_templates_list_and_read_each_kind() {
    let mut s = server();
    let list = rpc(&mut s, "resources/templates/list", json!({}));
    let uris: Vec<&str> = list["result"]["resourceTemplates"].as_array().unwrap().iter().map(|t| t["uriTemplate"].as_str().unwrap()).collect();
    assert_eq!(uris, ["studiocraft://scene/{id}", "studiocraft://source/{id}", "studiocraft://command/{id}", "studiocraft://plugin/{kind}"]);
    let scene = ok_json(&call(&mut s, "scene_add", json!({"name": "Be right back"})))["scene"].as_u64().unwrap();
    let added = ok_json(&call(&mut s, "source_add", json!({"kind": "color", "scene": scene, "name": "Backdrop"})));
    let source = added["source"].as_u64().unwrap();

    // A scene by id and by its percent-encoded name, with each item's source name.
    let by_id = read_resource(&mut s, &format!("studiocraft://scene/{scene}")).unwrap();
    assert_eq!(by_id["name"], "Be right back");
    assert_eq!(by_id["items"][0]["source_name"], "Backdrop");
    // A new scene goes to the program; the first one leaves it.
    assert_eq!((by_id["program"].clone(), by_id["preview"].clone()), (json!(true), json!(false)));
    assert_eq!(read_resource(&mut s, "studiocraft://scene/Scene").unwrap()["program"], false);
    assert_eq!(read_resource(&mut s, "studiocraft://scene/Be%20right%20back").unwrap()["id"], scene);

    // A source with its settings and the scenes that place it.
    let src = read_resource(&mut s, "studiocraft://source/Backdrop").unwrap();
    assert_eq!(src["id"], source);
    assert!(src["settings"].is_object(), "{src}");
    assert_eq!(src["scenes"], json!(["Be right back"]));
    assert_eq!(read_resource(&mut s, &format!("studiocraft://source/{source}")).unwrap()["name"], "Backdrop");
    assert_eq!(read_resource(&mut s, "studiocraft://source/Microphone").unwrap()["global_audio"], true);

    let cmd = read_resource(&mut s, "studiocraft://command/item.transform").unwrap();
    assert_eq!(cmd["id"], "item.transform");
    assert!(cmd["params"].as_str().unwrap().contains("transform"), "{cmd}");

    // Plug-in kinds of each type, with their settings schema.
    let text = read_resource(&mut s, "studiocraft://plugin/text").unwrap();
    assert_eq!(text["type"], "source");
    assert!(text["schema"]["fields"].as_array().unwrap().iter().any(|f| f["key"] == "color"), "{text}");
    assert_eq!(read_resource(&mut s, "studiocraft://plugin/chroma_key").unwrap()["type"], "filter");
    assert_eq!(read_resource(&mut s, "studiocraft://plugin/fade").unwrap()["type"], "transition");
}

#[test]
fn unknown_template_values_are_not_found() {
    let mut s = server();
    for uri in [
        "studiocraft://scene/9999",
        "studiocraft://scene/Nowhere",
        "studiocraft://scene/",
        "studiocraft://scene/{id}",
        "studiocraft://source/ghost",
        "studiocraft://command/no.such",
        "studiocraft://plugin/nothing",
        "studiocraft://plugin/",
    ] {
        assert_eq!(read_resource(&mut s, uri), Err(-32002), "{uri}");
    }
}

#[test]
fn prompts_list_and_get_fill_their_arguments() {
    let mut s = server();
    let list = rpc(&mut s, "prompts/list", json!({}));
    let names: Vec<&str> = list["result"]["prompts"].as_array().unwrap().iter().map(|p| p["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["build_scene", "lower_third", "check_collection"]);
    let get = |s: &mut Server, name: &str, args: Value| rpc(s, "prompts/get", json!({"name": name, "arguments": args}));
    let text_of = |reply: &Value| reply["result"]["messages"][0]["content"]["text"].as_str().unwrap().to_owned();

    let build = text_of(&get(&mut s, "build_scene", json!({"description": "a webcam in the corner over a game capture"})));
    assert!(build.contains("a webcam in the corner over a game capture"), "{build}");
    let at = |s: &str| build.find(s).unwrap_or(usize::MAX);
    assert!(at("scene_add") < at("source_add") && at("source_add") < at("item_transform") && at("item_transform") < at("render_preview"));

    let lower = text_of(&get(&mut s, "lower_third", json!({"text": "Ada Lovelace, host", "color": "#ffd400ff"})));
    assert!(lower.contains("Ada Lovelace, host") && lower.contains("#ffd400ff") && lower.contains("kind `text`"), "{lower}");
    assert!(lower.contains("80 percent of the canvas height"), "{lower}");
    // Left out, the color takes its default; a value that looks like a placeholder stays as written.
    let plain = text_of(&get(&mut s, "lower_third", json!({"text": "{color}"})));
    assert!(plain.contains("Text: {color}") && plain.contains("#ffffffff"), "{plain}");

    let check = text_of(&get(&mut s, "check_collection", json!({})));
    for part in ["Missing files", "Empty scenes", "Hidden-only scenes"] {
        assert!(check.contains(part), "{part}: {check}");
    }

    // A missing or empty required argument, an unknown argument and an unknown prompt are invalid params.
    for (name, args) in [
        ("build_scene", json!({})),
        ("lower_third", json!({"text": "  "})),
        ("lower_third", json!({"text": "x", "size": "40"})),
        ("lower_third", json!({"text": 5})),
        ("no_such_prompt", json!({})),
    ] {
        let reply = get(&mut s, name, args.clone());
        assert_eq!(reply["error"]["code"], -32602, "{name} {args}: {reply}");
    }
    let missing = get(&mut s, "build_scene", json!({}));
    assert!(missing["error"]["message"].as_str().unwrap().contains("description"), "{missing}");
    assert_eq!(rpc(&mut s, "prompts/get", json!({}))["error"]["code"], -32602);
}

#[test]
fn completion_finishes_commands_scenes_sources_and_plugin_kinds() {
    let mut s = server();
    let command = json!({"type": "ref/resource", "uri": "studiocraft://command/{id}"});
    let sce = complete(&mut s, command.clone(), "id", "sce");
    let values: Vec<&str> = sce["values"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    assert!(values.contains(&"scene.add") && values.contains(&"scene.select"), "{sce}");
    assert!(values.iter().all(|v| v.starts_with("scene.")), "{sce}");
    // Case is ignored, and a match inside a value does not count.
    assert_eq!(complete(&mut s, command.clone(), "id", "SCE")["values"], sce["values"]);
    assert_eq!(complete(&mut s, command, "id", "add")["values"], json!([]));

    ok_json(&call(&mut s, "scene_add", json!({"name": "Interview"})));
    ok_json(&call(&mut s, "source_add", json!({"kind": "color", "name": "Interview backdrop"})));
    let scenes = complete(&mut s, json!({"type": "ref/resource", "uri": "studiocraft://scene/{id}"}), "id", "int");
    assert_eq!(scenes["values"], json!(["Interview"]));
    let sources = complete(&mut s, json!({"type": "ref/resource", "uri": "studiocraft://source/{id}"}), "id", "int");
    assert_eq!(sources["values"], json!(["Interview backdrop"]));
    let kinds = complete(&mut s, json!({"type": "ref/resource", "uri": "studiocraft://plugin/{kind}"}), "kind", "c");
    let kinds: Vec<&str> = kinds["values"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    assert!(kinds.contains(&"color") && kinds.contains(&"chroma_key") && kinds.contains(&"cut"), "{kinds:?}");

    // Prompt arguments: live scene names and the fixed color list.
    let lower = json!({"type": "ref/prompt", "name": "lower_third"});
    assert_eq!(complete(&mut s, lower.clone(), "scene", "in")["values"], json!(["Interview"]));
    assert_eq!(complete(&mut s, lower.clone(), "color", "#ffff")["values"], json!(["#ffffffff"]));
    // Unknown prompts, arguments and templates give no values.
    for (reference, name) in [
        (lower, "nope"),
        (json!({"type": "ref/prompt", "name": "nope"}), "text"),
        (json!({"type": "ref/resource", "uri": "studiocraft://nope/{id}"}), "id"),
        (json!({"type": "ref/other"}), "id"),
    ] {
        let c = complete(&mut s, reference.clone(), name, "");
        assert_eq!((c["values"].clone(), c["total"].clone(), c["hasMore"].clone()), (json!([]), json!(0), json!(false)), "{reference}");
    }
}

#[test]
fn completion_returns_at_most_100_values() {
    let mut s = server();
    let steps: Vec<Value> = (0..150).map(|i| json!({"id": "scene.add", "params": {"name": format!("Scene {i:03}")}})).collect();
    let batch = ok_json(&call(&mut s, "command_batch", json!({"steps": steps})));
    assert_eq!(batch["completed"], 150, "{batch}");
    let c = complete(&mut s, json!({"type": "ref/resource", "uri": "studiocraft://scene/{id}"}), "id", "scene ");
    assert_eq!(c["values"].as_array().unwrap().len(), 100);
    assert_eq!(c["total"], 150);
    assert_eq!(c["hasMore"], true);
    let one = complete(&mut s, json!({"type": "ref/resource", "uri": "studiocraft://scene/{id}"}), "id", "scene 14");
    assert_eq!(one["total"], 10);
    assert_eq!(one["hasMore"], false);
}

#[test]
fn unknown_arguments_and_tools_are_invalid_params() {
    let mut s = server();
    let r = call(&mut s, "scene_add", json!({"name": "A", "colour": "red"}));
    assert_eq!(r["error"]["code"], -32602, "{r}");
    assert!(r["error"]["message"].as_str().unwrap().contains("colour"));
    assert_eq!(call(&mut s, "delete_everything", json!({}))["error"]["code"], -32602);
    assert_eq!(call(&mut s, "studio_state", json!({}))["error"]["code"], -32602);
    assert!(!scene_names(&mut s).contains(&"A".to_owned()));
    // Malformed input is a parse error, and the server keeps answering.
    let parse: Value = serde_json::from_str(&s.handle_line(b"{ not json").unwrap()).unwrap();
    assert_eq!(parse["error"]["code"], -32700);
    assert_eq!(s.handle_line(b"   "), None);
    assert_eq!(ask(&mut s, json!({"jsonrpc": "2.0", "id": 4, "method": "nothing/here"}))["error"]["code"], -32601);
}

#[test]
fn serve_answers_each_line() {
    let mut s = server();
    let input =
        format!("{}\n{}\n", json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}), json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    let mut out = Vec::new();
    s.serve(&mut input.as_bytes(), &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert_eq!(text.lines().count(), 1, "{text}");
}

/// A backend that reports each idle run on a channel.
struct Idler {
    inner: Headless,
    idled: std::sync::mpsc::Sender<()>,
}

impl Backend for Idler {
    fn call(&mut self, method: &str, params: Value) -> Result<Value, McpError> {
        self.inner.call(method, params)
    }
    fn has_ui(&self) -> bool {
        false
    }
    fn describe(&self) -> String {
        self.inner.describe()
    }
    fn idle(&mut self) {
        // The test may have stopped listening once it saw the first run.
        let _ = self.idled.send(());
    }
}

/// Input whose bytes arrive over a channel; it ends when the sender is dropped.
struct Gate(std::sync::mpsc::Receiver<Vec<u8>>);

impl std::io::Read for Gate {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let Ok(bytes) = self.0.recv() else { return Ok(0) };
        let n = bytes.len().min(buf.len());
        buf[..n].copy_from_slice(&bytes[..n]);
        Ok(n)
    }
}

#[test]
fn serve_idle_answers_each_line_and_runs_the_idle_work_while_the_client_is_quiet() {
    let (idled, idle_runs) = std::sync::mpsc::channel();
    let (feed, gate) = std::sync::mpsc::channel::<Vec<u8>>();
    let backend = Idler { inner: Headless::new().unwrap(), idled };
    let mut s = Server::new(Box::new(backend)).unwrap();
    // The client sends one message, waits for an idle run, then closes its input.
    let client = std::thread::spawn(move || {
        feed.send(format!("{}\n", json!({"jsonrpc": "2.0", "id": 1, "method": "ping"})).into_bytes()).unwrap();
        idle_runs.recv().unwrap();
        drop(feed);
    });
    let mut out = Vec::new();
    s.serve_idle(BufReader::new(Gate(gate)), &mut out, std::time::Duration::from_millis(1)).unwrap();
    // Without an idle run, dropping the server ends the client's wait with an error.
    drop(s);
    assert!(client.join().is_ok(), "the idle work ran before the input ended");
    let text = String::from_utf8(out).unwrap();
    assert_eq!(text.lines().count(), 1, "{text}");
}

/// A fake app: accepts one connection per entry in `replies`, counts the request lines it reads,
/// then drops the connection (`false`) or answers ok (`true`).
fn fake_app(replies: Vec<bool>) -> (String, Arc<AtomicUsize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let seen = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&seen);
    std::thread::spawn(move || {
        for answer in replies {
            let Ok((mut sock, _)) = listener.accept() else { return };
            let mut line = String::new();
            if BufReader::new(sock.try_clone().unwrap()).read_line(&mut line).unwrap_or(0) > 0 {
                counter.fetch_add(1, Ordering::SeqCst);
                if answer {
                    let _ = writeln!(sock, "{}", json!({"id": 1, "ok": true, "result": {"done": true}}));
                }
            }
        }
    });
    (addr, seen)
}

#[test]
fn remote_does_not_repeat_a_mutation_after_a_lost_reply() {
    let (addr, seen) = fake_app(vec![false, true]);
    let mut r = Remote::new(&addr, TOKEN).unwrap();
    let err = r.call("engine.execute", json!({"command": "scene.add"})).unwrap_err();
    assert!(matches!(err, McpError::Lost { .. }), "{err:?}");
    assert!(err.to_string().contains("may or may not have run"), "{err}");
    assert_eq!(seen.load(Ordering::SeqCst), 1);
}

#[test]
fn remote_sends_a_mutation_on_a_new_connection_when_the_app_closed_the_old_one() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (closed_tx, closed_rx) = std::sync::mpsc::channel();
    let seen = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&seen);
    std::thread::spawn(move || {
        for _ in 0..2 {
            let Ok((mut sock, _)) = listener.accept() else { return };
            let mut line = String::new();
            if BufReader::new(sock.try_clone().unwrap()).read_line(&mut line).unwrap_or(0) > 0 {
                counter.fetch_add(1, Ordering::SeqCst);
                let _ = writeln!(sock, "{}", json!({"id": 1, "ok": true, "result": {"done": true}}));
            }
            drop(sock);
            let _ = closed_tx.send(());
        }
    });
    let mut r = Remote::new(&addr, TOKEN).unwrap();
    assert_eq!(r.call("engine.execute", json!({"command": "scene.add"})).unwrap(), json!({"done": true}));
    closed_rx.recv().unwrap();
    // The app closed the first connection; the second request goes out on a new one.
    assert_eq!(r.call("engine.execute", json!({"command": "scene.add"})).unwrap(), json!({"done": true}));
    assert_eq!(seen.load(Ordering::SeqCst), 2);
}

#[test]
fn remote_retries_a_read_after_a_lost_reply() {
    let (addr, seen) = fake_app(vec![false, true]);
    let mut r = Remote::new(&addr, TOKEN).unwrap();
    assert_eq!(r.call("document.inspect", json!({})).unwrap(), json!({"done": true}));
    assert_eq!(seen.load(Ordering::SeqCst), 2);
    assert!(r.has_ui());
    assert_eq!(r.describe(), format!("StudioCraft app at {addr}"));
}

#[test]
fn remote_refuses_other_hosts_and_bad_tokens() {
    for target in ["10.0.0.5:9876", "192.168.1.20:9876", "example.com:9876"] {
        assert!(matches!(Remote::new(target, TOKEN), Err(McpError::BadTarget(_))), "{target}");
    }
    assert!(matches!(Remote::new("9876", "short"), Err(McpError::Token(_))));
    // A socket bound to a port without listening refuses connections, and while it is open no
    // other test's server or host service can listen on that port. The error names the address.
    let reserved = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    reserved.bind(&std::net::SocketAddr::from(([127, 0, 0, 1], 0)).into()).unwrap();
    let port = reserved.local_addr().unwrap().as_socket().unwrap().port();
    let mut r = Remote::new(&port.to_string(), TOKEN).unwrap();
    let err = r.call("document.inspect", json!({})).unwrap_err();
    let want = format!("127.0.0.1:{port}");
    assert!(matches!(&err, McpError::Connect { addr, .. } if *addr == want), "{err:?}");
    drop(reserved);
}

/// Each control request the fake window read: its method and params.
type Seen = Arc<Mutex<Vec<(String, Value)>>>;

/// A PNG file's first bytes followed by filler, as base64.
fn png_base64() -> String {
    let mut bytes = vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
    bytes.extend_from_slice(b"IHDR-and-the-rest");
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// A fake app window on one connection: records every request, then answers it with
/// `answer(method)`. The record is written before the reply, so it is complete when a call returns.
fn fake_window(answer: fn(&str) -> Value) -> (Server, Seen) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    std::thread::spawn(move || {
        let Ok((mut sock, _)) = listener.accept() else { return };
        let mut reader = BufReader::new(sock.try_clone().unwrap());
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            let req: Value = serde_json::from_str(&line).unwrap();
            let method = req["method"].as_str().unwrap().to_owned();
            record.lock().unwrap().push((method.clone(), req["params"].clone()));
            let reply = json!({"id": req["id"], "ok": true, "result": answer(&method)});
            if writeln!(sock, "{reply}").is_err() {
                return;
            }
            line.clear();
        }
    });
    (Server::new(Box::new(Remote::new(&addr, TOKEN).unwrap())).unwrap(), seen)
}

fn window_answers(method: &str) -> Value {
    match method {
        "ui.screenshot" => json!({"width": 800, "height": 600, "png_base64": png_base64()}),
        "ui.inspect" => json!({"window": {"width": 800, "height": 600}}),
        "app.quit" => json!({"confirming": false}),
        _ => json!({"queued": true}),
    }
}

fn last_request(seen: &Seen) -> (String, Value) {
    seen.lock().unwrap().last().cloned().unwrap()
}

#[test]
fn bridge_lists_the_window_tools_with_read_only_hints() {
    let (mut s, _) = fake_window(window_answers);
    let list = ask(&mut s, json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
    let tools = list["result"]["tools"].as_array().unwrap();
    let names: BTreeSet<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, TOOLS.iter().chain(UI_TOOLS.iter()).copied().collect::<BTreeSet<_>>());
    let ro = |n: &str| tools.iter().find(|t| t["name"] == n).map(|t| t["annotations"]["readOnlyHint"].clone());
    for name in ["ui_inspect", "ui_screenshot", "ui_menu_list"] {
        assert_eq!(ro(name), Some(json!(true)), "{name}");
    }
    for name in ["ui_click", "ui_drag", "ui_key", "ui_type", "ui_menu_invoke", "ui_dialog", "app_quit"] {
        assert_eq!(ro(name), Some(json!(false)), "{name}");
    }
    let init = ask(
        &mut s,
        json!({"jsonrpc": "2.0", "id": 2, "method": "initialize", "params": {
            "protocolVersion": craft_mcp::PROTOCOL_VERSION, "capabilities": {}, "clientInfo": {"name": "test", "version": "1"},
        }}),
    );
    assert!(init["result"]["instructions"].as_str().unwrap().contains("ui_screenshot"), "{init}");
}

#[test]
fn window_tools_send_their_control_methods() {
    let (mut s, seen) = fake_window(window_answers);
    let cases = [
        ("ui_inspect", json!({}), "ui.inspect", json!({})),
        ("ui_menu_list", json!({}), "ui.menu.list", json!({})),
        ("app_quit", json!({}), "app.quit", json!({})),
        ("ui_click", json!({"x": 10, "y": 20.5}), "ui.click", json!({"x": 10, "y": 20.5})),
        (
            "ui_click",
            json!({"x": 1, "y": 2, "button": "secondary", "count": 2, "modifiers": ["cmd", "shift"]}),
            "ui.click",
            json!({"x": 1, "y": 2, "button": "secondary", "count": 2, "modifiers": ["cmd", "shift"]}),
        ),
        (
            "ui_drag",
            json!({"from": {"x": 5, "y": 6}, "to": {"x": 50, "y": 60}, "steps": 4}),
            "ui.drag",
            json!({"from": {"x": 5, "y": 6}, "to": {"x": 50, "y": 60}, "steps": 4}),
        ),
        ("ui_key", json!({"key": "Cmd+Z"}), "ui.key", json!({"key": "Cmd+Z"})),
        ("ui_type", json!({"text": "Intro"}), "ui.type", json!({"text": "Intro"})),
        ("ui_menu_invoke", json!({"path": "Scene Collection > New..."}), "ui.menu.invoke", json!({"path": "Scene Collection > New..."})),
        ("ui_dialog", json!({"answer": "ok", "text": "Show B"}), "ui.dialog", json!({"answer": "ok", "text": "Show B"})),
        ("ui_dialog", json!({"answer": "cancel", "text": null}), "ui.dialog", json!({"answer": "cancel"})),
    ];
    for (tool, args, method, params) in cases {
        let reply = ok_json(&call(&mut s, tool, args));
        assert_eq!(last_request(&seen), (method.to_owned(), params), "{tool}");
        assert_eq!(reply, window_answers(method), "{tool}");
    }
    // The screenshot's default size and an explicit one.
    call(&mut s, "ui_screenshot", json!({}));
    assert_eq!(last_request(&seen), ("ui.screenshot".to_owned(), json!({"max_side": 1600})));
    call(&mut s, "ui_screenshot", json!({"max_side": 0}));
    assert_eq!(last_request(&seen), ("ui.screenshot".to_owned(), json!({"max_side": 0})));
}

#[test]
fn ui_screenshot_returns_the_window_as_a_png_image() {
    let (mut s, _) = fake_window(window_answers);
    let reply = call(&mut s, "ui_screenshot", json!({"max_side": 800}));
    let r = &reply["result"];
    assert_eq!(r["isError"], false, "{reply}");
    assert_eq!((r["content"][0]["type"].as_str(), r["content"][0]["mimeType"].as_str()), (Some("image"), Some("image/png")));
    assert_eq!(r["content"][0]["data"].as_str(), Some(png_base64().as_str()));
    assert_eq!(r["content"][1]["text"], "window, 800 x 600 pixels");
}

#[test]
fn a_screenshot_that_is_not_a_png_is_a_tool_error() {
    let (mut s, _) = fake_window(|_| json!({"width": 1, "height": 1, "png_base64": "not base64 at all!"}));
    let text = error_text(&call(&mut s, "ui_screenshot", json!({})));
    assert!(text.contains("base64"), "{text}");
    let (mut s, _) = fake_window(|_| json!({"width": 1, "height": 1, "png_base64": base64::engine::general_purpose::STANDARD.encode(b"GIF89a")}));
    let text = error_text(&call(&mut s, "ui_screenshot", json!({})));
    assert!(text.contains("not a PNG"), "{text}");
    let (mut s, _) = fake_window(|_| json!({"width": 1, "height": 1}));
    error_text(&call(&mut s, "ui_screenshot", json!({})));
}

#[test]
fn bad_window_arguments_are_invalid_params_and_send_nothing() {
    let (mut s, seen) = fake_window(window_answers);
    let bad = [
        ("ui_click", json!({"x": "10", "y": 20})),
        ("ui_click", json!({"x": 10})),
        ("ui_click", json!({"x": -1, "y": 20})),
        ("ui_click", json!({"x": 10, "y": true})),
        ("ui_click", json!({"x": 1, "y": 2, "button": "left"})),
        ("ui_click", json!({"x": 1, "y": 2, "count": 4})),
        ("ui_click", json!({"x": 1, "y": 2, "count": 0})),
        ("ui_click", json!({"x": 1, "y": 2, "modifiers": ["meta"]})),
        ("ui_click", json!({"x": 1, "y": 2, "modifiers": "cmd"})),
        ("ui_drag", json!({"from": {"x": 1, "y": 2}})),
        ("ui_drag", json!({"from": {"x": 1}, "to": {"x": 3, "y": 4}})),
        ("ui_drag", json!({"from": [1, 2], "to": {"x": 3, "y": 4}})),
        ("ui_drag", json!({"from": {"x": 1, "y": 2, "z": 0}, "to": {"x": 3, "y": 4}})),
        ("ui_drag", json!({"from": {"x": 1, "y": 2}, "to": {"x": 3, "y": 4}, "steps": 201})),
        ("ui_key", json!({"key": ""})),
        ("ui_key", json!({"key": 7})),
        ("ui_type", json!({"text": ""})),
        ("ui_type", json!({"text": "x".repeat(10_001)})),
        ("ui_menu_invoke", json!({"path": " "})),
        ("ui_dialog", json!({})),
        ("ui_dialog", json!({"answer": "yes"})),
        ("ui_dialog", json!({"answer": true})),
        ("ui_dialog", json!({"answer": "ok", "text": 5})),
        ("ui_screenshot", json!({"max_side": 4097})),
        ("ui_screenshot", json!({"max_side": "big"})),
        ("ui_inspect", json!({"detail": "full"})),
    ];
    for (tool, args) in bad {
        let reply = call(&mut s, tool, args.clone());
        assert_eq!(reply["error"]["code"], -32602, "{tool} {args}: {reply}");
    }
    assert!(seen.lock().unwrap().is_empty(), "nothing reaches the window");
    // The longest text is accepted.
    ok_json(&call(&mut s, "ui_type", json!({"text": "x".repeat(10_000)})));
}

#[test]
fn window_tools_on_the_headless_studio_say_how_to_start_the_app() {
    let mut s = server();
    let list = ask(&mut s, json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
    let names: Vec<&str> = list["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(UI_TOOLS.iter().all(|t| !names.contains(t)), "{names:?}");
    let text = error_text(&call(&mut s, "ui_click", json!({"x": 1, "y": 2})));
    assert!(text.contains("needs the desktop app"), "{text}");
    assert!(text.contains("studiocraft --control PORT") && text.contains("STUDIOCRAFT_CONTROL_TOKEN"), "{text}");
    assert!(text.contains("studiocraft-cli mcp --connect PORT"), "{text}");
    for tool in ["ui_inspect", "ui_screenshot", "ui_menu_list", "app_quit"] {
        assert!(error_text(&call(&mut s, tool, json!({}))).contains("studiocraft --control PORT"), "{tool}");
    }
    // Bad arguments are still invalid params.
    assert_eq!(call(&mut s, "ui_click", json!({"x": "1", "y": 2}))["error"]["code"], -32602);
}

fn headless_with(options: ServerOptions) -> Server {
    Server::new(Box::new(Headless::with_options(None, options).unwrap())).unwrap()
}

/// A server held to `read` and `write` roots, without streaming.
fn confined(read: &[std::path::PathBuf], write: &[std::path::PathBuf]) -> Server {
    headless_with(ServerOptions { roots: Some(Roots::new(read, write).unwrap()), ..Default::default() })
}

fn outputs(s: &mut Server) -> Value {
    ok_json(&call(s, "output_status", json!({})))
}

fn source_count(s: &mut Server) -> usize {
    ok_json(&call(s, "doc_inspect", json!({})))["collection"]["sources"].as_array().unwrap().len()
}

fn text_of(p: &std::path::Path) -> String {
    p.to_string_lossy().into_owned()
}

#[test]
fn output_tools_carry_their_hints() {
    let mut s = server();
    let list = ask(&mut s, json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
    let tools = list["result"]["tools"].as_array().unwrap();
    let hints = |n: &str| tools.iter().find(|t| t["name"] == n).map(|t| t["annotations"].clone()).unwrap();
    for name in ["record_start", "record_stop"] {
        let h = hints(name);
        assert_eq!(
            (h["readOnlyHint"].as_bool(), h["destructiveHint"].as_bool(), h["openWorldHint"].as_bool()),
            (Some(false), Some(false), Some(false)),
            "{name}"
        );
    }
    for name in ["stream_start", "stream_stop"] {
        let h = hints(name);
        assert_eq!(
            (h["readOnlyHint"].as_bool(), h["destructiveHint"].as_bool(), h["openWorldHint"].as_bool()),
            (Some(false), Some(false), Some(true)),
            "{name}"
        );
    }
    assert_eq!(hints("output_status")["readOnlyHint"], true);
    assert_eq!(hints("command_run")["openWorldHint"], false);
    // Each call starts the audio editor or a file manager.
    let h = hints("audio_tracks_open_last");
    assert_eq!((h["readOnlyHint"].as_bool(), h["idempotentHint"].as_bool()), (Some(false), Some(false)));
    // Each call adds another marker.
    let h = hints("record_marker");
    assert_eq!((h["readOnlyHint"].as_bool(), h["idempotentHint"].as_bool()), (Some(false), Some(false)));
}

#[test]
fn output_status_starts_with_nothing_running() {
    let mut s = server();
    let state = outputs(&mut s);
    assert_eq!((state["recording"]["active"].as_bool(), state["streaming"]["active"].as_bool()), (Some(false), Some(false)), "{state}");
    // Stopping what does not run changes nothing.
    assert_eq!(ok_json(&call(&mut s, "record_stop", json!({})))["recording"]["active"], false);
    assert_eq!(ok_json(&call(&mut s, "stream_stop", json!({})))["streaming"]["active"], false);
}

#[test]
fn record_marker_needs_a_running_recording_and_a_checked_name() {
    let mut s = server();
    let idle = error_text(&call(&mut s, "record_marker", json!({"name": "Goal"})));
    assert!(idle.contains("neither a recording nor a stream's copy is running"), "{idle}");
    let bad = error_text(&call(&mut s, "record_marker", json!({"name": ""})));
    assert!(bad.contains("a marker's name is 1 to 256 characters"), "{bad}");
    let null = error_text(&call(&mut s, "record_marker", json!({"name": null})));
    assert!(null.contains("record.marker"), "a null name is refused, not numbered: {null}");
}

#[test]
fn record_start_without_ffmpeg_returns_the_studio_error_and_leaves_nothing_running() {
    let dir = temp_dir("no-ffmpeg");
    let mut h = Headless::new().unwrap();
    let mut profile = h.studio().profile().clone();
    profile.output.ffmpeg_path = text_of(&dir.join("no-ffmpeg-here"));
    profile.output.folder = text_of(&dir);
    h.studio_mut().set_profile(profile).unwrap();
    let mut s = Server::new(Box::new(h)).unwrap();
    let text = error_text(&call(&mut s, "record_start", json!({})));
    // Without a graphics device the studio stops before it looks for ffmpeg.
    let no_gpu = StudioError::Output("nothing can be recorded or streamed without the graphics device".into()).to_string();
    assert!(text == no_gpu || text.contains("no-ffmpeg-here"), "{text}");
    assert_eq!(outputs(&mut s)["recording"]["active"], false);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "no file was made");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stream_start_headless_is_refused_without_allow_streaming() {
    let mut s = server();
    let text = error_text(&call(&mut s, "stream_start", json!({})));
    assert_eq!(text, STREAMING_REFUSED);
    assert!(text.contains("--allow-streaming"), "{text}");
    // The same command through command_run, command_batch and the toggle is refused too.
    for id in ["stream.start", "stream.toggle"] {
        assert_eq!(error_text(&call(&mut s, "command_run", json!({"id": id}))), STREAMING_REFUSED, "{id}");
    }
    let report: Value = serde_json::from_str(&error_text(&call(&mut s, "command_batch", json!({"steps": [{"id": "stream.start"}]})))).unwrap();
    assert_eq!(report["steps"][0]["error"], STREAMING_REFUSED, "{report}");
    assert_eq!(outputs(&mut s)["streaming"]["active"], false);
    // Allowed, the call reaches the studio, which reports why it can't stream here.
    let mut s = headless_with(ServerOptions { allow_streaming: true, ..Default::default() });
    let text = error_text(&call(&mut s, "stream_start", json!({})));
    assert!(!text.contains("--allow-streaming"), "{text}");
    assert_eq!(outputs(&mut s)["streaming"]["active"], false);
}

#[test]
fn vcam_start_headless_is_refused_without_allow_virtual_camera() {
    let mut s = server();
    for id in ["vcam.start", "vcam.toggle"] {
        let text = error_text(&call(&mut s, "command_run", json!({"id": id})));
        assert_eq!(text, VIRTUAL_CAMERA_REFUSED, "{id}");
        assert!(text.contains("--allow-virtual-camera"), "{id}: {text}");
    }
    let report: Value = serde_json::from_str(&error_text(&call(&mut s, "command_batch", json!({"steps": [{"id": "vcam.start"}]})))).unwrap();
    assert_eq!(report["steps"][0]["error"], VIRTUAL_CAMERA_REFUSED, "{report}");
    assert_eq!(ok_json(&call(&mut s, "doc_inspect", json!({})))["virtual_camera"]["active"], false);
    // Stopping is never refused.
    ok_json(&call(&mut s, "command_run", json!({"id": "vcam.stop"})));
    // Streaming permission does not cover the virtual camera.
    let mut s = headless_with(ServerOptions { allow_streaming: true, ..Default::default() });
    assert_eq!(error_text(&call(&mut s, "command_run", json!({"id": "vcam.start"}))), VIRTUAL_CAMERA_REFUSED);
    // Allowed, the call reaches the studio, which reports why it can't start the camera here.
    let mut s = headless_with(ServerOptions { allow_virtual_camera: true, ..Default::default() });
    for id in ["vcam.start", "vcam.toggle"] {
        let reply = call(&mut s, "command_run", json!({"id": id}));
        if reply["result"]["isError"] == true {
            assert!(!error_text(&reply).contains("--allow-virtual-camera"), "{id}: {reply}");
        }
        ok_json(&call(&mut s, "command_run", json!({"id": "vcam.stop"})));
    }
}

#[test]
fn only_starting_the_virtual_camera_needs_permission() {
    use studiocraft_engine::Command;
    assert!(starts_virtual_camera(&Command::VirtualCameraStart {}, false));
    assert!(starts_virtual_camera(&Command::VirtualCameraStart {}, true));
    assert!(starts_virtual_camera(&Command::VirtualCameraToggle {}, false));
    // A toggle of a running camera stops it, and a stop never starts it.
    assert!(!starts_virtual_camera(&Command::VirtualCameraToggle {}, true));
    assert!(!starts_virtual_camera(&Command::VirtualCameraStop {}, false));
    assert!(!starts_virtual_camera(&Command::VirtualCameraStop {}, true));
    assert!(!starts_virtual_camera(&Command::StreamStart {}, false));
}

#[test]
fn describe_names_the_roots_and_the_streaming_permission() {
    let dir = temp_dir("describe");
    let h = Headless::with_options(None, ServerOptions { roots: Some(Roots::new(std::slice::from_ref(&dir), &[]).unwrap()), ..Default::default() })
        .unwrap();
    let text = h.describe();
    assert!(text.starts_with("headless") && text.contains("read roots") && text.contains("write roots none"), "{text}");
    assert!(text.contains("streaming is off") && text.ends_with("the virtual camera is off"), "{text}");
    let h = Headless::with_options(None, ServerOptions { allow_streaming: true, ..Default::default() }).unwrap();
    assert!(h.describe().ends_with("streaming is allowed; the virtual camera is off"), "{}", h.describe());
    let h = Headless::with_options(None, ServerOptions { allow_virtual_camera: true, ..Default::default() }).unwrap();
    assert!(h.describe().ends_with("streaming is off; the virtual camera is allowed"), "{}", h.describe());
    let _ = std::fs::remove_dir_all(&dir);
}

/// `in`, `out` and `outside` folders, with a scene collection file in `in` and in `outside`.
fn root_folders(tag: &str) -> std::path::PathBuf {
    let dir = temp_dir(tag);
    for d in ["in", "out", "outside"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    let mut s = server();
    ok_json(&call(&mut s, "scene_add", json!({"name": "Saved"})));
    for d in ["in", "outside"] {
        ok_json(&call(&mut s, "collection_save", json!({"path": text_of(&dir.join(d).join("show.json"))})));
    }
    dir
}

#[test]
fn collection_open_is_held_to_the_read_roots() {
    let dir = root_folders("open-roots");
    let mut s = confined(&[dir.join("in")], &[dir.join("out")]);
    let text = error_text(&call(&mut s, "collection_open", json!({"path": text_of(&dir.join("outside/show.json"))})));
    assert!(text.contains("outside the read roots"), "{text}");
    let escape = dir.join("in").join("..").join("outside").join("show.json");
    let text = error_text(&call(&mut s, "collection_open", json!({"path": text_of(&escape)})));
    assert!(text.contains("outside the read roots"), "{text}");
    let below_missing = dir.join("in").join("none").join("..").join("..").join("outside").join("show.json");
    let text = error_text(&call(&mut s, "collection_open", json!({"path": text_of(&below_missing)})));
    assert!(text.contains("does not exist"), "{text}");
    // A file in the write root can't be read either.
    std::fs::copy(dir.join("in/show.json"), dir.join("out/show.json")).unwrap();
    error_text(&call(&mut s, "collection_open", json!({"path": text_of(&dir.join("out/show.json"))})));
    assert!(!scene_names(&mut s).contains(&"Saved".to_owned()), "nothing was opened");
    ok_json(&call(&mut s, "collection_open", json!({"path": text_of(&dir.join("in/show.json"))})));
    assert!(scene_names(&mut s).contains(&"Saved".to_owned()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn collection_save_is_held_to_the_write_roots() {
    let dir = root_folders("save-roots");
    let mut s = confined(&[dir.join("in")], &[dir.join("out")]);
    for path in [dir.join("outside/new.json"), dir.join("in/new.json"), dir.join("out").join("..").join("outside").join("new.json")] {
        let text = error_text(&call(&mut s, "collection_save", json!({"path": text_of(&path)})));
        assert!(text.contains("outside the write roots"), "{text}");
        assert!(!path.exists(), "{}", path.display());
    }
    ok_json(&call(&mut s, "collection_save", json!({"path": text_of(&dir.join("out/new.json"))})));
    assert!(dir.join("out/new.json").is_file());
    // Without a write root nothing is written.
    let mut s = confined(&[dir.join("in")], &[]);
    let text = error_text(&call(&mut s, "collection_save", json!({"path": text_of(&dir.join("out/other.json"))})));
    assert!(text.contains("--write-root"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn source_files_are_held_to_the_read_roots() {
    let dir = root_folders("source-roots");
    std::fs::write(dir.join("in/logo.png"), b"not a picture").unwrap();
    std::fs::write(dir.join("outside/logo.png"), b"not a picture").unwrap();
    let mut s = confined(&[dir.join("in")], &[dir.join("out")]);
    let before = source_count(&mut s);
    let outside = text_of(&dir.join("outside/logo.png"));
    let text = error_text(&call(&mut s, "source_add", json!({"kind": "image", "settings": {"file": outside}})));
    assert!(text.contains("outside the read roots"), "{text}");
    let text = error_text(&call(&mut s, "command_run", json!({"id": "source.add", "params": {"kind": "media", "settings": {"file": outside}}})));
    assert!(text.contains("outside the read roots"), "{text}");
    let escape = text_of(&dir.join("in").join("..").join("outside").join("logo.png"));
    error_text(&call(&mut s, "command_batch", json!({"steps": [{"id": "source.add", "params": {"kind": "image", "settings": {"file": escape}}}]})));
    assert_eq!(source_count(&mut s), before, "nothing was added");
    // A file inside the root is fine, and so is a source without a file.
    let inside = text_of(&dir.join("in/logo.png"));
    ok_json(&call(&mut s, "source_add", json!({"kind": "image", "name": "Logo", "settings": {"file": inside}})));
    ok_json(&call(&mut s, "source_add", json!({"kind": "color", "name": "Back"})));
    assert_eq!(source_count(&mut s), before + 2);
    // Changing the file later is held to the roots too.
    let text =
        error_text(&call(&mut s, "command_run", json!({"id": "source.settings", "params": {"source": "Logo", "settings": {"file": outside}}})));
    assert!(text.contains("outside the read roots"), "{text}");
    let doc = ok_json(&call(&mut s, "doc_inspect", json!({"detail": "full"})));
    let logo = doc["collection"]["sources"].as_array().unwrap().iter().find(|x| x["name"] == "Logo").cloned().unwrap();
    assert_eq!(logo["settings"]["file"].as_str(), Some(resolved_text(&dir.join("in/logo.png")).as_str()), "{logo}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `p` with its links followed, as the roots store a path they checked.
fn resolved_text(p: &std::path::Path) -> String {
    text_of(&crate::roots::shown(&std::fs::canonicalize(p).unwrap()))
}

#[test]
fn a_source_file_is_set_to_the_path_the_roots_checked() {
    let dir = root_folders("resolved-roots");
    std::fs::create_dir_all(dir.join("in/sub")).unwrap();
    std::fs::write(dir.join("in/logo.png"), b"not a picture").unwrap();
    let mut s = confined(&[dir.join("in")], &[dir.join("out")]);
    let roundabout = text_of(&dir.join("in").join("sub").join("..").join("logo.png"));
    ok_json(&call(&mut s, "source_add", json!({"kind": "image", "name": "Logo", "settings": {"file": roundabout}})));
    let logo_file = |s: &mut Server| {
        let doc = ok_json(&call(s, "doc_inspect", json!({"detail": "full"})));
        let logo = doc["collection"]["sources"].as_array().unwrap().iter().find(|x| x["name"] == "Logo").cloned().unwrap();
        logo["settings"]["file"].as_str().map(str::to_owned)
    };
    let want = resolved_text(&dir.join("in/logo.png"));
    assert_eq!(logo_file(&mut s).as_deref(), Some(want.as_str()));
    // A collection opened from a file is set to the checked paths too.
    let mut free = server();
    ok_json(&call(&mut free, "source_add", json!({"kind": "image", "name": "Logo", "settings": {"file": roundabout}})));
    ok_json(&call(&mut free, "collection_save", json!({"path": text_of(&dir.join("in/roundabout.json"))})));
    ok_json(&call(&mut s, "collection_open", json!({"path": text_of(&dir.join("in/roundabout.json"))})));
    assert_eq!(logo_file(&mut s).as_deref(), Some(want.as_str()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(windows)]
#[test]
fn a_checked_path_is_stored_only_when_its_text_names_the_same_path() {
    use crate::headless::setting_text;
    use crate::roots::Access;
    let dir = root_folders("stored-text");
    std::fs::write(dir.join("in/logo.png"), b"not a picture").unwrap();
    let roots = Roots::new(&[dir.join("in")], &[dir.join("out")]).unwrap();
    let logo = std::fs::canonicalize(dir.join("in/logo.png")).unwrap();
    assert_eq!(setting_text(&roots, &logo, Access::Read).unwrap(), resolved_text(&dir.join("in/logo.png")));
    // Without `\\?\`, Windows drops the dot that ends this name and reads logo.png instead.
    let dotted = std::path::PathBuf::from(format!("{}.", logo.display()));
    std::fs::write(&dotted, b"another file").unwrap();
    let e = setting_text(&roots, &dotted, Access::Read).unwrap_err();
    assert!(e.to_string().contains("ends in a dot"), "{e}");
    let _ = std::fs::remove_file(&dotted);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_collection_naming_files_outside_the_read_roots_is_not_opened() {
    let dir = root_folders("collection-files");
    std::fs::write(dir.join("outside/logo.png"), b"not a picture").unwrap();
    let mut free = server();
    ok_json(&call(&mut free, "source_add", json!({"kind": "image", "name": "Logo", "settings": {"file": text_of(&dir.join("outside/logo.png"))}})));
    ok_json(&call(&mut free, "scene_add", json!({"name": "Leaky"})));
    ok_json(&call(&mut free, "collection_save", json!({"path": text_of(&dir.join("in/leaky.json"))})));
    let mut s = confined(&[dir.join("in")], &[]);
    let text = error_text(&call(&mut s, "collection_open", json!({"path": text_of(&dir.join("in/leaky.json"))})));
    assert!(text.contains("logo.png") && text.contains("outside the read roots"), "{text}");
    assert!(!scene_names(&mut s).contains(&"Leaky".to_owned()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn record_start_is_held_to_the_write_roots() {
    let dir = root_folders("record-roots");
    let roots = Roots::new(&[dir.join("in")], &[dir.join("out")]).unwrap();
    let mut h = Headless::with_options(None, ServerOptions { roots: Some(roots), ..Default::default() }).unwrap();
    let mut profile = h.studio().profile().clone();
    profile.output.folder = text_of(&dir.join("outside"));
    h.studio_mut().set_profile(profile).unwrap();
    let mut s = Server::new(Box::new(h)).unwrap();
    for (tool, args) in [("record_start", json!({})), ("command_run", json!({"id": "record.toggle"}))] {
        let text = error_text(&call(&mut s, tool, args));
        assert!(text.contains("outside the write roots"), "{tool}: {text}");
    }
    assert_eq!(outputs(&mut s)["recording"]["active"], false);
    // Inside the write root the call reaches the studio, which has no graphics device here.
    let mut h =
        Headless::with_options(None, ServerOptions { roots: Some(Roots::new(&[], &[dir.join("out")]).unwrap()), ..Default::default() }).unwrap();
    let mut profile = h.studio().profile().clone();
    profile.output.folder = text_of(&dir.join("out"));
    h.studio_mut().set_profile(profile).unwrap();
    let mut s = Server::new(Box::new(h)).unwrap();
    let text = error_text(&call(&mut s, "record_start", json!({})));
    assert!(!text.contains("write roots"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn replay_tools_report_the_replay_buffer() {
    let mut s = server();
    let state = outputs(&mut s);
    assert_eq!(state["replay"]["active"], false, "{state}");
    assert_eq!(state["replay"]["saving"], 0, "{state}");
    assert_eq!(ok_json(&call(&mut s, "replay_stop", json!({})))["replay"]["active"], false);
    let text = error_text(&call(&mut s, "replay_save", json!({})));
    assert_eq!(text, StudioError::Output("the replay buffer is not running; start it first".into()).to_string());
    // Without a graphics device the replay buffer does not start.
    let text = error_text(&call(&mut s, "replay_start", json!({})));
    assert_eq!(text, StudioError::Output("nothing can be recorded or streamed without the graphics device".into()).to_string());
    assert_eq!(outputs(&mut s)["replay"]["active"], false);
}

#[test]
fn speech_models_are_held_to_the_roots() {
    let dir = root_folders("speech-roots");
    let roots = Roots::new(&[dir.join("in")], &[dir.join("out")]).unwrap();
    let mut h = Headless::with_options(None, ServerOptions { roots: Some(roots), ..Default::default() }).unwrap();
    h.studio_mut().set_models_dir(dir.join("outside"));
    let mut s = Server::new(Box::new(h)).unwrap();
    let text = error_text(&call(&mut s, "command_run", json!({"id": "captions.download", "params": {"model": "whisper-tiny"}})));
    assert!(text.contains("outside the write roots"), "{text}");
    assert!(!dir.join("outside").join("whisper-tiny").exists(), "nothing was downloaded");
    for id in ["captions.start", "captions.toggle"] {
        let text = error_text(&call(&mut s, "command_run", json!({"id": id, "params": {}})));
        assert!(text.contains("outside the read roots"), "{id}: {text}");
    }
    // The status does not look at model files outside the read roots.
    let status = ok_json(&call(&mut s, "command_run", json!({"id": "captions.status", "params": {}})));
    let rows = status["models"].as_array().unwrap();
    assert!(!rows.is_empty() && rows.iter().all(|m| m["downloaded"].is_null()), "{status}");
    let roots = Roots::new(&[dir.join("outside")], &[]).unwrap();
    let mut h = Headless::with_options(None, ServerOptions { roots: Some(roots), ..Default::default() }).unwrap();
    h.studio_mut().set_models_dir(dir.join("outside"));
    let mut s = Server::new(Box::new(h)).unwrap();
    let status = ok_json(&call(&mut s, "command_run", json!({"id": "captions.status", "params": {}})));
    assert!(status["models"].as_array().unwrap().iter().all(|m| m["downloaded"] == false), "{status}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn face_tracking_models_are_held_to_the_roots() {
    let dir = root_folders("face-model-roots");
    std::fs::write(dir.join("in").join("mine.task"), b"abc").unwrap();
    std::fs::write(dir.join("outside").join("mine.task"), b"abc").unwrap();
    let roots = Roots::new(&[dir.join("in")], &[dir.join("out")]).unwrap();
    let mut h = Headless::with_options(None, ServerOptions { roots: Some(roots.clone()), ..Default::default() }).unwrap();
    h.studio_mut().set_models_dir(dir.join("outside"));
    let mut s = Server::new(Box::new(h)).unwrap();
    let text = error_text(&call(&mut s, "command_run", json!({"id": "avatar.model_download", "params": {}})));
    assert!(text.contains("outside the write roots"), "{text}");
    assert!(!dir.join("outside").join("face-landmarker").exists(), "nothing was downloaded");
    let install =
        |s: &mut Server, file: &std::path::Path| call(s, "command_run", json!({"id": "avatar.model_install", "params": {"path": text_of(file)}}));
    let text = error_text(&install(&mut s, &dir.join("outside").join("mine.task")));
    assert!(text.contains("outside the read roots"), "{text}");
    let text = error_text(&install(&mut s, &dir.join("in").join("mine.task")));
    assert!(text.contains("outside the write roots"), "{text}");
    // The status does not look at model files outside the read roots.
    let status = ok_json(&call(&mut s, "command_run", json!({"id": "avatar.models", "params": {}})));
    let rows = status["models"].as_array().unwrap();
    assert!(!rows.is_empty() && rows.iter().all(|m| m["installed"].is_null()), "{status}");
    // With the models folder inside the write roots, the file inside the read roots reaches the
    // studio, which checks its size.
    let mut h = Headless::with_options(None, ServerOptions { roots: Some(roots), ..Default::default() }).unwrap();
    h.studio_mut().set_models_dir(dir.join("out").join("models"));
    let mut s = Server::new(Box::new(h)).unwrap();
    let text = error_text(&install(&mut s, &dir.join("in").join("mine.task")));
    assert!(text.contains("is 3 bytes"), "{text}");
    assert!(!dir.join("out").join("models").join("face-landmarker").exists(), "nothing was installed");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn a_linked_speech_model_folder_is_held_to_the_roots() {
    let dir = root_folders("speech-link-roots");
    let target = dir.join("outside").join("linked");
    std::fs::create_dir_all(&target).unwrap();
    // `captions.toggle` names no model, so it reads the default one.
    for root in ["in", "out"] {
        std::fs::create_dir_all(dir.join(root).join("models")).unwrap();
        for model in ["whisper-tiny", "whisper-base"] {
            std::os::unix::fs::symlink(&target, dir.join(root).join("models").join(model)).unwrap();
        }
    }
    let roots = Roots::new(&[dir.join("in")], &[dir.join("out")]).unwrap();
    let mut h = Headless::with_options(None, ServerOptions { roots: Some(roots.clone()), ..Default::default() }).unwrap();
    h.studio_mut().set_models_dir(dir.join("out").join("models"));
    let mut s = Server::new(Box::new(h)).unwrap();
    let text = error_text(&call(&mut s, "command_run", json!({"id": "captions.download", "params": {"model": "whisper-tiny"}})));
    assert!(text.contains("outside the write roots"), "{text}");
    assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0, "nothing was written through the link");
    let mut h = Headless::with_options(None, ServerOptions { roots: Some(roots), ..Default::default() }).unwrap();
    h.studio_mut().set_models_dir(dir.join("in").join("models"));
    let mut s = Server::new(Box::new(h)).unwrap();
    for id in ["captions.start", "captions.toggle"] {
        let params = if id == "captions.start" { json!({"model": "whisper-tiny"}) } else { json!({}) };
        let text = error_text(&call(&mut s, "command_run", json!({"id": id, "params": params})));
        assert!(text.contains("outside the read roots"), "{id}: {text}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn replay_save_is_held_to_the_write_roots() {
    let dir = root_folders("replay-roots");
    let roots = Roots::new(&[dir.join("in")], &[dir.join("out")]).unwrap();
    let mut h = Headless::with_options(None, ServerOptions { roots: Some(roots), ..Default::default() }).unwrap();
    let mut profile = h.studio().profile().clone();
    profile.output.folder = text_of(&dir.join("outside"));
    h.studio_mut().set_profile(profile).unwrap();
    let mut s = Server::new(Box::new(h)).unwrap();
    for (tool, args) in [("replay_save", json!({})), ("command_run", json!({"id": "replay.save"}))] {
        let text = error_text(&call(&mut s, tool, args));
        assert!(text.contains("outside the write roots"), "{tool}: {text}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn commands_that_write_to_the_recording_folder_use_the_folder_the_roots_checked() {
    let dir = root_folders("recording-held");
    std::fs::create_dir_all(dir.join("out").join("sub")).unwrap();
    let checked = text_of(&crate::roots::shown(&std::fs::canonicalize(dir.join("out")).unwrap()));
    let given = text_of(&dir.join("out").join("sub").join(".."));
    for id in ["record.start", "record.toggle", "replay.save", "stream.start", "stream.toggle"] {
        let roots = Roots::new(&[], &[dir.join("out")]).unwrap();
        let mut h = Headless::with_options(None, ServerOptions { allow_streaming: true, roots: Some(roots), ..Default::default() }).unwrap();
        let mut profile = h.studio().profile().clone();
        profile.output.folder = given.clone();
        profile.audio_tracks.enabled = true;
        profile.audio_tracks.when = studiocraft_model::AudioTracksWhen::Either;
        h.studio_mut().set_profile(profile).unwrap();
        // Without a graphics device the command itself fails; the setting it ran with is kept.
        let _ = h.call("engine.execute", json!({"command": id, "params": {}}));
        assert_eq!(h.studio().profile().output.folder, checked, "{id}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn output_window(method: &str) -> Value {
    match method {
        "document.inspect" => json!({
            "recording": {"active": true, "status": "running", "target": "/videos/a.mkv", "seconds": 1.5},
            "streaming": {"active": false},
        }),
        _ => json!({}),
    }
}

#[test]
fn bridge_output_tools_run_the_engine_commands_and_report_the_state() {
    let (mut s, seen) = fake_window(output_window);
    let reply = ok_json(&call(&mut s, "record_start", json!({})));
    assert_eq!(reply, json!({"recording": output_window("document.inspect")["recording"]}));
    let sent = seen.lock().unwrap().clone();
    assert_eq!(sent[0], ("engine.execute".to_owned(), json!({"command": "record.start", "params": {}})));
    assert_eq!(sent[1].0, "document.inspect");
    // The app streams as its menu item does; the server's own permission is for the headless studio.
    ok_json(&call(&mut s, "stream_start", json!({})));
    assert!(seen.lock().unwrap().iter().any(|(m, p)| m == "engine.execute" && p["command"] == "stream.start"));
    let state = ok_json(&call(&mut s, "output_status", json!({})));
    assert_eq!((state["recording"]["active"].as_bool(), state["streaming"]["active"].as_bool()), (Some(true), Some(false)), "{state}");
    assert_eq!(last_request(&seen).0, "document.inspect");
}
