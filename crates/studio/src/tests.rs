use std::sync::{Arc, RwLock};
use std::time::Duration;

use serde_json::json;
use studiocraft_model::{Profile, SceneCollection};
use studiocraft_render::Gpu;

use super::*;

fn studio_with(gpu: Option<Gpu>, collection: SceneCollection, profile: Profile) -> Studio {
    let ffmpeg: FfmpegSetting = Arc::new(RwLock::new(String::new()));
    let captions = Arc::new(CaptionBoard::new());
    let registry = Arc::new(builtin_registry(&ffmpeg, &captions).unwrap());
    Studio::new(gpu, collection, profile, registry, ffmpeg, captions)
}

/// One device for every test in this binary; opening many devices at once crashes some drivers.
fn shared_gpu() -> Option<Gpu> {
    static GPU: std::sync::OnceLock<Option<Gpu>> = std::sync::OnceLock::new();
    GPU.get_or_init(|| Gpu::headless().ok()).clone()
}

/// A studio without audio devices or a graphics device.
pub(crate) fn headless() -> Studio {
    studio_with(None, SceneCollection::new("Test", "Scene"), Profile::default())
}

#[test]
fn the_default_collection_hears_desktop_audio_and_the_microphone() {
    let c = default_collection("Mine");
    assert_eq!(c.scenes.len(), 1);
    assert_eq!(c.global_audio.len(), 2);
    let kinds: Vec<_> = c.sources.iter().map(|s| s.kind.as_str()).collect();
    assert_eq!(kinds, ["audio_output", "audio_input"]);
}

#[test]
fn every_builtin_plugin_registers() {
    let ffmpeg: FfmpegSetting = Arc::new(RwLock::new(String::new()));
    let reg = builtin_registry(&ffmpeg, &Arc::new(CaptionBoard::new())).unwrap();
    for t in ["fade", "cut", "fade_color", "swipe"] {
        assert!(reg.transition(t).is_ok(), "{t}");
    }
    for s in ["color", "image", "text", "media", "display_capture", "window_capture", "audio_input", "audio_output"] {
        assert!(reg.source(s).is_ok(), "{s}");
    }
    for o in ["file", "rtmp"] {
        assert!(reg.output(o).is_ok(), "{o}");
    }
}

#[test]
fn switching_scenes_runs_the_transition() {
    let mut s = headless();
    assert!(s.transition_progress().is_none());
    s.run("scene.add", &json!({"name": "Second"})).unwrap();
    assert!(s.transition_progress().is_some(), "a new scene goes on the program");
    play_transition(&mut s, Duration::from_millis(350));
    s.tick();
    assert!(s.transition_progress().is_none());
    s.run("scene.select", &json!({"scene": "Scene"})).unwrap();
    let p = s.transition_progress().expect("a fade runs");
    assert!((0.0..=1.0).contains(&p));
    assert_eq!(s.state_json()["transitioning"], json!(true));
    play_transition(&mut s, Duration::from_millis(350));
    s.tick();
    assert!(s.transition_progress().is_none(), "the 300 ms fade has ended");
}

#[test]
fn safe_mode_starts_no_source_until_it_is_left() {
    let mut normal = headless();
    normal.run("source.add", &json!({"kind": "color", "name": "Card"})).unwrap();
    let collection = normal.collection().clone();
    let want = collection.sources.len();
    assert!(want > 0);
    drop(normal);

    let ffmpeg: FfmpegSetting = Arc::new(RwLock::new(String::new()));
    let captions = Arc::new(CaptionBoard::new());
    let registry = Arc::new(builtin_registry(&ffmpeg, &captions).unwrap());
    let mut s = Studio::new_in_safe_mode(None, collection, Profile::default(), registry, ffmpeg, captions);
    assert!(s.safe_mode());
    assert_eq!(s.sources.len(), 0, "no source of the opened collection runs");
    // The collection can still be edited, and a new source does not start either.
    s.run("source.add", &json!({"kind": "color", "name": "Second"})).unwrap();
    s.tick();
    assert_eq!(s.sources.len(), 0);
    assert_eq!(s.collection().sources.len(), want + 1);
    // The pause screen's picture or video is a source too.
    assert!(s.run("pause.start", &json!({"countdown_s": 0})).is_err());

    s.leave_safe_mode();
    assert!(!s.safe_mode());
    assert_eq!(s.sources.len(), want + 1, "every source starts when Safe Mode is left");
    // Leaving again changes nothing.
    s.leave_safe_mode();
    assert_eq!(s.sources.len(), want + 1);
    s.run("pause.start", &json!({"countdown_s": 0})).unwrap();
}

#[test]
fn a_cut_switches_at_once() {
    let mut s = headless();
    s.run("transition.set", &json!({"kind": "cut"})).unwrap();
    s.run("scene.add", &json!({"name": "Second"})).unwrap();
    s.run("scene.select", &json!({"scene": "Second"})).unwrap();
    assert!(s.transition_progress().is_none());
}

mod scene_thumbnails {
    use std::sync::atomic::Ordering::SeqCst;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    use super::*;

    /// The source ids each requested scene picture draws, bottom to top, in slot order.
    fn drawn(s: &Studio) -> Vec<Vec<u64>> {
        s.thumbnail_request().map(|r| r.scenes.iter().map(|d| d.items.iter().map(|i| i.source.0).collect()).collect()).unwrap_or_default()
    }

    #[test]
    fn the_named_scenes_are_drawn_in_order_until_none_is_named() {
        let mut s = headless();
        let (out, _) = s.run("source.add", &json!({"kind": "color", "name": "Card"})).unwrap();
        let card = out["source"].as_u64().unwrap_or_else(|| panic!("{out}"));
        s.run("scene.add", &json!({"name": "Break"})).unwrap();
        s.tick();
        let first = s.collection().scene_by_name("Scene").map(|c| c.id).unwrap();
        let brk = s.collection().scene_by_name("Break").map(|c| c.id).unwrap();
        assert!(s.thumbnail_request().is_none(), "no picture is drawn before one is asked for");
        assert!(s.thumbnail_scenes().is_empty());

        let (out, _) = s.run("scene.thumbnails", &json!({"scenes": ["Break", "Scene"]})).unwrap();
        assert_eq!(out, json!({"scenes": [brk, first], "fps": 2.0}));
        assert_eq!(s.thumbnail_scenes(), [brk, first]);
        assert_eq!(drawn(&s), [vec![], vec![card]]);
        let request = s.thumbnail_request().unwrap();
        assert_eq!((request.fps, request.size), (2.0, (256, 144)));
        assert_eq!(request.keys, [1, 2], "each slot has a key of its own");
        // A reordered list keeps each scene's key, so only the slots matter to the compositor.
        s.run("scene.thumbnails", &json!({"scenes": ["Scene", "Break"]})).unwrap();
        assert_eq!(s.thumbnail_request().map(|r| r.keys), Some(vec![2, 1]));
        s.run("scene.thumbnails", &json!({"scenes": ["Break", "Scene"]})).unwrap();
        assert!(s.thumbnail_views().is_none(), "nothing is drawn without a graphics device");

        // A refused call keeps the last list.
        assert!(s.run("scene.thumbnails", &json!({"scenes": ["Nope"]})).is_err());
        assert!(s.run("scene.thumbnails", &json!({"scenes": [first], "fps": 5})).is_err());
        assert_eq!(s.thumbnail_scenes(), [brk, first]);

        // A scene's change reaches its picture, and the rate is the one asked for.
        s.run("source.add", &json!({"kind": "color", "name": "Logo", "scene": "Break"})).unwrap();
        s.run("scene.thumbnails", &json!({"scenes": ["Break", "Scene"], "fps": 4})).unwrap();
        assert_eq!(drawn(&s)[0].len(), 1);
        assert_eq!(s.thumbnail_request().map(|r| r.fps), Some(4.0));

        // A removed scene leaves the list, and the pictures stop when none is left.
        let undo = s.engine.undo_label();
        s.run("scene.remove", &json!({"scene": "Break"})).unwrap();
        s.tick();
        assert_eq!(s.thumbnail_scenes(), [first]);
        assert_eq!(drawn(&s), [vec![card]]);
        assert_ne!(s.engine.undo_label(), undo);
        let undo = s.engine.undo_label();
        let (out, _) = s.run("scene.thumbnails", &json!({"scenes": []})).unwrap();
        assert_eq!(out, json!({"scenes": [], "fps": null}));
        assert!(s.thumbnail_request().is_none());
        assert_eq!(s.engine.undo_label(), undo, "no undo step");
        s.run("scene.add", &json!({"name": "Only"})).unwrap();
        s.run("scene.thumbnails", &json!({"scenes": ["Only"]})).unwrap();
        s.run("scene.remove", &json!({"scene": "Only"})).unwrap();
        s.tick();
        assert!(s.thumbnail_scenes().is_empty());
        assert!(s.thumbnail_request().is_none());

        // Another collection's scene ids can match these, so its scenes are not drawn.
        s.run("scene.thumbnails", &json!({"scenes": [first]})).unwrap();
        let old_key = s.thumbnail_request().map(|r| r.keys);
        s.load_collection(SceneCollection::new("Other", "Scene"));
        assert!(s.collection().scene(first).is_some(), "the new collection has a scene with the same id");
        assert!(s.thumbnail_scenes().is_empty());
        assert!(s.thumbnail_request().is_none());
        // Asked for again, its slot gets a new key, so the compositor draws it at once.
        s.run("scene.thumbnails", &json!({"scenes": [first]})).unwrap();
        let new_key = s.thumbnail_request().map(|r| r.keys);
        assert!(new_key.is_some() && new_key != old_key, "{old_key:?} {new_key:?}");
    }

    #[test]
    fn the_compositor_hears_of_scene_pictures_only_while_some_are_shown() {
        let mut s = studio_with(Some(noop_gpu()), SceneCollection::new("Test", "Scene"), small_profile());
        let sent = |s: &Studio| s.video.as_ref().map(|v| v.thumbnails_sent.clone());
        let sends = |s: &Studio| s.video.as_ref().map_or(0, |v| v.thumbnail_sends);
        assert!(matches!(sent(&s), Some(None)), "the compositor runs and draws no scene picture");
        // A list view asks for no pictures, so collection changes send the compositor nothing.
        s.run("source.add", &json!({"kind": "color", "name": "Card"})).unwrap();
        s.tick();
        assert!(matches!(sent(&s), Some(None)));
        assert_eq!(sends(&s), 0);

        s.run("scene.thumbnails", &json!({"scenes": ["Scene"]})).unwrap();
        let first = sent(&s).flatten().expect("the pictures are asked for");
        assert_eq!((first.scenes.len(), first.scenes[0].items.len(), first.fps), (1, 1, 2.0));
        assert_eq!(sends(&s), 1);
        // The same list again sends nothing new.
        s.run("scene.thumbnails", &json!({"scenes": ["Scene"]})).unwrap();
        assert!(sent(&s).flatten().is_some_and(|r| Arc::ptr_eq(&r, &first)));
        assert_eq!(sends(&s), 1);
        // A change to a drawn scene sends the scene as it is now.
        s.run("source.add", &json!({"kind": "color", "name": "Logo"})).unwrap();
        s.tick();
        assert!(sent(&s).flatten().is_some_and(|r| r.scenes[0].items.len() == 2));
        let before = sends(&s);
        s.run("scene.thumbnails", &json!({"scenes": []})).unwrap();
        assert!(matches!(sent(&s), Some(None)), "an empty list stops the pictures");
        assert_eq!(sends(&s), before + 1, "the stop is sent once");
        assert!(s.thumbnail_views().is_none());
        // After the stop, changes send nothing again.
        s.run("source.add", &json!({"kind": "color", "name": "Third"})).unwrap();
        s.tick();
        assert_eq!(sends(&s), before + 1);

        // Textures with fewer slots than the list has scenes are withheld until new ones arrive.
        let mut comp = Compositor::new(noop_gpu(), 32, 18).unwrap();
        let one_slot = ThumbnailRequest { scenes: vec![studiocraft_render::SceneDesc::default()], ..ThumbnailRequest::default() };
        comp.set_thumbnails(Some(Arc::new(one_slot)));
        let one = comp.thumbnail_views().expect("the request makes one slot");
        assert_eq!(one.slots.len(), 1);
        s.run("scene.thumbnails", &json!({"scenes": ["Scene"]})).unwrap();
        if let Some(v) = &mut s.video {
            v.thumbnail_views = Some(Arc::clone(&one));
        }
        assert!(s.thumbnail_views().is_some_and(|v| Arc::ptr_eq(&v, &one)));
        s.run("scene.add", &json!({"name": "Two"})).unwrap();
        s.run("scene.thumbnails", &json!({"scenes": ["Scene", "Two"]})).unwrap();
        assert!(s.thumbnail_views().is_none(), "one slot for two scenes");
        s.run("scene.thumbnails", &json!({"scenes": ["Two"]})).unwrap();
        assert!(s.thumbnail_views().is_some());
    }

    /// What a [`Later`] filter's work comes to at its next poll: its pass, or an error.
    type Outcome = Arc<std::sync::Mutex<Option<Result<(), String>>>>;

    /// A video filter whose pass appears once the test finishes its work, as a filter that reads a
    /// file on a thread of its own does. It counts the settings it takes, and is busy from when the
    /// test sets `busy` until a poll takes the outcome.
    struct Later {
        outcome: Outcome,
        updates: Arc<AtomicUsize>,
        busy: Arc<AtomicBool>,
    }
    impl studiocraft_plugin::Plugin for Later {
        fn id(&self) -> &'static str {
            "test_later"
        }
        fn name(&self) -> &'static str {
            "Later"
        }
        fn schema(&self) -> studiocraft_plugin::SettingsSchema {
            studiocraft_plugin::SettingsSchema::new(vec![])
        }
    }
    impl studiocraft_plugin::Filter for Later {
        fn target(&self) -> studiocraft_plugin::FilterTarget {
            studiocraft_plugin::FilterTarget::Video
        }
        fn create(&self, _: &Settings) -> Result<Box<dyn studiocraft_plugin::FilterInstance>, PluginError> {
            self.updates.fetch_add(1, SeqCst);
            Ok(Box::new(LaterInstance {
                outcome: Arc::clone(&self.outcome),
                updates: Arc::clone(&self.updates),
                busy: Arc::clone(&self.busy),
                ready: false,
            }))
        }
    }
    struct LaterInstance {
        outcome: Outcome,
        updates: Arc<AtomicUsize>,
        busy: Arc<AtomicBool>,
        ready: bool,
    }
    impl studiocraft_plugin::FilterInstance for LaterInstance {
        fn update(&mut self, _: &Settings) -> Result<(), PluginError> {
            self.updates.fetch_add(1, SeqCst);
            Ok(())
        }
        fn poll(&mut self) -> Result<bool, PluginError> {
            let outcome = self.outcome.lock().unwrap().take();
            if outcome.is_some() {
                self.busy.store(false, SeqCst);
            }
            match outcome {
                None => Ok(false),
                Some(Ok(())) => {
                    self.ready = true;
                    Ok(true)
                }
                Some(Err(e)) => Err(PluginError::Failed(e)),
            }
        }
        fn busy(&self) -> bool {
            self.busy.load(SeqCst)
        }
        fn video_effect(&self) -> Option<studiocraft_plugin::VideoEffect> {
            let wgsl = "fn effect(color: vec4<f32>, uv: vec2<f32>, size: vec2<f32>, p0: vec4<f32>, p1: vec4<f32>) -> vec4<f32> { return color; }";
            self.ready.then(|| studiocraft_plugin::VideoEffect::new("test_later", wgsl, [0.0; studiocraft_plugin::VIDEO_EFFECT_PARAMS]))
        }
    }

    /// A studio that has the [`Later`] filter, with its outcome, its count of settings taken and
    /// its busy flag.
    fn later_studio() -> (Studio, Outcome, Arc<AtomicUsize>, Arc<AtomicBool>) {
        let ffmpeg: FfmpegSetting = Arc::new(RwLock::new(String::new()));
        let captions = Arc::new(CaptionBoard::new());
        let mut registry = builtin_registry(&ffmpeg, &captions).unwrap();
        let (outcome, updates, busy): (Outcome, Arc<AtomicUsize>, Arc<AtomicBool>) = Default::default();
        let later = Later { outcome: Arc::clone(&outcome), updates: Arc::clone(&updates), busy: Arc::clone(&busy) };
        registry.register_filter(Arc::new(later)).unwrap();
        let s = Studio::new(Some(noop_gpu()), SceneCollection::new("Test", "Scene"), small_profile(), Arc::new(registry), ffmpeg, captions);
        (s, outcome, updates, busy)
    }

    /// A video filter whose pass changes after work it did off the interface thread reaches the
    /// compositor at the next tick, without another change to the collection. Work that failed is
    /// reported, and the filter takes its settings again at the next sync.
    #[test]
    fn a_filter_pass_finished_off_the_interface_thread_is_drawn_at_the_next_tick() {
        let (mut s, outcome, updates, _) = later_studio();
        s.run("source.add", &json!({"kind": "color", "name": "Card"})).unwrap();
        s.run("filter.add", &json!({"source": "Card", "kind": "test_later"})).unwrap();
        s.run("scene.thumbnails", &json!({"scenes": ["Scene"]})).unwrap();
        s.tick();
        let passes = |s: &Studio| {
            let sent = s.video.as_ref().and_then(|v| v.thumbnails_sent.clone()).expect("the scene picture is asked for");
            sent.scenes[0].items.iter().map(|i| i.effects.len()).sum::<usize>()
        };
        let sends = |s: &Studio| s.video.as_ref().map_or(0, |v| v.thumbnail_sends);
        assert_eq!(passes(&s), 0, "the filter has no pass yet");
        let before = sends(&s);
        s.tick();
        assert_eq!(sends(&s), before, "nothing changed");

        *outcome.lock().unwrap() = Some(Ok(()));
        s.tick();
        assert_eq!(sends(&s), before + 1, "the new pass is sent at once");
        assert_eq!(passes(&s), 1);
        s.take_notices();

        let taken = updates.load(SeqCst);
        *outcome.lock().unwrap() = Some(Err("the picture cannot be read".into()));
        s.tick();
        assert_eq!(sends(&s), before + 1, "a failure leaves the pass as it was");
        let notices: Vec<String> = s.take_notices().iter().map(Notice::text).collect();
        assert!(notices.iter().any(|n| n == "Later: the picture cannot be read"), "{notices:?}");
        s.run("source.add", &json!({"kind": "color", "name": "Other"})).unwrap();
        s.tick();
        assert_eq!(updates.load(SeqCst), taken + 1, "the filter takes its settings again");
    }

    /// A picture taken while an enabled video filter of a shown source still reads its picture
    /// would show the filter as it was, so the view is not settled until a poll takes the work.
    #[test]
    fn a_view_waits_for_a_shown_source_s_filter_to_finish_its_work() {
        let (mut s, outcome, _, busy) = later_studio();
        let (out, _) = s.run("source.add", &json!({"kind": "color", "name": "Card"})).unwrap();
        let card = SourceId(out["source"].as_u64().unwrap_or_else(|| panic!("{out}")));
        let (out, _) = s.run("filter.add", &json!({"source": "Card", "kind": "test_later"})).unwrap();
        let filter = out["filter"].as_u64().unwrap_or_else(|| panic!("{out}"));
        s.tick();
        wait_shown(&s, card);
        assert!(s.view_settled(View::Program), "the card is shown and its filter has no work");

        busy.store(true, SeqCst);
        s.tick();
        assert!(!s.view_settled(View::Program), "the filter still reads its picture");
        let enable = |s: &mut Studio, enabled: bool| {
            s.run("filter.enable", &json!({"source": "Card", "filter": filter, "enabled": enabled})).unwrap();
            s.tick();
        };
        enable(&mut s, false);
        assert!(s.view_settled(View::Program), "a disabled filter is not drawn");
        enable(&mut s, true);
        assert!(!s.view_settled(View::Program));
        s.run("item.visible", &json!({"item": "Card", "visible": false})).unwrap();
        s.tick();
        assert!(s.view_settled(View::Program), "a hidden item is not drawn");
        s.run("item.visible", &json!({"item": "Card", "visible": true})).unwrap();
        s.tick();
        assert!(!s.view_settled(View::Program));

        *outcome.lock().unwrap() = Some(Ok(()));
        s.tick();
        assert!(s.view_settled(View::Program), "the tick took the picture");
    }

    /// The pause screen is drawn in place of the program scene, so a filter of the scene under it
    /// that still reads its file does not hold a picture of the program.
    #[test]
    fn a_paused_program_does_not_wait_for_a_filter_under_the_pause_screen() {
        let (mut s, _, _, busy) = later_studio();
        s.run("transition.set", &json!({"kind": "cut"})).unwrap();
        let (out, _) = s.run("source.add", &json!({"kind": "color", "name": "Card"})).unwrap();
        let card = SourceId(out["source"].as_u64().unwrap_or_else(|| panic!("{out}")));
        s.run("filter.add", &json!({"source": "Card", "kind": "test_later"})).unwrap();
        s.tick();
        wait_shown(&s, card);
        busy.store(true, SeqCst);
        s.tick();
        assert!(!s.view_settled(View::Program), "the filter still reads its picture");

        s.run("pause.start", &json!({"countdown_s": 0})).unwrap();
        s.tick();
        let Some(layers) = &s.pause_layers else { panic!("the pause screen runs") };
        layers.wait_background_shown();
        assert!(s.view_settled(View::Program), "the pause screen is drawn, not the scene under it");

        s.run("pause.stop", &json!({})).unwrap();
        s.tick();
        assert!(!s.view_settled(View::Program), "the scene is drawn again and its filter still reads");
    }
}

#[test]
fn session_events_list_scene_switches_pauses_and_resumes_in_order() {
    let mut s = headless();
    let first = s.collection().program_scene.0;
    assert_eq!(s.run("session.events", &json!({})).unwrap().0, json!({"events": [], "last": 0, "dropped": 0}));
    s.run("scene.add", &json!({"name": "Second"})).unwrap();
    let second = s.collection().program_scene.0;
    assert_ne!(first, second, "a new scene goes on the program");
    s.run("scene.select", &json!({"scene": "Second"})).unwrap();
    s.run("pause.start", &json!({"countdown_s": 0})).unwrap();
    s.run("scene.select", &json!({"scene": "Scene"})).unwrap();
    s.run("pause.extend", &json!({"seconds": 5})).unwrap();
    s.run("pause.stop", &json!({})).unwrap();
    s.run("studio.toggle", &json!({})).unwrap();
    s.run("scene.select", &json!({"scene": "Second"})).unwrap();
    s.run("studio.toggle", &json!({})).unwrap();
    let rev = s.engine().revision();
    let (v, _) = s.run("session.events", &json!({})).unwrap();
    assert_eq!(s.engine().revision(), rev, "reading the events changes nothing");
    let kinds: Vec<&str> = v["events"].as_array().map(|a| a.iter().filter_map(|e| e["kind"].as_str()).collect()).unwrap_or_default();
    // Selecting the scene the program already shows, adding time and choosing a preview scene in
    // studio mode are not switches.
    assert_eq!(kinds, ["scene", "pause", "scene", "resume"], "{v}");
    let e = &v["events"];
    assert_eq!(e[0]["from"], json!({"id": first, "name": "Scene"}));
    assert_eq!(e[0]["to"], json!({"id": second, "name": "Second"}));
    assert_eq!(e[2]["to"], json!({"id": first, "name": "Scene"}), "a switch under the pause screen is listed");
    assert_eq!(e[0]["recording_s"], Value::Null, "nothing was recorded");
    let seqs: Vec<u64> = e.as_array().map(|a| a.iter().filter_map(|e| e["seq"].as_u64()).collect()).unwrap_or_default();
    assert_eq!(seqs, [1, 2, 3, 4]);
    let times: Vec<u64> = e.as_array().map(|a| a.iter().filter_map(|e| e["time_ms"].as_u64()).collect()).unwrap_or_default();
    assert!(times.windows(2).all(|w| w[0] <= w[1]), "{times:?}");
    let (tail, _) = s.run("session.events", &json!({"since": 2})).unwrap();
    assert_eq!(tail["events"].as_array().map(Vec::len), Some(2));
    assert_eq!((tail["last"].clone(), tail["dropped"].clone()), (json!(4), json!(0)));
    // Removing the program scene switches to another one; the removed scene has no name left.
    s.run("scene.remove", &json!({"scene": "Scene"})).unwrap();
    let (v, _) = s.run("session.events", &json!({"since": 4})).unwrap();
    assert_eq!(v["events"][0]["from"], json!({"id": first, "name": null}), "{v}");
    assert_eq!(v["events"][0]["to"]["id"], json!(second));
    assert!(s.run("session.events", &json!({"since": -1})).is_err());
}

#[test]
fn studio_mode_quick_transitions_apply_to_one_switch() {
    let mut s = headless();
    s.run("scene.add", &json!({"name": "Second"})).unwrap();
    play_transition(&mut s, Duration::from_millis(350));
    s.tick();
    s.run("studio.toggle", &json!({})).unwrap();
    s.run("scene.select", &json!({"scene": "Scene"})).unwrap();
    assert!(s.transition_progress().is_none(), "studio mode: selecting changes the preview only");
    s.run("studio.transition", &json!({"kind": "cut"})).unwrap();
    assert!(s.transition_progress().is_none(), "a cut is instant");
    assert_eq!(s.collection().transition.kind, "fade", "the collection's transition stays");
    s.run("scene.select", &json!({"scene": "Second"})).unwrap();
    s.run("studio.transition", &json!({"ms": 1000})).unwrap();
    assert!(s.transition_progress().is_some(), "the collection's fade, for 1 s");
    let Some(t) = &s.transition else { panic!("the collection's fade runs") };
    assert_eq!(t.duration.0, tick_of(Duration::from_millis(1000)).0, "the requested 1 s, not the usual 300 ms");
}

#[test]
fn a_quick_transition_that_changes_nothing_is_dropped() {
    let mut s = headless();
    s.run("studio.toggle", &json!({})).unwrap();
    let revision = s.engine().revision();
    s.run("studio.transition", &json!({"kind": "cut", "ms": 50})).unwrap();
    assert_eq!(s.engine().revision(), revision, "the preview already shows the program");
    assert!(s.quick.is_none(), "the next switch uses the collection's transition");
}

#[test]
fn a_zero_duration_switches_at_once() {
    let mut s = headless();
    s.run("transition.duration", &json!({"ms": 0})).unwrap();
    s.run("scene.add", &json!({"name": "Second"})).unwrap();
    s.run("scene.select", &json!({"scene": "Second"})).unwrap();
    assert!(s.transition_progress().is_none());
}

#[test]
fn a_running_transition_unsettles_the_program_only() {
    let mut s = headless();
    assert!(s.view_settled(View::Program), "an empty scene with no transition");
    assert!(s.view_settled(View::Preview), "there is no preview outside studio mode");
    s.run("scene.add", &json!({"name": "Second"})).unwrap();
    assert!(!s.view_settled(View::Program), "the fade to the new scene runs");
    s.run("studio.toggle", &json!({})).unwrap();
    assert!(s.view_settled(View::Preview), "the preview scene has no items and no transition");
}

/// Moves the start of the running program transition back by `elapsed`, as though that much of
/// it had played.
fn play_transition(s: &mut Studio, elapsed: Duration) {
    let Some(t) = &mut s.transition else { panic!("a transition runs") };
    t.start = Tick(s.clock.now().0.saturating_sub(tick_of(elapsed).0));
}

/// Ends a running program transition, waits until every visible source in `view` that draws has
/// published its first content or is failing, and tells whether `view` is settled.
fn settle(s: &mut Studio, view: View) -> bool {
    if view == View::Program
        && let Some(t) = &s.transition
    {
        let elapsed = duration_of(t.duration);
        play_transition(s, elapsed);
    }
    // The tick ends the transition and starts the sources of the scene the view shows.
    s.tick();
    let c = s.collection();
    let scene = match view {
        View::Program => c.program_scene,
        View::Preview if s.engine.studio_mode() => c.edit_scene(true),
        View::Preview => return s.view_settled(view),
    };
    let drawn: Vec<SourceId> = c
        .scene(scene)
        .map(|scene| {
            scene
                .items
                .iter()
                .filter(|i| {
                    i.visible && c.source(i.source).and_then(|src| s.engine.registry().source(&src.kind).ok()).is_some_and(|p| p.caps().video)
                })
                .map(|i| i.source)
                .collect()
        })
        .unwrap_or_default();
    for id in drawn {
        wait_answered(s, id);
    }
    s.view_settled(view)
}

/// Waits until the running source `id` has published its first content or is failing, and tells
/// whether it has published.
fn wait_answered(s: &Studio, id: SourceId) -> bool {
    let Some(io) = s.sources.io(id) else { return false };
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    if s.notify_source_shown(id, tx) {
        // A source that failed and recovered in the meantime sends again.
        while !io.video.published() && !io.video.failed() {
            rx.recv().unwrap();
        }
    }
    io.video.published()
}

/// Waits until `source` has published its first content; a source that fails first fails the test.
fn wait_shown(s: &Studio, source: SourceId) {
    assert!(wait_answered(s, source), "the source shows nothing: {:?}", s.source_error(source));
}

/// Captures `view` at the compositor's next frame, however long that takes: with
/// `Duration::MAX` the wait has no deadline.
fn capture(s: &Studio, view: View) -> Result<Capture, StudioError> {
    s.capture(view, Duration::MAX)
}

#[test]
fn a_source_with_nothing_to_show_still_settles() {
    let mut s = headless();
    s.run("transition.set", &json!({"kind": "cut"})).unwrap();
    s.run("source.add", &json!({"kind": "image", "name": "No file yet"})).unwrap();
    s.run("source.add", &json!({"kind": "audio_input", "name": "Mic"})).unwrap();
    assert!(settle(&mut s, View::Program), "an image without a file publishes nothing, and an audio source draws nothing");
}

#[test]
fn filter_meter_reads_a_compressor_and_is_null_for_a_filter_without_a_meter() {
    let mut s = headless();
    let (out, _) = s.run("source.add", &json!({"kind": "audio_input", "name": "Mic"})).unwrap();
    let mic = out["source"].as_u64().unwrap_or_else(|| panic!("{out}"));
    s.run("source.add", &json!({"kind": "color", "name": "Card"})).unwrap();
    let add = |s: &mut Studio, source: &str, kind: &str| {
        let (out, _) = s.run("filter.add", &json!({"source": source, "kind": kind})).unwrap();
        out["filter"].as_u64().unwrap_or_else(|| panic!("{out}"))
    };
    let (comp, gain, crop) = (add(&mut s, "Mic", "compressor"), add(&mut s, "Mic", "gain"), add(&mut s, "Card", "crop_pad"));
    let meter = |s: &mut Studio, source: serde_json::Value, filter: u64| s.run("filter.meter", &json!({"source": source, "filter": filter}));
    let (rev, dirty) = (s.engine().revision(), s.engine().is_dirty());
    for source in [json!("Mic"), json!(mic)] {
        assert_eq!(meter(&mut s, source, comp).unwrap(), (json!({"gain_reduction_db": 0.0}), None), "a compressor fed nothing");
    }
    assert_eq!(meter(&mut s, json!("Mic"), gain).unwrap().0, serde_json::Value::Null, "gain has no meter");
    assert_eq!(meter(&mut s, json!("Card"), crop).unwrap().0, serde_json::Value::Null, "a video filter");
    assert_eq!((s.engine().revision(), s.engine().is_dirty()), (rev, dirty), "a reading changes nothing");
    s.run("filter.enable", &json!({"source": "Mic", "filter": comp, "enabled": false})).unwrap();
    assert_eq!(meter(&mut s, json!("Mic"), comp).unwrap().0, serde_json::Value::Null, "a disabled filter does not run");
    s.run("filter.enable", &json!({"source": "Mic", "filter": comp, "enabled": true})).unwrap();
    assert_eq!(meter(&mut s, json!("Mic"), comp).unwrap().0, json!({"gain_reduction_db": 0.0}));
    assert!(meter(&mut s, json!("Card"), comp).is_err(), "a filter of another source");
    assert!(meter(&mut s, json!("Ghost"), comp).is_err());
    s.run("filter.remove", &json!({"source": "Mic", "filter": comp})).unwrap();
    assert!(meter(&mut s, json!("Mic"), comp).is_err(), "a removed filter");
}

#[test]
fn the_state_reports_how_long_each_source_s_audio_filters_delay_it() {
    let mut s = headless();
    let (out, _) = s.run("source.add", &json!({"kind": "audio_input", "name": "Mic"})).unwrap();
    let mic = out["source"].as_u64().unwrap_or_else(|| panic!("{out}"));
    let latency = |s: &Studio| s.state_json()["filter_latency"].clone();
    assert_eq!(latency(&s), json!({}), "no filter delays anything");
    let (out, _) = s.run("filter.add", &json!({"source": "Mic", "kind": "limiter"})).unwrap();
    let limiter = out["filter"].as_u64().unwrap_or_else(|| panic!("{out}"));
    s.run("filter.add", &json!({"source": "Mic", "kind": "gain"})).unwrap();
    assert_eq!(latency(&s), json!({mic.to_string(): {"frames": 248, "ms": 5.2}}));
    assert_eq!(s.filter_latency_frames(SourceId(mic)), 248);
    s.run("filter.enable", &json!({"source": "Mic", "filter": limiter, "enabled": false})).unwrap();
    assert_eq!(latency(&s), json!({}), "a disabled filter does not run");
    assert_eq!(s.filter_latency_frames(SourceId(mic)), 0);
    assert_eq!([latency_ms(0), latency_ms(480), latency_ms(1)], [0.0, 10.0, 0.0]);
}

/// Changing a running audio filter's settings replaces that filter alone, and the source's filter
/// delay and the filter's meter stay current through the change.
#[test]
fn new_audio_filter_settings_keep_the_source_s_delay_and_the_filter_s_meter() {
    let mut s = headless();
    let (out, _) = s.run("source.add", &json!({"kind": "audio_input", "name": "Mic"})).unwrap();
    let mic = out["source"].as_u64().unwrap_or_else(|| panic!("{out}"));
    let add = |s: &mut Studio, kind: &str| {
        let (out, _) = s.run("filter.add", &json!({"source": "Mic", "kind": kind})).unwrap();
        out["filter"].as_u64().unwrap_or_else(|| panic!("{out}"))
    };
    let (limiter, comp) = (add(&mut s, "limiter"), add(&mut s, "compressor"));
    let set = |s: &mut Studio, filter: u64, settings: serde_json::Value| {
        s.run("filter.settings", &json!({"source": "Mic", "filter": filter, "settings": settings})).unwrap();
    };
    set(&mut s, limiter, json!({"ceiling_db": -3.0}));
    assert_eq!(s.filter_latency_frames(SourceId(mic)), 248, "the new limiter delays the audio as the old one did");
    assert_eq!(s.state_json()["filter_latency"], json!({mic.to_string(): {"frames": 248, "ms": 5.2}}));
    set(&mut s, comp, json!({"ratio": 4.0}));
    assert_eq!(s.filter_latency_frames(SourceId(mic)), 248);
    assert_eq!(s.run("filter.meter", &json!({"source": "Mic", "filter": comp})).unwrap().0, json!({"gain_reduction_db": 0.0}));
}

/// When the mixer's control queue drops a command, the studio sends a whole input list: on the
/// next tick for a drop between refreshes, and in the same refresh for a drop its own commands
/// cause. A mixer without a thread keeps its queue full, so each push drops one command.
#[test]
fn a_dropped_mixer_command_is_followed_by_a_whole_input_list() {
    use studiocraft_engine::mixer::{Mixer, MixerCmd};
    let mut s = headless();
    s.run("source.add", &json!({"kind": "audio_input", "name": "Mic"})).unwrap();
    let (out, _) = s.run("filter.add", &json!({"source": "Mic", "kind": "gain"})).unwrap();
    let gain = out["filter"].as_u64().unwrap_or_else(|| panic!("{out}"));
    s.mixer = Mixer::detached();
    while s.mixer.control_dropped() == 0 {
        s.mixer.send(MixerCmd::SyncOffset { source: SourceId(u64::MAX), ms: 0 });
    }
    let dropped = s.mixer.control_dropped();
    s.tick();
    assert_eq!(s.mixer.control_dropped(), dropped + 1, "the tick sent an input list");
    s.tick();
    assert_eq!(s.mixer.control_dropped(), dropped + 1, "the input list brought the mixer in line");
    s.run("filter.settings", &json!({"source": "Mic", "filter": gain, "settings": {"db": -6.0}})).unwrap();
    assert_eq!(s.mixer.control_dropped(), dropped + 3, "the replacement, then an input list");
    s.tick();
    assert_eq!(s.mixer.control_dropped(), dropped + 3);
}

/// When the mixer's fader queue drops a move, the studio sends the gain of every source again: in
/// the same refresh for a drop its own move causes, and on the next tick for one between
/// refreshes. A mixer without a thread keeps its queue full, so each push drops one move.
#[test]
fn a_dropped_fader_move_is_followed_by_every_source_s_gain() {
    use studiocraft_engine::mixer::{Mixer, MixerCmd};
    let mut s = headless();
    s.run("source.add", &json!({"kind": "audio_input", "name": "Mic"})).unwrap();
    s.mixer = Mixer::detached();
    s.run("source.volume", &json!({"source": "Mic", "gain": 0.5})).unwrap();
    while s.mixer.gains_dropped() == 0 {
        s.mixer.send(MixerCmd::Gain { source: SourceId(u64::MAX), gain: 1.0, muted: false });
    }
    let every = s.levels.len() as u64;
    assert!(every > 0, "the studio mixes sources");
    s.tick();
    assert_eq!(s.mixer.gains_dropped(), 1 + every, "the tick sent every gain");
    s.tick();
    assert_eq!(s.mixer.gains_dropped(), 1 + every, "the gains brought the mixer in line");
    s.run("source.volume", &json!({"source": "Mic", "gain": 0.25})).unwrap();
    assert_eq!(s.mixer.gains_dropped(), 2 + 2 * every, "the move, then every gain");
    s.tick();
    assert_eq!(s.mixer.gains_dropped(), 2 + 2 * every);
    assert_eq!(s.mixer.control_dropped(), 0, "no input list was needed");
}

#[test]
fn interface_commands_come_back_as_actions() {
    let mut s = headless();
    assert_eq!(s.run("app.settings", &json!({})).unwrap().1, Some(UiAction::OpenSettings));
    assert_eq!(s.run("app.exit", &json!({})).unwrap().1, Some(UiAction::Exit));
    assert_eq!(s.run("scene.add", &json!({})).unwrap().1, None);
    // Without a file the results are only forgotten for the session.
    assert_eq!(s.run("hardware_encoders.retest", &json!({})).unwrap(), (serde_json::Value::Null, None));
}

#[test]
fn unknown_commands_are_errors() {
    let mut s = headless();
    let e = s.run("scene.fly", &json!({})).unwrap_err();
    assert!(matches!(e, StudioError::Engine(_)), "{e}");
}

#[test]
fn recording_needs_the_graphics_device() {
    let mut s = headless();
    let e = s.run("record.start", &json!({})).unwrap_err();
    assert!(matches!(e, StudioError::Output(_)), "{e}");
    assert!(s.output(OutputKind::Recording).is_none());
    assert_eq!(s.state_json()["recording"]["active"], json!(false));
    let e = s.run("record.marker", &json!({"name": "Goal"})).unwrap_err();
    assert_eq!(e.to_string(), "neither a recording nor a stream's copy is running");
    let e = s.run("marker.add", &json!({"name": "Goal"})).unwrap_err();
    assert_eq!(e.to_string(), "no recording, stream copy or take of audio tracks is running");
    let (v, _) = s.run("marker.list", &json!({})).unwrap();
    assert_eq!(v, json!({"running": false, "markers": []}));
    let e = s.run("marker.rename", &json!({"index": 1, "name": "Goal"})).unwrap_err();
    assert_eq!(e.to_string(), "there is no marker 1: the session holds no markers");
}

#[test]
fn streaming_needs_a_server() {
    let Some(gpu) = shared_gpu() else {
        eprintln!("no graphics device; skipped");
        return;
    };
    let mut s = studio_with(Some(gpu), SceneCollection::new("Test", "Scene"), Profile::default());
    let e = s.run("stream.start", &json!({})).unwrap_err();
    assert!(e.to_string().contains("server"), "{e}");
}

/// The go-live check's item `id` in the result `r`.
fn golive_item<'a>(r: &'a serde_json::Value, id: &str) -> &'a serde_json::Value {
    r["items"].as_array().and_then(|a| a.iter().find(|i| i["id"] == id)).unwrap_or_else(|| panic!("no item {id} in {r}"))
}

#[test]
fn the_golive_check_lists_each_item_and_changes_nothing() {
    use studiocraft_model::{AudioState, Destination, KeyRef, SourceConfig};
    let mut c = SceneCollection::new("Test", "Scene");
    let mut ids = Vec::new();
    for (kind, name) in [("no_such_plugin", "Old plug-in"), ("captions", "Captions")] {
        let id = SourceId(c.alloc_id());
        ids.push(id);
        c.sources.push(SourceConfig {
            id,
            kind: kind.into(),
            kind_version: 1,
            name: name.into(),
            settings: Settings::new(),
            filters: vec![],
            audio: AudioState::default(),
        });
    }
    let mut p = Profile::default();
    p.output.folder = std::env::temp_dir().display().to_string();
    let mut s = studio_with(Some(noop_gpu()), c, p);
    // A wait with no time limit, so the check takes the reader's answer.
    s.golive.set_space_reader(Arc::new(|_p: &Path| Ok(golive::MIN_FREE_BYTES * 2)), Duration::MAX);
    let (rev, dirty) = (s.engine().revision(), s.engine().is_dirty());

    let r = s.run("golive.check", &json!({})).unwrap().0;
    assert_eq!(r["ready"], json!(false));
    let d = golive_item(&r, "destinations");
    assert_eq!((&d["state"], &d["fix"], &d["text"]), (&json!("problem"), &json!("view.streaming"), &json!("No stream destination is turned on")));
    assert_eq!(golive_item(&r, "encoder")["state"], json!("pass"), "{r}");
    let space = golive_item(&r, "recording_space");
    assert_eq!((&space["state"], &space["free_bytes"]), (&json!("pass"), &json!(golive::MIN_FREE_BYTES * 2)));
    let old = golive_item(&r, &format!("source:{}", ids[0].0));
    assert_eq!((&old["state"], &old["fix"], &old["source"]), (&json!("problem"), &json!(null), &json!(ids[0].0)));
    assert_eq!(old["args"]["kind"], json!("no_such_plugin"));
    let captions = golive_item(&r, "captions");
    assert_eq!((&captions["state"], &captions["fix"]), (&json!("problem"), &json!("captions.toggle")), "a Live Captions source and captions off");
    let problems = r["items"].as_array().map_or(0, |a| a.iter().filter(|i| i["state"] == "problem").count());
    assert!(problems >= 3, "{r}");
    assert_eq!((r["problems"].as_u64(), r["more_sources"].as_u64()), (Some(problems as u64), Some(0)), "{r}");

    // A destination whose session key is not held is a problem until the key is held, and then
    // unknown: it has not connected yet.
    let mut p = s.profile().clone();
    p.stream.destinations = vec![Destination {
        id: "main".into(),
        server: "rtmp://example.invalid/live".into(),
        key: KeyRef::Held("k".into()),
        ..Destination::default()
    }];
    s.set_profile(p).unwrap();
    let r = s.run("golive.check", &json!({})).unwrap().0;
    assert_eq!(golive_item(&r, "destination:main")["state"], json!("problem"));
    s.hold_stream_key("k", "secret");
    let r = s.run("golive.check", &json!({})).unwrap().0;
    let d = golive_item(&r, "destination:main");
    assert_eq!((&d["state"], &d["fix"], &d["destination"]), (&json!("unknown"), &json!(null), &json!("main")));
    assert!(!r.to_string().contains("secret"), "the key is never in the result");

    assert_eq!((s.engine().revision(), s.engine().is_dirty()), (rev, dirty), "the check changes no collection");
    assert!(s.engine().undo_label().is_none(), "and adds no undo step");
    assert!(s.run("golive.check", &json!({"fix": true})).is_err());
}

/// The connections a stream's destination makes to `listener`, taken without blocking.
fn connections(listener: std::net::TcpListener) -> Incoming {
    listener.set_nonblocking(true).unwrap();
    Incoming(listener)
}

/// A test's stream server. Each wait for a connection ends when one comes or when the studio side
/// stops trying, so a test that loses its connection fails with a message.
struct Incoming(std::net::TcpListener);

impl Incoming {
    /// The connection the running stream's destination `id` makes. Fails, with the destination's
    /// state, when the destination stopped connecting without one.
    #[track_caller]
    fn from(&self, s: &Studio, id: &str) -> std::net::TcpStream {
        use studiocraft_plugin::DestinationStatus;
        self.wait(|| {
            let status = s.stream_destinations().into_iter().find(|d| d.id == id).map(|d| d.status);
            match status {
                Some(DestinationStatus::Connecting | DestinationStatus::Live) => None,
                other => Some(format!("destination `{id}` stopped connecting: {other:?}")),
            }
        })
    }

    /// The connection of the automatic check of destination `id`, which starts, or waits for a
    /// place among the process's checks, when the destination gives up. Fails when the
    /// destination gave up and no check of it runs or waits.
    #[track_caller]
    fn check_of(&self, s: &Studio, id: &str) -> std::net::TcpStream {
        use studiocraft_plugin::DestinationStatus;
        self.wait(|| {
            let status = s.stream_destinations().into_iter().find(|d| d.id == id).map(|d| d.status);
            if matches!(status, Some(DestinationStatus::Connecting | DestinationStatus::Live)) {
                return None;
            }
            // The check starts, or waits for a place, before the destination shows that it gave
            // up. A waiting check, this one or another test's, may still start; one that starts
            // is shown before it stops waiting, so the count is read first.
            if diagnose::checks().waiting() > 0 {
                return None;
            }
            match s.stream_destination_check(id) {
                Some(diagnose::CheckState::Running { .. }) => None,
                Some(diagnose::CheckState::Done(d)) => Some(format!("the latest check of `{id}` is done and none waits: {d:?}")),
                None => Some(format!("destination `{id}` is {status:?} and no check of it runs")),
            }
        })
    }

    /// Takes connections until one comes, or until `stopped` gives the reason none will.
    #[track_caller]
    fn wait(&self, stopped: impl Fn() -> Option<String>) -> std::net::TcpStream {
        loop {
            if let Some(c) = self.accept() {
                return c;
            }
            if let Some(why) = stopped() {
                // A connection made before the other side stopped is already waiting to be taken.
                match self.accept() {
                    Some(c) => return c,
                    None => panic!("{why}"),
                }
            }
            std::thread::yield_now();
        }
    }

    fn accept(&self) -> Option<std::net::TcpStream> {
        match self.0.accept() {
            Ok((c, _)) => {
                // Some systems hand the listener's mode on to the connections it takes.
                c.set_nonblocking(false).unwrap();
                Some(c)
            }
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted) => None,
            Err(e) => panic!("the test server failed: {e}"),
        }
    }
}

#[test]
fn a_running_streams_destinations_start_and_stop_one_at_a_time() {
    use studiocraft_model::{Destination, KeyRef};
    use studiocraft_plugin::DestinationStatus;
    let listen = || {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("rtmp://127.0.0.1:{}/live", l.local_addr().unwrap().port());
        (url, connections(l))
    };
    let ((a_url, a), (b_url, b)) = (listen(), listen());
    let mut p = small_profile();
    p.stream.key = "profile-key".into();
    p.stream.destinations = vec![
        Destination { id: "a".into(), server: a_url, key: KeyRef::Profile, ..Destination::default() },
        Destination { id: "b".into(), server: b_url, key: KeyRef::Held("b".into()), enabled: false, ..Destination::default() },
    ];
    let mut s = studio_with(Some(noop_gpu()), SceneCollection::new("Test", "Scene"), p);
    let Err(e) = s.set_stream_destination("a", true) else { panic!("a destination started without a stream") };
    assert!(e.to_string().contains("the stream is not running"), "{e}");
    assert!(s.stream_destinations().is_empty());
    assert_eq!(s.stream_profile(), None);
    s.start_output(OutputKind::Streaming).unwrap();
    // The destination that is on connects at the start.
    let a_conn = a.from(&s, "a");
    let name = s.profile().name.clone();
    assert_eq!(s.stream_profile(), Some(name.as_str()), "the stream names the profile it started with");
    let status = |s: &Studio, id: &str| s.stream_destinations().into_iter().find(|d| d.id == id).map(|d| d.status);
    let ids: Vec<String> = s.stream_destinations().into_iter().map(|d| d.id).collect();
    assert_eq!(ids, ["a", "b"], "in the profile's order");
    assert_eq!(status(&s, "b"), Some(DestinationStatus::Stopped), "a destination that is off is not started");
    // Its held key is not set, so it does not start.
    let Err(e) = s.set_stream_destination("b", true) else { panic!("started without its held key") };
    assert!(e.to_string().contains("the stream key `b` for destination `b` is not set for this session"), "{e}");
    assert_eq!(status(&s, "b"), Some(DestinationStatus::Stopped));
    // A key held after the stream started is used.
    assert!(!s.stream_key_held("b"));
    s.hold_stream_key("b", "late");
    assert!(s.stream_key_held("b") && !s.stream_key_held("late"));
    s.set_stream_destination("b", true).unwrap();
    // The destination started connects.
    let b_conn = b.from(&s, "b");
    assert!(!matches!(status(&s, "b"), Some(DestinationStatus::Stopped | DestinationStatus::Failed(_))), "{:?}", status(&s, "b"));
    // Stopped while it connects; the outputs crate's tests follow the destination until it ends.
    s.set_stream_destination("b", false).unwrap();
    drop(b_conn);
    // The other destination goes on, and the output keeps running.
    assert!(!matches!(status(&s, "a"), Some(DestinationStatus::Stopped | DestinationStatus::Failed(_))), "{:?}", status(&s, "a"));
    assert!(s.output(OutputKind::Streaming).is_some_and(|o| o.active));
    // A forgotten key is looked up again, and an unknown destination is an error.
    s.hold_stream_key("b", "");
    assert!(!s.stream_key_held("b"));
    assert!(s.set_stream_destination("b", true).is_err(), "the held key was forgotten");
    assert!(s.set_stream_destination("x", true).is_err() && s.set_stream_destination("x", false).is_err());
    // Another profile put in use keeps the running stream's profile name.
    let mut other = s.profile().clone();
    other.name = "Other".into();
    s.set_profile(other).unwrap();
    assert_eq!(s.stream_profile(), Some(name.as_str()));
    s.stream_profile_renamed("Other", "Third");
    assert_eq!(s.stream_profile(), Some(name.as_str()), "only the stream's own profile is followed");
    s.stream_profile_renamed(&name, "Renamed");
    assert_eq!(s.stream_profile(), Some("Renamed"));
    // Once its profile is removed, the stream belongs to none, even to a new profile of that name.
    s.stream_profile_removed("Other");
    assert_eq!(s.stream_profile(), Some("Renamed"));
    s.stream_profile_removed("Renamed");
    assert_eq!(s.stream_profile(), None);
    s.stream_profile_renamed("Renamed", "Again");
    assert_eq!(s.stream_profile(), None);
    drop(a_conn);
    s.stop_output(OutputKind::Streaming);
    assert!(s.stream_destinations().is_empty(), "no stream runs");
    assert_eq!(s.stream_profile(), None);
}

#[test]
fn a_destination_added_or_changed_while_the_stream_runs_starts_without_a_restart() {
    use studiocraft_model::{Destination, KeyRef};
    use studiocraft_plugin::DestinationStatus;
    let listen = || {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("rtmp://127.0.0.1:{}/live", l.local_addr().unwrap().port());
        (url, connections(l))
    };
    let ((a_url, a), (b_url, b), (c_url, c)) = (listen(), listen(), listen());
    let mut p = small_profile();
    p.stream.key = "profile-key".into();
    p.stream.destinations = vec![Destination { id: "a".into(), server: a_url, key: KeyRef::Profile, ..Destination::default() }];
    let mut s = studio_with(Some(noop_gpu()), SceneCollection::new("Test", "Scene"), p);
    s.start_output(OutputKind::Streaming).unwrap();
    // The destination connects at the start.
    let a_conn = a.from(&s, "a");
    let status = |s: &Studio, id: &str| s.stream_destinations().into_iter().find(|d| d.id == id).map(|d| d.status);
    // A destination added to the profile after the stream started joins it.
    let mut p = s.profile().clone();
    p.stream.destinations.push(Destination { id: "b".into(), server: b_url.clone(), key: KeyRef::Held("b".into()), ..Destination::default() });
    s.set_profile(p).unwrap();
    assert_eq!(status(&s, "b"), None, "an added destination is not sent to until it is started");
    let Err(e) = s.set_stream_destination("b", true) else { panic!("started without its held key") };
    assert!(e.to_string().contains("the stream key `b` for destination `b` is not set for this session"), "{e}");
    assert_eq!(status(&s, "b"), None, "a destination that could not start is not added");
    s.hold_stream_key("b", "held");
    // Its server changed in the profile before Start: it is sent to at the new one.
    let mut p = s.profile().clone();
    p.stream.destinations[1].server = c_url;
    s.set_profile(p).unwrap();
    s.set_stream_destination("b", true).unwrap();
    // The added destination connects to its server as it is now.
    let c_conn = c.from(&s, "b");
    assert!(b.accept().is_none(), "the server it had before is not tried");
    let ids: Vec<String> = s.stream_destinations().into_iter().map(|d| d.id).collect();
    assert_eq!(ids, ["a", "b"]);
    // A start of one that is sending does nothing, so it keeps its server and needs no key of the
    // profile.
    let mut p = s.profile().clone();
    p.stream.destinations[1].key = KeyRef::Held("not-held".into());
    p.stream.destinations[1].server = b_url;
    s.set_profile(p).unwrap();
    s.set_stream_destination("b", true).unwrap();
    assert!(b.accept().is_none(), "one that is sending keeps its server");
    // Nor does it check an encoder choice it cannot run, since it keeps the encoder it started with.
    let mut p = s.profile().clone();
    p.stream.destinations[1].key = KeyRef::Held("b".into());
    p.stream.destinations[1].video_encoder = crate::HARDWARE_ENCODER.into();
    s.set_profile(p).unwrap();
    s.set_stream_destination("b", true).unwrap();
    assert!(b.accept().is_none(), "one that is sending keeps its server");
    assert!(!matches!(status(&s, "a"), Some(DestinationStatus::Stopped | DestinationStatus::Failed(_))), "the other destination goes on");
    // Under another profile, only the stream's own destinations start.
    let mut other = s.profile().clone();
    other.name = "Other".into();
    other.stream.destinations.push(Destination { id: "x".into(), server: "rtmp://127.0.0.1:1/live".into(), ..Destination::default() });
    s.set_profile(other).unwrap();
    assert!(s.set_stream_destination("x", true).is_err());
    drop((a_conn, c_conn));
    s.stop_output(OutputKind::Streaming);
}

#[test]
fn destinations_added_and_removed_while_the_stream_runs_leave_no_records_behind() {
    use studiocraft_model::{Destination, KeyRef};
    use studiocraft_plugin::DestinationStatus;
    // More than the 64 destinations a stream lists, so the added ones take the places of ended ones.
    const ADDED: usize = 80;
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let a_url = format!("rtmp://127.0.0.1:{}/live", l.local_addr().unwrap().port());
    let a = connections(l);
    // The added destinations' server closes each connection, so each one fails and ends at once.
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closing = format!("rtmp://127.0.0.1:{}/live", l.local_addr().unwrap().port());
    std::thread::spawn(move || l.incoming().for_each(drop));
    let mut p = small_profile();
    p.stream.key = "profile-key".into();
    p.stream.destinations = vec![Destination { id: "a".into(), server: a_url, key: KeyRef::Profile, ..Destination::default() }];
    let mut s = studio_with(Some(noop_gpu()), SceneCollection::new("Test", "Scene"), p);
    s.start_output(OutputKind::Streaming).unwrap();
    // The destination connects at the start.
    let a_conn = a.from(&s, "a");
    s.outputs.note_reconnect("a");
    let status = |s: &Studio, id: &str| s.stream_destinations().into_iter().find(|d| d.id == id).map(|d| d.status);
    for i in 0..ADDED {
        let id = format!("added{i}");
        let mut p = s.profile().clone();
        p.stream.destinations.push(Destination { id: id.clone(), server: closing.clone(), key: KeyRef::Profile, ..Destination::default() });
        s.set_profile(p).unwrap();
        s.set_stream_destination(&id, true).unwrap();
        // Each one lost its connection once and got a notice for it.
        s.outputs.note_reconnect(&id);
        s.set_stream_destination(&id, false).unwrap();
        // The stopped destination ends; one the stream no longer lists before it ended fails the test.
        loop {
            match status(&s, &id) {
                Some(DestinationStatus::Stopped | DestinationStatus::Failed(_)) => break,
                None => panic!("`{id}` left the stream's list before it ended"),
                Some(_) => std::thread::yield_now(),
            }
        }
        // The first one stays in the profile.
        if i > 0 {
            let mut p = s.profile().clone();
            p.stream.destinations.retain(|d| d.id != id);
            s.set_profile(p).unwrap();
        }
    }
    // Only the destinations the stream still lists or the profile has keep their records. The
    // first one gave its place to an added one.
    let listed: Vec<String> = s.stream_destinations().into_iter().map(|d| d.id).collect();
    assert!(listed.len() < ADDED && !listed.iter().any(|l| l == "added0"), "{listed:?}");
    let [keys, servers, names, prints, counts, notices] = s.outputs.stream_record_ids();
    for ids in [keys, servers, names, prints, notices] {
        assert!(ids.iter().all(|id| *id == "added0" || listed.iter().any(|l| l == id)), "records of destinations no longer listed: {ids:?}");
        assert!(ids.contains(&"a") && ids.contains(&"added0") && ids.contains(&format!("added{}", ADDED - 1).as_str()), "{ids:?}");
    }
    // A reconnect count follows the stream's list, which keeps the counts of those that left
    // apart, for one added again.
    assert!(counts.iter().all(|id| listed.iter().any(|l| l == id)), "counts of destinations no longer listed: {counts:?}");
    assert!(counts.contains(&"a") && counts.contains(&format!("added{}", ADDED - 1).as_str()), "{counts:?}");
    assert_eq!(s.outputs.gone_reconnect_counts(), ADDED + 1 - listed.len());
    // Ids left the list, none of them a number, and only the stream's own profile avoids them.
    assert_eq!(s.stream_ids_left(), Some(0));
    let mut other = s.profile().clone();
    other.name = "Other".into();
    s.set_profile(other).unwrap();
    assert_eq!(s.stream_ids_left(), None, "another profile's destinations did not leave the stream");
    drop(a_conn);
    s.stop_output(OutputKind::Streaming);
}

#[test]
fn a_streams_automatic_check_follows_its_profile_and_ends_with_it() {
    use studiocraft_model::{Destination, KeyRef};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("rtmp://127.0.0.1:{}/live", l.local_addr().unwrap().port());
    let incoming = connections(l);
    let mut p = small_profile();
    p.name = "Checked Show".into();
    p.stream.key = "profile-key".into();
    p.stream.reconnect.enabled = false;
    p.stream.destinations = vec![Destination { id: "a".into(), server: url, key: KeyRef::Profile, ..Destination::default() }];
    let mut s = studio_with(Some(noop_gpu()), SceneCollection::new("Test", "Scene"), p);
    s.start_output(OutputKind::Streaming).unwrap();
    // The stream's connection is closed, so the destination gives up and its connection is
    // checked: the check connects to the same port.
    drop(incoming.from(&s, "a"));
    let _probe = incoming.check_of(&s, "a");
    let automatic = |s: &Studio| match s.stream_destination_check("a") {
        Some(diagnose::CheckState::Running { automatic }) => Some(automatic),
        Some(diagnose::CheckState::Done(d)) => Some(d.automatic),
        None => None,
    };
    assert_eq!(automatic(&s), Some(true));
    // It stays shown after the stream ended, and with the stream's profile after a rename.
    s.stop_output(OutputKind::Streaming);
    assert!(s.stream_destinations().is_empty(), "no stream runs");
    assert_eq!(automatic(&s), Some(true));
    // Starts that fail do not push the stream's check out of those kept.
    let first = s.profile().clone();
    let mut failing = first.clone();
    failing.stream.video_encoder = "x264".into();
    s.set_profile(failing).unwrap();
    let mut spins = 0u64;
    let mut failed = 0;
    while failed <= 2 * super::outputs::MAX_CHECK_KEYS {
        let Err(e) = s.start_output(OutputKind::Streaming) else { panic!("a stream started with an encoder that runs in ffmpeg") };
        if e.to_string().contains("is still being finished") {
            spins += 1;
            assert!(spins < 200_000_000, "the first stream never finished");
            s.tick();
            std::thread::yield_now();
        } else {
            failed += 1;
        }
    }
    s.set_profile(first.clone()).unwrap();
    assert_eq!(automatic(&s), Some(true), "the check stays shown after starts that failed");
    // A stream of another profile keeps its own checks, and this profile's stay.
    let mut second = first.clone();
    second.name = "Second Show".into();
    s.set_profile(second).unwrap();
    assert_eq!(automatic(&s), None, "another profile's destination `a` is another destination");
    // The first stream finishes before the next one starts.
    let mut spins = 0u64;
    while let Err(e) = s.start_output(OutputKind::Streaming) {
        assert!(e.to_string().contains("is still being finished"), "{e}");
        spins += 1;
        assert!(spins < 200_000_000, "the first stream never finished");
        s.tick();
        std::thread::yield_now();
    }
    // The second stream connects, and so does its check.
    drop(incoming.from(&s, "a"));
    let _second_probe = incoming.check_of(&s, "a");
    assert_eq!(automatic(&s), Some(true));
    s.stop_output(OutputKind::Streaming);
    s.set_profile(first).unwrap();
    assert_eq!(automatic(&s), Some(true));
    let mut renamed = s.profile().clone();
    renamed.name = "Renamed Show".into();
    s.set_profile(renamed.clone()).unwrap();
    s.stream_profile_renamed("Checked Show", "Renamed Show");
    assert_eq!(automatic(&s), Some(true));
    // Once its profile is removed, a new profile of the same name does not show it.
    s.stream_profile_removed("Renamed Show");
    s.set_profile(renamed).unwrap();
    assert_eq!(automatic(&s), None);
}

#[test]
fn the_profile_changes_the_canvas() {
    let mut s = headless();
    let mut p = s.profile().clone();
    p.video.base_width = 1280;
    p.video.base_height = 720;
    s.set_profile(p).unwrap();
    assert_eq!(s.canvas(), (1280, 720));
    assert_eq!(s.state_json()["canvas"]["width"], json!(1280));
}

#[test]
fn a_new_canvas_lays_out_the_scenes_as_one_undo_step() {
    let mut s = headless();
    // An image without a file never shows a picture, so it is placed by its corner.
    s.run("source.add", &json!({"kind": "image", "name": "Logo", "transform": {"position": {"x": 960.0, "y": 540.0}}})).unwrap();
    s.seal_history();
    let at = |s: &Studio| s.collection().scenes[0].items[0].transform;
    let mut p = s.profile().clone();
    p.video.base_width = 1280;
    p.video.base_height = 720;
    s.set_profile(p.clone()).unwrap();
    let t = at(&s);
    assert!((t.position.x - 640.0).abs() < 0.01 && (t.position.y - 360.0).abs() < 0.01, "{t:?}");
    assert!((t.scale.x - 2.0 / 3.0).abs() < 0.001, "{t:?}");
    // Other settings leave the layout alone.
    p.video.fps_num = 60;
    s.set_profile(p).unwrap();
    assert_eq!(at(&s), t);
    s.run("edit.undo", &json!({})).unwrap();
    assert_eq!(at(&s).position.x, 960.0, "one undo step takes the layout back");
}

#[test]
fn a_filled_source_that_shows_nothing_at_a_canvas_change_fills_it_once_it_shows_a_picture() {
    let mut s = headless();
    let r = s.run("source.add", &json!({"kind": "color", "name": "Back", "settings": {"width": 400, "height": 300}})).unwrap();
    let item = r.0["item"].clone();
    let source = s.collection().scenes[0].items[0].source;
    wait_shown(&s, source);
    let native = s.source_size(source).unwrap();
    let fill = studiocraft_model::Transform::fill(native, (1920, 1080));
    s.run("item.transform", &json!({"item": item, "transform": fill, "fit": "fill"})).unwrap();
    // The source loses its picture just before the canvas changes.
    let video = Arc::clone(&s.sources.io(source).unwrap().video);
    video.publish(studiocraft_plugin::VideoContent::Empty);
    assert_eq!(s.source_size(source), None);
    let mut p = s.profile().clone();
    (p.video.base_width, p.video.base_height) = (1080, 1920);
    s.set_profile(p).unwrap();
    let at = |s: &Studio| s.collection().scenes[0].items[0].transform;
    assert_ne!(at(&s), studiocraft_model::Transform::fill(native, (1080, 1920)));
    s.tick();
    assert_ne!(at(&s), studiocraft_model::Transform::fill(native, (1080, 1920)), "nothing to place by yet");
    // A picture too large to lay out by is not placed by; one of another size that follows is.
    video.publish(studiocraft_plugin::VideoContent::Solid { rgba: [0; 4], width: 70_000, height: 300 });
    s.tick();
    assert_ne!(at(&s), studiocraft_model::Transform::fill(native, (1080, 1920)), "too large to place by");
    // When the picture comes back, the item fills the new canvas.
    video.publish(studiocraft_plugin::VideoContent::Solid { rgba: [0; 4], width: 400, height: 300 });
    s.tick();
    assert_eq!(at(&s), studiocraft_model::Transform::fill(native, (1080, 1920)));
    assert_eq!(s.collection().scenes[0].items[0].fit, Some(studiocraft_model::FitMode::Fill));
    // Once placed, it is not placed again: a move made later stays.
    let moved = studiocraft_model::Transform { position: studiocraft_model::Vec2::new(5.0, 5.0), ..at(&s) };
    s.run("item.transform", &json!({"item": item, "transform": moved})).unwrap();
    s.tick();
    assert_eq!(at(&s), moved);

    // A layout that is undone, or taken back after a failed save, has nothing left to place.
    let fill = studiocraft_model::Transform::fill(native, (1080, 1920));
    s.run("item.transform", &json!({"item": item, "transform": fill, "fit": "fill"})).unwrap();
    s.seal_history();
    let tall = s.profile().clone();
    let mut wide = tall.clone();
    (wide.video.base_width, wide.video.base_height) = (1920, 1080);
    video.publish(studiocraft_plugin::VideoContent::Empty);
    s.set_profile(wide.clone()).unwrap();
    s.run("edit.undo", &json!({})).unwrap();
    video.publish(studiocraft_plugin::VideoContent::Solid { rgba: [0; 4], width: 400, height: 300 });
    s.tick();
    assert_eq!(at(&s), fill, "undo took the layout back");
    // Redoing the layout puts the item back in the wait.
    video.publish(studiocraft_plugin::VideoContent::Empty);
    s.run("edit.redo", &json!({})).unwrap();
    video.publish(studiocraft_plugin::VideoContent::Solid { rgba: [0; 4], width: 400, height: 300 });
    s.tick();
    assert_eq!(at(&s), studiocraft_model::Transform::fill(native, (1920, 1080)), "redo waits again");
    s.run("edit.undo", &json!({})).unwrap();
    s.run("edit.undo", &json!({})).unwrap();
    assert_eq!(at(&s), fill);
    // Undoing an unrelated edit leaves the wait as it is.
    s.set_profile(tall.clone()).unwrap();
    assert_eq!(at(&s), fill);
    video.publish(studiocraft_plugin::VideoContent::Empty);
    s.set_profile(wide.clone()).unwrap();
    s.run("scene.add", &json!({"name": "Other"})).unwrap();
    s.run("edit.undo", &json!({})).unwrap();
    video.publish(studiocraft_plugin::VideoContent::Solid { rgba: [0; 4], width: 400, height: 300 });
    s.tick();
    assert_eq!(at(&s), studiocraft_model::Transform::fill(native, (1920, 1080)), "an unrelated undo keeps the wait");
    s.run("edit.undo", &json!({})).unwrap();
    s.run("edit.undo", &json!({})).unwrap();
    assert_eq!(at(&s), fill);
    s.set_profile(tall.clone()).unwrap();
    assert_eq!(at(&s), fill);
    video.publish(studiocraft_plugin::VideoContent::Empty);
    s.set_profile(wide).unwrap();
    s.restore_profile(tall).unwrap();
    video.publish(studiocraft_plugin::VideoContent::Solid { rgba: [0; 4], width: 400, height: 300 });
    s.tick();
    assert_eq!(at(&s), fill, "the restore took the layout back");
}

#[test]
fn a_filled_source_flipped_while_it_waits_for_a_picture_still_fills_the_new_canvas() {
    let mut s = headless();
    let r = s.run("source.add", &json!({"kind": "color", "name": "Back", "settings": {"width": 400, "height": 300}})).unwrap();
    let item = r.0["item"].clone();
    let source = s.collection().scenes[0].items[0].source;
    wait_shown(&s, source);
    let native = s.source_size(source).unwrap();
    s.run("item.transform", &json!({"item": item, "transform": studiocraft_model::Transform::fill(native, (1920, 1080)), "fit": "fill"})).unwrap();
    let video = Arc::clone(&s.sources.io(source).unwrap().video);
    video.publish(studiocraft_plugin::VideoContent::Empty);
    let mut p = s.profile().clone();
    (p.video.base_width, p.video.base_height) = (1080, 1920);
    s.set_profile(p).unwrap();
    s.seal_history();
    // The flip keeps the fit mode, so the item still waits to fill the new canvas.
    let at = |s: &Studio| s.collection().scenes[0].items[0].transform;
    let flipped = studiocraft_model::Transform { flip_horizontal: true, ..at(&s) };
    s.run("item.transform", &json!({"item": item, "transform": flipped, "fit": "fill"})).unwrap();
    video.publish(studiocraft_plugin::VideoContent::Solid { rgba: [0; 4], width: 400, height: 300 });
    s.tick();
    let want = studiocraft_model::Transform { flip_horizontal: true, ..studiocraft_model::Transform::fill(native, (1080, 1920)) };
    assert_eq!(at(&s), want);
    // A move made while it waits still leaves it where it is.
    video.publish(studiocraft_plugin::VideoContent::Empty);
    let mut p = s.profile().clone();
    (p.video.base_width, p.video.base_height) = (1920, 1080);
    s.set_profile(p).unwrap();
    s.seal_history();
    let moved = studiocraft_model::Transform { position: studiocraft_model::Vec2::new(5.0, 5.0), flip_vertical: true, ..at(&s) };
    s.run("item.transform", &json!({"item": item, "transform": moved, "fit": "fill"})).unwrap();
    video.publish(studiocraft_plugin::VideoContent::Solid { rgba: [0; 4], width: 400, height: 300 });
    s.tick();
    assert_eq!(at(&s), moved);
}

#[test]
fn restoring_a_profile_also_takes_back_placements_of_items_that_waited() {
    let mut s = headless();
    let r = s.run("source.add", &json!({"kind": "color", "name": "Back", "settings": {"width": 400, "height": 300}})).unwrap();
    let item = r.0["item"].clone();
    let source = s.collection().scenes[0].items[0].source;
    wait_shown(&s, source);
    let fill = studiocraft_model::Transform::fill((400, 300), (1920, 1080));
    s.run("item.transform", &json!({"item": item, "transform": fill, "fit": "fill"})).unwrap();
    s.seal_history();
    s.mark_saved();
    let video = Arc::clone(&s.sources.io(source).unwrap().video);
    video.publish(studiocraft_plugin::VideoContent::Empty);
    let previous = s.profile().clone();
    let mut p = previous.clone();
    (p.video.base_width, p.video.base_height) = (1080, 1920);
    s.set_profile(p).unwrap();
    video.publish(studiocraft_plugin::VideoContent::Solid { rgba: [0; 4], width: 400, height: 300 });
    s.tick();
    let at = |s: &Studio| s.collection().scenes[0].items[0].transform;
    assert_eq!(at(&s), studiocraft_model::Transform::fill((400, 300), (1080, 1920)));
    s.restore_profile(previous).unwrap();
    assert_eq!(at(&s), fill);
    assert!(!s.engine().is_dirty(), "the collection is clean again");
    assert_eq!(s.engine().undo_label(), Some("Transform Source"), "no layout step is left");
}

#[test]
fn restoring_a_profile_keeps_a_change_made_after_its_layout() {
    let mut s = headless();
    s.run("source.add", &json!({"kind": "image", "name": "Logo", "transform": {"position": {"x": 960.0, "y": 540.0}}})).unwrap();
    s.run("scene.add", &json!({"name": "Other"})).unwrap();
    s.seal_history();
    s.mark_saved();
    let previous = s.profile().clone();
    let mut p = previous.clone();
    (p.video.base_width, p.video.base_height) = (1080, 1920);
    s.set_profile(p).unwrap();
    let other = s.collection().scenes.iter().map(|sc| sc.id).find(|id| *id != s.collection().program_scene).unwrap();
    s.run("scene.select", &json!({"scene": other.0})).unwrap();
    let shown = s.collection().program_scene;
    assert_eq!(shown, other);
    s.restore_profile(previous).unwrap();
    assert_eq!(s.collection().program_scene, shown, "the scene shown since stays");
    assert!(s.engine().is_dirty(), "the change is still unsaved");

    // A layout undone and redone before the restore is still taken back.
    s.mark_saved();
    let previous = s.profile().clone();
    let before = s.collection().clone();
    let newest = s.engine().last_step();
    let mut p = previous.clone();
    (p.video.base_width, p.video.base_height) = (1280, 720);
    s.set_profile(p).unwrap();
    s.run("edit.undo", &json!({})).unwrap();
    s.run("edit.redo", &json!({})).unwrap();
    s.restore_profile(previous).unwrap();
    assert_eq!(s.collection().scenes, before.scenes);
    assert!(!s.engine().is_dirty());
    assert_eq!(s.engine().last_step(), newest, "no step is left for the layout");
}

#[test]
fn an_undone_layout_places_no_waiting_item_that_it_left_in_place() {
    let mut s = headless();
    let mut added = Vec::new();
    for name in ["Moved", "Waiting"] {
        let r = s.run("source.add", &json!({"kind": "color", "name": name, "settings": {"width": 400, "height": 300}})).unwrap();
        let item = studiocraft_model::ItemId(r.0["item"].as_u64().unwrap());
        let source = s.collection().scenes[0].item(item).unwrap().source;
        wait_shown(&s, source);
        added.push((item, Arc::clone(&s.sources.io(source).unwrap().video)));
    }
    let ((moved, _), (waiting, video)) = (added[0].clone(), added[1].clone());
    let centered = studiocraft_model::Transform { position: studiocraft_model::Vec2::new(960.0, 540.0), ..Default::default() };
    s.run("item.transform", &json!({"item": moved.0, "transform": centered})).unwrap();
    s.run("item.transform", &json!({"item": waiting.0, "transform": studiocraft_model::Transform::default(), "fit": "fill"})).unwrap();
    s.seal_history();
    video.publish(studiocraft_plugin::VideoContent::Empty);
    let mut p = s.profile().clone();
    (p.video.base_width, p.video.base_height) = (1080, 1920);
    s.set_profile(p).unwrap();
    let at = |s: &Studio, item| s.collection().scenes[0].item(item).unwrap().transform;
    assert_ne!(at(&s, moved), centered);
    assert_eq!(at(&s, waiting), studiocraft_model::Transform::default(), "the layout left it in place");
    s.run("edit.undo", &json!({})).unwrap();
    assert_eq!(at(&s, moved), centered);
    // A move made after the undo does not bring the layout back.
    let elsewhere = studiocraft_model::Transform { position: studiocraft_model::Vec2::new(10.0, 10.0), ..Default::default() };
    s.run("item.transform", &json!({"item": moved.0, "transform": elsewhere})).unwrap();
    video.publish(studiocraft_plugin::VideoContent::Solid { rgba: [0; 4], width: 400, height: 300 });
    s.tick();
    assert_eq!(at(&s, waiting), studiocraft_model::Transform::default(), "the undo took the layout back");
}

#[test]
fn items_waiting_for_a_picture_keep_waiting_through_other_undo_steps() {
    let mut s = headless();
    let mut added = Vec::new();
    for name in ["A", "B"] {
        let r = s.run("source.add", &json!({"kind": "color", "name": name, "settings": {"width": 400, "height": 300}})).unwrap();
        let item = studiocraft_model::ItemId(r.0["item"].as_u64().unwrap());
        let source = s.collection().scenes[0].item(item).unwrap().source;
        wait_shown(&s, source);
        let fill = studiocraft_model::Transform::fill((400, 300), (1920, 1080));
        s.run("item.transform", &json!({"item": item, "transform": fill, "fit": "fill"})).unwrap();
        s.seal_history();
        added.push((item, Arc::clone(&s.sources.io(source).unwrap().video)));
    }
    let at = |s: &Studio, item| s.collection().scenes[0].item(item).unwrap().transform;
    let tall = studiocraft_model::Transform::fill((400, 300), (1080, 1920));
    let picture = || studiocraft_plugin::VideoContent::Solid { rgba: [0; 4], width: 400, height: 300 };
    let ((a, a_video), (b, b_video)) = (added[0].clone(), added[1].clone());
    a_video.publish(studiocraft_plugin::VideoContent::Empty);
    b_video.publish(studiocraft_plugin::VideoContent::Empty);
    let mut p = s.profile().clone();
    (p.video.base_width, p.video.base_height) = (1080, 1920);
    s.set_profile(p).unwrap();
    let relaid = at(&s, a);
    // A is placed first; undoing that placement leaves B waiting.
    a_video.publish(picture());
    s.tick();
    assert_eq!(at(&s, a), tall);
    s.run("edit.undo", &json!({})).unwrap();
    assert_eq!(at(&s, a), relaid);
    b_video.publish(picture());
    s.tick();
    assert_eq!(at(&s, b), tall, "B still waited");
    assert_eq!(at(&s, a), relaid, "an undone placement is not made again");
    // A waiting item that is removed and brought back by undo still waits.
    b_video.publish(studiocraft_plugin::VideoContent::Empty);
    let mut p = s.profile().clone();
    (p.video.base_width, p.video.base_height) = (1920, 1080);
    s.set_profile(p).unwrap();
    let wide = studiocraft_model::Transform::fill((400, 300), (1920, 1080));
    assert_ne!(at(&s, b), wide);
    s.run("item.remove", &json!({"item": b.0})).unwrap();
    s.tick();
    s.run("edit.undo", &json!({})).unwrap();
    let source = s.collection().scenes[0].item(b).unwrap().source;
    wait_shown(&s, source);
    s.sources.io(source).unwrap().video.publish(picture());
    s.tick();
    assert_eq!(at(&s, b), wide, "the item that came back was placed");
    // Another mode set while the item waits ends the wait.
    b_video.publish(studiocraft_plugin::VideoContent::Empty);
    s.sources.io(source).unwrap().video.publish(studiocraft_plugin::VideoContent::Empty);
    let mut p = s.profile().clone();
    (p.video.base_width, p.video.base_height) = (1080, 1920);
    s.set_profile(p).unwrap();
    let waiting = at(&s, b);
    s.run("item.transform", &json!({"item": b.0, "transform": waiting, "fit": "fit"})).unwrap();
    s.sources.io(source).unwrap().video.publish(picture());
    s.tick();
    assert_eq!(at(&s, b), waiting, "the edit ended the wait");
}

#[test]
fn restoring_a_profile_takes_back_its_layout_change_without_a_history_step() {
    let mut s = headless();
    s.run("source.add", &json!({"kind": "image", "name": "Logo", "transform": {"position": {"x": 960.0, "y": 540.0}}})).unwrap();
    s.seal_history();
    let at = |s: &Studio| s.collection().scenes[0].items[0].transform;
    let before = at(&s);
    s.mark_saved();
    let previous = s.profile().clone();
    let mut p = previous.clone();
    (p.video.base_width, p.video.base_height) = (1280, 720);
    s.set_profile(p.clone()).unwrap();
    assert_ne!(at(&s), before);
    assert!(s.engine().is_dirty());
    // The new profile could not be saved: the old one comes back with its layout, and the
    // history holds no step for either change.
    s.restore_profile(previous.clone()).unwrap();
    assert_eq!(s.canvas(), (1920, 1080));
    assert_eq!(at(&s), before);
    assert!(!s.engine().is_dirty(), "a saved collection stays saved");
    assert_eq!(s.engine().redo_label(), None, "the layout change is not left to redo");
    s.run("edit.undo", &json!({})).unwrap();
    assert!(s.collection().scenes[0].items.is_empty(), "the next undo takes back the edit before the canvas change");

    // An edit after the canvas change keeps its own step, and the restore lays the scenes out
    // again instead.
    s.run("edit.redo", &json!({})).unwrap();
    s.seal_history();
    s.set_profile(p).unwrap();
    let item = s.collection().scenes[0].items[0].id;
    s.run("item.visible", &json!({"item": item, "visible": false})).unwrap();
    s.restore_profile(previous).unwrap();
    assert_eq!(s.canvas(), (1920, 1080));
    assert!(!s.collection().scenes[0].items[0].visible, "the later edit stays");
    let t = at(&s);
    assert!((t.position.x - 960.0).abs() < 0.01 && (t.scale.x - 1.0).abs() < 0.001, "{t:?}");
}

#[test]
fn volume_changes_are_undoable_and_reach_the_collection() {
    let mut s = headless();
    s.run("source.add", &json!({"kind": "color", "name": "Back"})).unwrap();
    s.run("source.volume", &json!({"source": "Back", "gain": 0.5})).unwrap();
    let gain = |s: &Studio| s.collection().sources.iter().find(|x| x.name == "Back").map(|x| x.audio.gain);
    assert_eq!(gain(&s), Some(0.5));
    s.run("edit.undo", &json!({})).unwrap();
    assert_eq!(gain(&s), Some(1.0));
}

fn small_profile() -> Profile {
    let mut profile = Profile::default();
    profile.video.base_width = 320;
    profile.video.base_height = 180;
    profile.video.output_width = 320;
    profile.video.output_height = 180;
    profile
}

fn center(c: &Capture) -> [u8; 4] {
    let i = ((c.height / 2 * c.width + c.width / 2) * 4) as usize;
    [c.rgba[i], c.rgba[i + 1], c.rgba[i + 2], c.rgba[i + 3]]
}

#[test]
fn captures_the_program_picture() {
    let Some(gpu) = shared_gpu() else {
        eprintln!("no graphics device; skipped");
        return;
    };
    let mut s = studio_with(Some(gpu), SceneCollection::new("Test", "Scene"), small_profile());
    s.run("source.add", &json!({"kind": "color", "name": "Red", "settings": {"color": "#ff0000", "width": 320, "height": 180}})).unwrap();
    s.tick();
    // The source thread publishes its first content shortly after it starts.
    let mut last = None;
    for _ in 0..200 {
        let shot = capture(&s, View::Program).unwrap();
        assert_eq!((shot.width, shot.height, shot.rgba.len()), (320, 180, 320 * 180 * 4));
        let px = center(&shot);
        last = Some(px);
        if px == [255, 0, 0, 255] {
            break;
        }
    }
    assert_eq!(last, Some([255, 0, 0, 255]));
}

#[test]
fn scope_copies_keep_the_canvas_shape_and_stay_even() {
    assert_eq!(scope_size((1920, 1080), 480, 270), (480, 270));
    assert_eq!(scope_size((1080, 1920), 480, 270), (150, 270));
    assert_eq!(scope_size((1000, 1000), 480, 270), (270, 270));
    assert_eq!(scope_size((321, 181), 480, 270), (478, 270));
    assert_eq!(scope_size((u32::MAX, 1), 480, 270), (480, 2));
    assert_eq!(scope_size((0, 0), 0, 0), (2, 2));
}

#[test]
fn the_scope_feed_receives_small_copies_of_the_program() {
    let mut s = headless();
    let sink = Arc::new(Fifo::new(4));
    s.set_scope_feed(Some(ScopeFeed { sink: Arc::clone(&sink), max_width: 48, max_height: 27 }));
    let Some(gpu) = shared_gpu() else {
        eprintln!("no graphics device; skipped");
        return;
    };
    let mut s = studio_with(Some(gpu), SceneCollection::new("Test", "Scene"), small_profile());
    s.set_scope_feed(Some(ScopeFeed { sink: Arc::clone(&sink), max_width: 48, max_height: 27 }));
    s.tick();
    // Each capture waits for a compositor frame, which also sends the scopes their copy.
    let mut got = None;
    for _ in 0..50 {
        capture(&s, View::Program).unwrap();
        got = sink.pop();
        if got.is_some() {
            break;
        }
    }
    let f = got.expect("a scope frame arrived");
    assert_eq!((f.width, f.height), (48, 26), "320 × 180 fitted into 48 × 27 and made even");
    s.set_scope_feed(None);
}

#[test]
fn a_settled_program_shows_the_new_scene_and_its_source() {
    let Some(gpu) = shared_gpu() else {
        eprintln!("no graphics device; skipped");
        return;
    };
    let mut s = studio_with(Some(gpu), SceneCollection::new("Test", "Scene"), small_profile());
    s.run("transition.duration", &json!({"ms": 1000})).unwrap();
    s.run("scene.add", &json!({"name": "Second"})).unwrap();
    s.run("source.add", &json!({"kind": "color", "scene": "Second", "name": "Red", "settings": {"color": "#ff0000", "width": 320, "height": 180}}))
        .unwrap();
    assert!(settle(&mut s, View::Program));
    let shot = capture(&s, View::Program).unwrap();
    assert_eq!(center(&shot), [255, 0, 0, 255], "the fade has ended and the new source is drawn");
}

#[test]
fn captures_the_preview_in_studio_mode_only() {
    let Some(gpu) = shared_gpu() else {
        eprintln!("no graphics device; skipped");
        return;
    };
    let mut s = studio_with(Some(gpu), SceneCollection::new("Test", "Scene"), small_profile());
    assert_eq!(capture(&s, View::Preview), Err(StudioError::NoPreview));
    s.run("studio.toggle", &json!({})).unwrap();
    let shot = capture(&s, View::Preview).unwrap();
    assert_eq!((shot.width, shot.height), (320, 180));
}

#[test]
fn capturing_needs_the_graphics_device() {
    let s = headless();
    assert_eq!(s.capture(View::Program, Duration::from_millis(10)), Err(StudioError::NoGpu));
    assert_eq!(s.capture(View::Preview, Duration::from_millis(10)), Err(StudioError::NoGpu));
}

fn still(value: u8) -> Capture {
    Capture { width: 1, height: 1, rgba: vec![value; 4] }
}

#[test]
fn a_capture_tried_again_after_a_timeout_waits_for_the_request_it_gave_up() {
    // No frame thread runs: the test takes the requests and answers them itself.
    let shared = RenderShared::default();
    let given_up = Mutex::new(Vec::new());
    let zero = || capture::ask(&shared, &given_up, View::Program, Duration::ZERO);
    for _ in 0..=studiocraft_render::CAPTURE_SLOTS {
        assert_eq!(zero(), Err(StudioError::CaptureTimeout(Duration::ZERO)));
    }
    assert_eq!(shared.captures.len(), studiocraft_render::CAPTURE_SLOTS, "the try that finds the queue full adds nothing");
    // Give each queued request a channel that holds nothing, so a send that does not wait succeeds
    // only while the call is blocked waiting for that request.
    given_up.lock().unwrap().clear();
    let mut waits = Vec::new();
    for _ in 0..studiocraft_render::CAPTURE_SLOTS {
        let mut request = shared.captures.pop().unwrap();
        let (done, pending) = std::sync::mpsc::sync_channel(0);
        request.done = Some(done.clone());
        assert!(shared.captures.push(request).is_ok());
        given_up.lock().unwrap().push(pending);
        waits.push(done);
    }
    let got = std::thread::scope(|scope| {
        let again = scope.spawn(|| capture::ask(&shared, &given_up, View::Program, Duration::MAX));
        // No request is taken before the call waits for the full queue.
        while !waits.iter().any(|done| done.try_send(()).is_ok()) {
            assert!(!again.is_finished(), "the call did not wait for a request it gave up");
            std::thread::yield_now();
        }
        // The queued requests now hold the only senders. The send above ended the wait for one of
        // them, and the call waits for the other until it is taken.
        drop(waits);
        // Every request is taken and answered, so the waiting call always returns.
        let mut taken = 0;
        while !again.is_finished() {
            if let Some(request) = shared.captures.pop() {
                taken += 1;
                let _ = request.reply.send(Ok(still(taken)));
            }
            std::thread::yield_now();
        }
        again.join().unwrap()
    });
    // The frame thread takes requests in order, so the third one taken is the call's own.
    assert_eq!(got, Ok(still(3)), "the picture comes from a request made after an earlier one was taken");
    assert!(shared.captures.is_empty());
    assert_eq!(zero(), Err(StudioError::CaptureTimeout(Duration::ZERO)));
    assert_eq!(given_up.lock().unwrap().len(), 1, "the requests taken are dropped and only the new one is kept");
}

#[test]
fn a_request_given_up_keeps_no_picture_and_is_dropped_once_taken() {
    let shared = RenderShared::default();
    let given_up = Mutex::new(Vec::new());
    assert_eq!(capture::ask(&shared, &given_up, View::Preview, Duration::ZERO), Err(StudioError::CaptureTimeout(Duration::ZERO)));
    let asked = shared.captures.pop().unwrap();
    assert_eq!(asked.view, View::Preview);
    assert!(asked.reply.send(Ok(still(3))).is_err(), "a picture that arrives after its caller gave up is not kept");
    drop(asked);
    assert_eq!(given_up.lock().unwrap().len(), 1);
    assert_eq!(capture::ask(&shared, &given_up, View::Preview, Duration::ZERO), Err(StudioError::CaptureTimeout(Duration::ZERO)));
    assert_eq!(shared.captures.len(), 1);
    assert_eq!(given_up.lock().unwrap().len(), 1, "the request taken is dropped and only the new one is kept");
}

#[test]
fn a_request_has_a_waiter_until_its_picture_can_no_longer_be_taken() {
    let shared = Arc::new(RenderShared::default());
    let given_up = Mutex::new(Vec::new());
    let tries = capture::Tries::new();
    let timed_out = Err(StudioError::CaptureTimeout(Duration::ZERO));
    let waiters = |request: &studiocraft_render::CaptureRequest| request.waiter.as_ref().map(std::sync::Weak::strong_count);
    assert_eq!(capture::ask(&shared, &given_up, View::Program, Duration::ZERO), timed_out);
    assert_eq!(waiters(&shared.captures.pop().unwrap()), Some(0), "a capture that is not a try gives its picture up");
    assert_eq!(capture::ask_again(&shared, &given_up, View::Program, Duration::ZERO, &tries), timed_out);
    let asked = shared.captures.pop().unwrap();
    assert_eq!(waiters(&asked), Some(1), "the series can still take the picture");
    drop(tries);
    assert_eq!(waiters(&asked), Some(0), "dropping the series gives its pictures up");
}

#[test]
fn a_capture_asks_at_once_while_the_queue_has_room() {
    let shared = RenderShared::default();
    let given_up = Mutex::new(Vec::new());
    assert_eq!(capture::ask(&shared, &given_up, View::Program, Duration::ZERO), Err(StudioError::CaptureTimeout(Duration::ZERO)));
    // The earlier request is still in the queue, which has room for one more.
    assert_eq!(capture::ask(&shared, &given_up, View::Preview, Duration::ZERO), Err(StudioError::CaptureTimeout(Duration::ZERO)));
    assert_eq!(shared.captures.len(), 2, "the call asked without waiting for the earlier request");
    assert_eq!(given_up.lock().unwrap().len(), 2);
    // Once the frame thread has taken the earlier request, the next call drops it.
    let mut reading = shared.captures.pop().unwrap();
    assert_eq!(reading.view, View::Program);
    reading.done = None;
    drop(shared.captures.pop());
    assert_eq!(capture::ask(&shared, &given_up, View::Program, Duration::ZERO), Err(StudioError::CaptureTimeout(Duration::ZERO)));
    assert_eq!(given_up.lock().unwrap().len(), 1, "only the new request is kept");
    drop(reading);
}

#[test]
fn a_capture_whose_time_ran_out_does_not_ask() {
    let shared = RenderShared::default();
    let given_up = Mutex::new(Vec::new());
    assert_eq!(capture::ask(&shared, &given_up, View::Program, Duration::ZERO), Err(StudioError::CaptureTimeout(Duration::ZERO)));
    // The frame thread has taken the earlier request, but the call's end has passed before it looks.
    drop(shared.captures.pop().unwrap());
    let timeout = Duration::from_secs(1);
    let got = capture::ask_by(&shared, &given_up, View::Program, timeout, Some(Instant::now()));
    assert_eq!(got, Err(StudioError::CaptureTimeout(timeout)));
    assert!(shared.captures.is_empty(), "no request is left that nobody waits for");
    assert!(given_up.lock().unwrap().is_empty(), "the request taken is dropped and no new one is kept");
}

#[test]
fn a_try_takes_the_late_answer_to_an_earlier_try_of_its_series() {
    // No frame thread runs: the test takes the request and answers it itself, after two tries
    // have timed out, as when one frame round trip takes longer than a try's wait.
    let shared = Arc::new(RenderShared::default());
    let given_up = Mutex::new(Vec::new());
    let tries = capture::Tries::new();
    let timed_out = Err(StudioError::CaptureTimeout(Duration::ZERO));
    assert_eq!(capture::ask_again(&shared, &given_up, View::Program, Duration::ZERO, &tries), timed_out);
    let first = shared.captures.pop().unwrap();
    assert_eq!(capture::ask_again(&shared, &given_up, View::Program, Duration::ZERO, &tries), timed_out);
    assert!(shared.captures.is_empty(), "a try waiting for the earlier answer adds no request");
    first.reply.send(Ok(still(1))).unwrap();
    assert_eq!(capture::ask_again(&shared, &given_up, View::Program, Duration::ZERO, &tries), Ok(still(1)));
    assert!(shared.captures.is_empty(), "the try that takes the earlier answer does not ask again");
    assert_eq!(capture::ask_again(&shared, &given_up, View::Program, Duration::ZERO, &tries), timed_out);
    assert_eq!(shared.captures.len(), 1, "with the earlier answer taken, the next try asks");
}

#[test]
fn a_try_returns_the_error_its_earlier_try_was_answered_with() {
    let shared = Arc::new(RenderShared::default());
    let given_up = Mutex::new(Vec::new());
    let tries = capture::Tries::new();
    assert_eq!(capture::ask_again(&shared, &given_up, View::Program, Duration::ZERO, &tries), Err(StudioError::CaptureTimeout(Duration::ZERO)));
    let error = studiocraft_render::RenderError::Device("the copy failed".into());
    let expected = Err(StudioError::Gpu(error.to_string()));
    shared.captures.pop().unwrap().reply.send(Err(error)).unwrap();
    assert_eq!(capture::ask_again(&shared, &given_up, View::Program, Duration::ZERO, &tries), expected);
    assert!(shared.captures.is_empty());
    assert_eq!(capture::ask_again(&shared, &given_up, View::Program, Duration::ZERO, &tries), Err(StudioError::CaptureTimeout(Duration::ZERO)));
    assert_eq!(shared.captures.len(), 1, "with the earlier answer taken, the next try asks");
}

#[test]
fn a_try_drops_late_answers_that_are_not_its_own() {
    let shared = Arc::new(RenderShared::default());
    let given_up = Mutex::new(Vec::new());
    let tries = capture::Tries::new();
    let timed_out = Err(StudioError::CaptureTimeout(Duration::ZERO));
    // Each try below leaves the late answer before it alone, asks again and times out. Whether the
    // late answer found a receiver that kept it:
    let answer_late = |value| shared.captures.pop().unwrap().reply.send(Ok(still(value))).is_ok();
    // An answer to a capture that is not a try of any series.
    assert_eq!(capture::ask(&shared, &given_up, View::Program, Duration::ZERO), timed_out);
    assert!(!answer_late(1), "a capture that is not a try keeps no picture");
    assert_eq!(capture::ask_again(&shared, &given_up, View::Program, Duration::ZERO, &tries), timed_out);
    // An answer to a try of the same series for the other view.
    assert!(answer_late(2), "a try keeps the receiver of its picture");
    assert_eq!(capture::ask_again(&shared, &given_up, View::Preview, Duration::ZERO, &tries), timed_out);
    // An answer to a try of another series.
    assert!(answer_late(3));
    assert_eq!(capture::ask_again(&shared, &given_up, View::Preview, Duration::ZERO, &capture::Tries::new()), timed_out);
    assert_eq!(shared.captures.len(), 1, "the last try asked again");
    // The series still holds the answer to its try of the program.
    assert_eq!(capture::ask_again(&shared, &given_up, View::Program, Duration::ZERO, &tries), Ok(still(2)));
    assert_eq!(shared.captures.len(), 1);
}

#[test]
fn a_late_picture_is_freed_once_its_series_is_dropped() {
    let shared = Arc::new(RenderShared::default());
    let given_up = Mutex::new(Vec::new());
    let tries = capture::Tries::new();
    assert_eq!(capture::ask_again(&shared, &given_up, View::Program, Duration::ZERO, &tries), Err(StudioError::CaptureTimeout(Duration::ZERO)));
    let request = shared.captures.pop().unwrap();
    drop(tries);
    assert!(request.reply.send(Ok(still(1))).is_err(), "no receiver is left to hold the picture");
    assert_eq!(given_up.lock().unwrap().len(), 1, "the request still counts as given up");
}

#[test]
fn a_try_does_not_take_an_answer_from_a_replaced_compositor() {
    let original = Arc::new(RenderShared::default());
    let original_given_up = Mutex::new(Vec::new());
    let tries = capture::Tries::new();
    let timed_out = Err(StudioError::CaptureTimeout(Duration::ZERO));
    assert_eq!(capture::ask_again(&original, &original_given_up, View::Program, Duration::ZERO, &tries), timed_out);
    original.captures.pop().unwrap().reply.send(Ok(still(1))).unwrap();

    let replacement = Arc::new(RenderShared::default());
    let replacement_given_up = Mutex::new(Vec::new());
    assert_eq!(capture::ask_again(&replacement, &replacement_given_up, View::Program, Duration::ZERO, &tries), timed_out);
    assert_eq!(replacement.captures.len(), 1);
    // While the first compositor still exists, its answer stays with the series.
    assert_eq!(capture::ask_again(&original, &original_given_up, View::Program, Duration::ZERO, &tries), Ok(still(1)));
}

#[test]
fn a_try_takes_its_earlier_answer_after_another_capture_ran_in_between() {
    let shared = Arc::new(RenderShared::default());
    let given_up = Mutex::new(Vec::new());
    let tries = capture::Tries::new();
    let timed_out = Err(StudioError::CaptureTimeout(Duration::ZERO));
    assert_eq!(capture::ask_again(&shared, &given_up, View::Program, Duration::ZERO, &tries), timed_out);
    // The frame thread has taken the try's request and is still reading the picture back.
    let mut reading = shared.captures.pop().unwrap();
    reading.done = None;
    assert_eq!(capture::ask(&shared, &given_up, View::Program, Duration::ZERO), timed_out);
    reading.reply.send(Ok(still(1))).unwrap();
    assert_eq!(capture::ask_again(&shared, &given_up, View::Program, Duration::ZERO, &tries), Ok(still(1)));
    assert_eq!(shared.captures.len(), 1, "only the capture in between asked");
}

#[test]
fn png_scales_down_keeping_the_aspect() {
    let shot = Capture { width: 1920, height: 1080, rgba: vec![200; 1920 * 1080 * 4] };
    let bytes = capture::png(&shot, 960).unwrap();
    let img = image::load_from_memory(&bytes).unwrap();
    assert_eq!((img.width(), img.height()), (960, 540));
    let full = image::load_from_memory(&capture::png(&shot, 0).unwrap()).unwrap();
    assert_eq!((full.width(), full.height()), (1920, 1080));
    assert_eq!(capture::scaled_size(8192, 4096, 0), (4096, 2048), "capped at 4096");
    assert_eq!(capture::scaled_size(640, 360, 960), (640, 360), "never scaled up");
}

#[test]
fn png_refuses_a_buffer_that_does_not_match_its_size() {
    let short = Capture { width: 4, height: 4, rgba: vec![0; 4 * 4 * 4 - 1] };
    let why = message!("a {width} x {height} picture cannot hold {count} bytes", width = 4, height = 4, count = 63);
    let e = capture::png(&short, 0).unwrap_err();
    assert_eq!(e, StudioError::Image(why.clone()));
    assert_eq!(e.to_string(), "the picture could not be encoded: a 4 x 4 picture cannot hold 63 bytes");
    assert_eq!(Message::from(e).args(), [("error", message::Value::Message(why))], "the interface translates the reason too");
    let long = Capture { width: 4, height: 4, rgba: vec![0; 4 * 4 * 4 + 4] };
    assert!(matches!(capture::png(&long, 0), Err(StudioError::Image(_))));
    let empty = Capture { width: 0, height: 4, rgba: vec![] };
    assert!(matches!(capture::png(&empty, 0), Err(StudioError::Image(_))));
    let huge = Capture { width: u32::MAX, height: u32::MAX, rgba: vec![0; 16] };
    assert!(matches!(capture::png(&huge, 0), Err(StudioError::Image(_))));
}

/// Records one second of a color source to a file through ffmpeg, when a graphics device and
/// ffmpeg are present.
#[test]
fn records_a_file() {
    let Some(gpu) = shared_gpu() else {
        eprintln!("no graphics device; skipped");
        return;
    };
    if studiocraft_platform::ffmpeg::locate("").is_err() {
        eprintln!("no ffmpeg; skipped");
        return;
    }
    let dir = std::env::temp_dir().join(format!("studiocraft-record-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut profile = Profile::default();
    profile.video.base_width = 320;
    profile.video.base_height = 180;
    profile.video.output_width = 320;
    profile.video.output_height = 180;
    profile.output.folder = dir.to_string_lossy().into_owned();
    let mut s = studio_with(Some(gpu), SceneCollection::new("Test", "Scene"), profile);
    s.run("source.add", &json!({"kind": "color", "name": "Back", "settings": {"color": "#3366cc", "width": 320, "height": 180}})).unwrap();
    s.run("record.start", &json!({})).unwrap();
    let state = s.output(OutputKind::Recording).unwrap();
    assert!(state.active);
    assert!(state.target.ends_with(".mkv"), "{}", state.target);
    let (marker, _) = s.run("record.marker", &json!({"name": "Goal"})).unwrap();
    assert_eq!(marker["name"], json!("Goal"));
    // Each capture waits for a compositor frame, which also sends the recording its frame: one
    // second of frames at the profile's 30 frames a second.
    for _ in 0..30 {
        capture(&s, View::Program).unwrap();
    }
    s.tick();
    s.run("record.stop", &json!({})).unwrap();
    // Wait for the recording and its marker file to be finished, as the studio does when it closes.
    s.outputs.stop_all_blocking();
    assert!(!s.outputs.take_unfinished(OutputKind::Recording, &state.target), "the recording finishes cleanly");
    let now = s.clock.now();
    s.finish_recording_markers_blocking(now);
    let size = std::fs::metadata(&state.target).map(|m| m.len()).unwrap_or(0);
    assert!(size > 1000, "{} is {size} bytes", state.target);
    let notices = s.take_notices();
    assert!(notices.iter().any(|n| n.text().starts_with("Markers saved") && !n.error), "the marker file is written");
    let timeline = std::fs::read_to_string(std::path::Path::new(&state.target).with_extension("otio")).unwrap();
    assert!(timeline.contains("\"Goal\""), "{timeline}");
    drop(s);
    let _ = std::fs::remove_dir_all(&dir);
}

mod monitoring {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use studiocraft_platform::PlatformError;
    use studiocraft_platform::audio::{AudioSink, Fill, Format, OnError, Playing};

    use super::*;

    /// A stand-in for the system's output devices: it lists `default` and `Headphones`, and
    /// refuses to open while `refuse` is set.
    #[derive(Default)]
    struct FakeSink {
        opened: Mutex<Vec<String>>,
        callbacks: Mutex<Vec<(Fill, OnError)>>,
        refuse: AtomicBool,
        live: Arc<AtomicUsize>,
    }

    struct FakePlaying(Arc<AtomicUsize>);

    impl Playing for FakePlaying {
        fn format(&self) -> Format {
            Format { rate: 44_100, channels: 2 }
        }
    }

    impl Drop for FakePlaying {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl AudioSink for FakeSink {
        fn play(&self, id: &str, fill: Fill, on_error: OnError) -> Result<Box<dyn Playing>, PlatformError> {
            if self.refuse.load(Ordering::SeqCst) {
                return Err(PlatformError::Failed("the device is busy".into()));
            }
            if !["default", "Headphones"].contains(&id) {
                return Err(PlatformError::NotFound(format!("the audio device \u{201c}{id}\u{201d}")));
            }
            self.opened.lock().unwrap().push(id.to_owned());
            self.callbacks.lock().unwrap().push((fill, on_error));
            self.live.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(FakePlaying(Arc::clone(&self.live))))
        }
    }

    impl FakeSink {
        fn opened(&self) -> Vec<String> {
            self.opened.lock().unwrap().clone()
        }

        fn live(&self) -> usize {
            self.live.load(Ordering::SeqCst)
        }
    }

    /// A studio with the default collection (Desktop audio and Microphone), playing on a fake.
    fn studio() -> (Studio, Arc<FakeSink>) {
        let mut s = studio_with(None, default_collection("Test"), Profile::default());
        let sink = Arc::new(FakeSink::default());
        s.set_audio_sink(Arc::clone(&sink) as Arc<dyn AudioSink>);
        s.take_notices();
        (s, sink)
    }

    fn monitor(s: &mut Studio, source: &str, mode: &str) {
        s.run("source.monitor", &json!({"source": source, "mode": mode})).unwrap();
    }

    fn errors(s: &mut Studio) -> Vec<String> {
        s.take_notices().into_iter().filter(|n| n.error && n.template.starts_with("Audio monitoring")).map(|n| n.text()).collect()
    }

    #[test]
    fn safe_mode_keeps_the_monitoring_device_closed_until_it_is_left() {
        let ffmpeg: FfmpegSetting = Arc::new(RwLock::new(String::new()));
        let captions = Arc::new(CaptionBoard::new());
        let registry = Arc::new(builtin_registry(&ffmpeg, &captions).unwrap());
        let mut s = Studio::new_in_safe_mode(None, default_collection("Test"), Profile::default(), registry, ffmpeg, captions);
        let sink = Arc::new(FakeSink::default());
        s.set_audio_sink(Arc::clone(&sink) as Arc<dyn AudioSink>);
        monitor(&mut s, "Microphone", "monitor_only");
        assert!(sink.opened().is_empty() && s.monitoring().is_none(), "a monitored source opens no device in Safe Mode");
        s.leave_safe_mode();
        assert_eq!(sink.opened(), ["default"]);
    }

    #[test]
    fn the_device_is_open_while_a_source_is_monitored() {
        let (mut s, sink) = studio();
        assert!(sink.opened().is_empty() && s.monitoring().is_none(), "nothing is monitored at first");
        monitor(&mut s, "Microphone", "monitor_only");
        assert_eq!(sink.opened(), ["default"]);
        assert_eq!(s.monitoring(), Some(Format { rate: 44_100, channels: 2 }));
        let state = s.state_json();
        assert_eq!(state["monitoring"], json!({"device": "default", "playing": true, "rate": 44_100, "channels": 2}), "{state}");
        monitor(&mut s, "Desktop audio", "monitor_and_output");
        monitor(&mut s, "Microphone", "off");
        assert_eq!((sink.opened().len(), sink.live()), (1, 1), "the device stays open while one source is monitored");
        monitor(&mut s, "Desktop audio", "off");
        assert_eq!(sink.live(), 0, "the last source off closes the device");
        assert_eq!(s.state_json()["monitoring"], json!({"device": "default", "playing": false}));
        s.run("edit.undo", &json!({})).unwrap();
        assert_eq!((sink.opened().len(), sink.live()), (2, 1), "undo opens it again");
        assert!(errors(&mut s).is_empty());
    }

    #[test]
    fn a_new_monitoring_device_takes_over_and_an_unknown_one_is_reported() {
        let (mut s, sink) = studio();
        monitor(&mut s, "Microphone", "monitor_and_output");
        let mut p = s.profile().clone();
        p.audio.monitoring_device = "Headphones".into();
        s.set_profile(p.clone()).unwrap();
        assert_eq!(sink.opened(), ["default", "Headphones"]);
        assert_eq!(sink.live(), 1, "the default device was closed");
        p.audio.monitoring_device = "Gone".into();
        s.set_profile(p.clone()).unwrap();
        assert_eq!(sink.live(), 0);
        let e = errors(&mut s);
        assert!(matches!(e.as_slice(), [m] if m.contains("Gone")), "{e:?}");
        s.run("source.volume", &json!({"source": "Microphone", "gain": 0.5})).unwrap();
        assert!(errors(&mut s).is_empty(), "the missing device is not tried on every change");
        assert_eq!(s.state_json()["monitoring"]["playing"], json!(false));
        p.audio.monitoring_device = "default".into();
        s.set_profile(p).unwrap();
        assert_eq!(sink.live(), 1);
    }

    #[test]
    fn a_device_that_fails_to_open_is_reported_and_tried_again_after_a_change() {
        let (mut s, sink) = studio();
        sink.refuse.store(true, Ordering::SeqCst);
        monitor(&mut s, "Microphone", "monitor_only");
        assert_eq!(errors(&mut s), ["Audio monitoring could not start: the device is busy"]);
        assert!(s.monitoring().is_none());
        sink.refuse.store(false, Ordering::SeqCst);
        s.run("source.mute", &json!({"source": "Microphone", "muted": true})).unwrap();
        assert_eq!(sink.live(), 0, "a failed device is not opened again on an unrelated change");
        monitor(&mut s, "Desktop audio", "monitor_only");
        assert_eq!(sink.live(), 0, "nor when another source is monitored as well");
        monitor(&mut s, "Microphone", "off");
        monitor(&mut s, "Desktop audio", "off");
        monitor(&mut s, "Microphone", "monitor_only");
        assert_eq!(sink.live(), 1, "turning monitoring off and on tries again");
    }

    #[test]
    fn a_device_that_fails_while_playing_stops_monitoring_and_the_studio_runs_on() {
        let (mut s, sink) = studio();
        monitor(&mut s, "Microphone", "monitor_only");
        {
            let mut callbacks = sink.callbacks.lock().unwrap();
            let (fill, on_error) = callbacks.last_mut().unwrap();
            let mut out = vec![9.0f32; 512];
            fill(&mut out, Format { rate: 44_100, channels: 2 });
            assert!(out.iter().all(|v| *v == 0.0), "the device plays silence before the mix arrives");
            on_error("the device was unplugged".into());
        }
        s.tick();
        assert_eq!(errors(&mut s), ["Audio monitoring stopped: the device was unplugged"]);
        assert_eq!(sink.live(), 0);
        s.tick();
        s.run("source.volume", &json!({"source": "Microphone", "gain": 0.25})).unwrap();
        assert_eq!((sink.opened().len(), sink.live()), (1, 0), "the failed device is not opened again on its own");
        assert_eq!(s.collection().source_by_name("Microphone").map(|m| m.audio.monitor), Some(studiocraft_model::MonitorMode::MonitorOnly));
        let mut p = s.profile().clone();
        p.audio.monitoring_device = "Headphones".into();
        s.set_profile(p).unwrap();
        assert_eq!(sink.live(), 1, "another device opens");
    }
}

#[test]
fn loudness_readings_are_numbers_or_null_with_the_target() {
    use studiocraft_engine::mixer::LoudnessReading;
    use studiocraft_model::LoudnessTarget;
    let target = LoudnessTarget::default();
    let silent = LoudnessReading {
        momentary_lufs: f64::NEG_INFINITY,
        short_term_lufs: f64::NEG_INFINITY,
        integrated_lufs: f64::NEG_INFINITY,
        range_lu: 0.0,
        true_peak_dbtp: f64::NEG_INFINITY,
        generation: 0,
    };
    assert_eq!(
        loudness_json(&silent, &target),
        json!({
            "momentary_lufs": null, "short_term_lufs": null, "integrated_lufs": null, "range_lu": 0.0, "true_peak_dbtp": null,
            "generation": 0, "target": {"low_lufs": -18.0, "high_lufs": -14.0},
        })
    );
    let playing = LoudnessReading {
        momentary_lufs: -15.5,
        short_term_lufs: -16.25,
        integrated_lufs: -17.0,
        range_lu: 4.5,
        true_peak_dbtp: -1.5,
        generation: 940,
    };
    let v = loudness_json(&playing, &LoudnessTarget { low_lufs: -24.0, high_lufs: -22.0 });
    assert_eq!(
        v,
        json!({
            "momentary_lufs": -15.5, "short_term_lufs": -16.25, "integrated_lufs": -17.0, "range_lu": 4.5, "true_peak_dbtp": -1.5,
            "generation": 940, "target": {"low_lufs": -24.0, "high_lufs": -22.0},
        })
    );
    let nan = LoudnessReading { momentary_lufs: f64::NAN, true_peak_dbtp: f64::INFINITY, ..playing };
    let v = loudness_json(&nan, &target);
    assert_eq!((v["momentary_lufs"].clone(), v["true_peak_dbtp"].clone()), (json!(null), json!(null)), "only numbers JSON can hold");
}

#[test]
fn audio_loudness_reports_the_mix_and_the_profile_target() {
    let mut s = headless();
    let (v, ui) = s.run("audio.loudness", &json!({})).unwrap();
    assert!(ui.is_none());
    assert_eq!(v["target"], json!({"low_lufs": -18.0, "high_lufs": -14.0}), "the default band: {v}");
    for key in ["momentary_lufs", "short_term_lufs", "integrated_lufs", "range_lu", "true_peak_dbtp", "generation"] {
        assert!(v.get(key).is_some(), "{key} in {v}");
    }
    let mut p = s.profile().clone();
    p.audio.loudness_target = studiocraft_model::LoudnessTarget { low_lufs: -24.0, high_lufs: -22.0 };
    s.set_profile(p.clone()).unwrap();
    let (v, _) = s.run("audio.loudness", &json!({})).unwrap();
    assert_eq!(v["target"], json!({"low_lufs": -24.0, "high_lufs": -22.0}), "the profile in use");
    for (low_lufs, high_lufs) in [(-14.0, -18.0), (-70.0, -14.0), (f64::NAN, -14.0)] {
        let mut wrong = p.clone();
        wrong.audio.loudness_target = studiocraft_model::LoudnessTarget { low_lufs, high_lufs };
        let e = s.set_profile(wrong).unwrap_err().to_string();
        assert!(e.contains("loudness target"), "{e}");
    }
    assert_eq!(s.profile().audio.loudness_target, p.audio.loudness_target, "a refused band leaves the profile as it was");
    assert!(s.run("audio.loudness", &json!({"reset": true})).is_err(), "an unknown parameter is an error");
}

#[test]
fn collections_are_saved_to_and_opened_from_a_path() {
    let dir = std::env::temp_dir().join(format!("studiocraft-collection-file-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("show.json");
    let mut s = headless();
    s.run("scene.add", &json!({"name": "Second"})).unwrap();
    assert!(s.engine().is_dirty());
    s.save_collection(&path).unwrap();
    assert!(!s.engine().is_dirty(), "saving marks the collection saved");

    let mut other = headless();
    other.run("scene.add", &json!({"name": "Undo me"})).unwrap();
    other.open_collection(&path).unwrap();
    assert!(other.collection().scene_by_name("Second").is_some());
    assert!(other.collection().scene_by_name("Undo me").is_none());
    assert!(other.run("edit.undo", &json!({})).is_ok());
    assert!(other.collection().scene_by_name("Second").is_some(), "the history starts empty");

    let before = other.collection().clone();
    assert!(matches!(other.open_collection(&dir.join("absent.json")), Err(FileError::Io { .. })));
    assert_eq!(other.collection(), &before, "a failed open keeps the collection");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A device on wgpu's noop backend, which opens without a GPU.
fn noop_gpu() -> Gpu {
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::NOOP;
    desc.backend_options.noop = wgpu::NoopBackendOptions { enable: true, ..Default::default() };
    Gpu::open_on(wgpu::Instance::new(desc), &studiocraft_render::device::Preference::Software).unwrap().0
}

#[test]
fn a_lost_device_the_studio_opened_is_opened_again() {
    let gpu = noop_gpu();
    let mut s = studio_with(Some(gpu.clone()), SceneCollection::new("Test", "Scene"), Profile::default());
    s.take_notices();
    gpu.device.destroy();
    s.tick();
    let notices = s.take_notices();
    let templates: Vec<&str> = notices.iter().map(|n| n.template).collect();
    assert!(templates.contains(&"The graphics device stopped working: {error}"), "{templates:?}");
    assert!(templates.contains(&"Drawing again on {adapter}"), "{templates:?}");
    let now = s.gpu().unwrap();
    assert!(!now.is_lost(), "a new device draws");
    assert!(gpu.is_lost());
    assert!(s.gpu_lost().is_none());
}

#[test]
fn a_lost_window_device_waits_for_the_window() {
    // A device the studio did not open, like the window's.
    let opened = noop_gpu();
    let gpu = Gpu::new(opened.device.clone(), opened.queue.clone());
    assert!(!gpu.can_reopen());
    let mut s = studio_with(Some(gpu.clone()), SceneCollection::new("Test", "Scene"), Profile::default());
    s.take_notices();
    gpu.device.destroy();
    s.tick();
    assert!(s.gpu_lost().is_some(), "the loss is reported");
    assert!(s.views().is_none(), "nothing is drawn with the lost device");
    let stopped = s.take_notices().iter().filter(|n| n.template == "The graphics device stopped working: {error}").count();
    assert_eq!(stopped, 1);
    s.tick();
    assert!(s.take_notices().is_empty(), "the loss is reported once");
    // a video change does not start drawing on the lost device
    let mut p = Profile::default();
    p.video.base_width = 640;
    p.video.base_height = 360;
    assert!(s.set_profile(p).is_ok());
    assert!(s.views().is_none(), "no compositor is made on the lost device");
    s.set_gpu(Some(noop_gpu()));
    assert!(s.gpu_lost().is_none(), "a new device replaces it");
}

#[test]
fn the_outputs_stop_when_the_device_is_lost() {
    // the window's device, and one the studio opened and opens again
    for window in [true, false] {
        let opened = noop_gpu();
        let gpu = if window { Gpu::new(opened.device.clone(), opened.queue.clone()) } else { opened };
        let mut s = studio_with(Some(gpu.clone()), SceneCollection::new("Test", "Scene"), Profile::default());
        s.start_output(OutputKind::Replay).unwrap();
        assert!(s.output(OutputKind::Replay).is_some_and(|o| o.active));
        gpu.device.destroy();
        s.tick();
        assert!(s.output(OutputKind::Replay).is_none_or(|o| !o.active), "no output runs on without a picture (window {window})");
    }
}

#[test]
fn a_vaapi_encoder_chosen_by_name_is_tested_for_its_render_node() {
    let dir = std::env::temp_dir().join(format!("studiocraft-vaapi-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let fake = dir.join("ffmpeg-not-a-program");
    std::fs::write(&fake, b"not a program").unwrap();
    let mut p = Profile::default();
    p.output.ffmpeg_path = fake.to_string_lossy().into_owned();
    p.output.video_encoder = "vaapi_h264".into();
    p.output.folder = dir.to_string_lossy().into_owned();
    let mut s = studio_with(Some(noop_gpu()), SceneCollection::new("Test", "Scene"), p);
    s.start_output(OutputKind::Recording).unwrap();
    assert!(s.testing_hardware(OutputKind::Recording));
    s.stop_output(OutputKind::Recording);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hardware_encoder_tests_run_off_the_calling_thread_and_a_second_toggle_cancels_them() {
    // A file that is not a program: every test finds no ffmpeg at once.
    let dir = std::env::temp_dir().join(format!("studiocraft-hwenc-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let fake = dir.join("ffmpeg-not-a-program");
    std::fs::write(&fake, b"not a program").unwrap();
    let mut p = Profile::default();
    p.output.ffmpeg_path = fake.to_string_lossy().into_owned();
    p.output.video_encoder = "hardware".into();
    p.output.folder = dir.to_string_lossy().into_owned();
    let mut s = studio_with(Some(noop_gpu()), SceneCollection::new("Test", "Scene"), p);
    s.start_output(OutputKind::Recording).unwrap();
    assert!(s.testing_hardware(OutputKind::Recording), "the start returns while the tests run");
    let waiting = s.output(OutputKind::Recording).unwrap();
    assert!(!waiting.active && waiting.status == studiocraft_plugin::OutputStatus::Starting, "the output bar shows Starting");
    while s.testing_hardware(OutputKind::Recording) {
        s.tick();
        std::thread::yield_now();
    }
    let notices = s.take_notices();
    assert!(notices.iter().any(|n| n.template == "No hardware encoder passed its test; using {encoder}"), "{notices:?}");
    s.stop_output(OutputKind::Recording);
    s.take_notices();
    s.toggle_output(OutputKind::Recording).unwrap();
    assert!(s.testing_hardware(OutputKind::Recording));
    s.toggle_output(OutputKind::Recording).unwrap();
    assert!(!s.testing_hardware(OutputKind::Recording), "a second toggle cancels the tests");
    s.tick();
    assert!(s.output(OutputKind::Recording).is_none_or(|o| !o.active), "a canceled start records nothing");
    assert!(s.take_notices().iter().all(|n| n.template != "No hardware encoder passed its test; using {encoder}"));
    // A setting changed while the tests run: the result for the old setting is not used.
    s.toggle_output(OutputKind::Recording).unwrap();
    let mut software = s.profile().clone();
    software.output.hardware_encoder = "software".into();
    s.set_profile(software).unwrap();
    while s.testing_hardware(OutputKind::Recording) {
        s.tick();
        std::thread::yield_now();
    }
    let notices = s.take_notices();
    assert!(notices.iter().all(|n| n.template != "No hardware encoder passed its test; using {encoder}"), "{notices:?}");
    s.stop_output(OutputKind::Recording);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A studio whose stream sends to `a` with a session key while `b` is off, and whose recording and
/// stream both test the hardware encoders in this process.
fn studio_with_two_destinations() -> Studio {
    use studiocraft_model::{Destination, KeyRef};
    let mut p = Profile::default();
    p.output.ffmpeg_path = std::env::temp_dir().join("studiocraft-ffmpeg-missing").to_string_lossy().into_owned();
    p.output.video_encoder = "hardware".into();
    p.output.format = studiocraft_model::RecordingFormat::Mkv;
    p.stream.video_encoder = "hardware".into();
    p.stream.destinations = vec![
        Destination { id: "a".into(), server: "rtmp://127.0.0.1/a".into(), key: KeyRef::Held("a".into()), ..Destination::default() },
        Destination { id: "b".into(), server: "rtmp://127.0.0.1/live/b".into(), enabled: false, ..Destination::default() },
    ];
    let mut s = studio_with(Some(noop_gpu()), SceneCollection::new("Test", "Scene"), p);
    s.hold_stream_key("a", "first");
    s
}

/// Changes the destination at `i` of the profile `s` uses.
fn change_destination(s: &mut Studio, i: usize, f: impl FnOnce(&mut studiocraft_model::Destination)) {
    let mut p = s.profile().clone();
    f(&mut p.stream.destinations[i]);
    s.set_profile(p).unwrap();
}

#[test]
fn a_stream_waiting_for_its_encoder_tests_is_canceled_when_its_destinations_change() {
    type Change = fn(&mut Studio);
    let changes: [(&str, Change); 4] = [
        ("another one is turned on", |s| change_destination(s, 1, |d| d.enabled = true)),
        ("the server of one that is on changes", |s| change_destination(s, 0, |d| d.server = "rtmp://127.0.0.1/c".into())),
        ("the session key of one that is on changes", |s| s.hold_stream_key("a", "second")),
        ("the only one is turned off", |s| change_destination(s, 0, |d| d.enabled = false)),
    ];
    for (what, change) in changes {
        let mut s = studio_with_two_destinations();
        let lock = s.hardware_test_lock();
        // The tests cannot end while this is held.
        let _tests_wait = lock.lock().unwrap();
        s.start_output(OutputKind::Recording).unwrap();
        s.start_output(OutputKind::Streaming).unwrap();
        s.tick();
        assert!(s.testing_hardware(OutputKind::Streaming), "{what}: the stream waits for its tests");
        s.take_notices();
        change(&mut s);
        s.tick();
        assert!(!s.testing_hardware(OutputKind::Streaming), "{what}: the start is canceled");
        assert!(s.output(OutputKind::Streaming).is_none(), "{what}: no stream starts");
        let canceled = s.take_notices().iter().filter(|n| n.template == outputs::DESTINATIONS_CHANGED && n.error).count();
        assert_eq!(canceled, 1, "{what}: one message says so");
        assert!(s.testing_hardware(OutputKind::Recording), "{what}: a recording goes to no destination and still starts");
    }
}

#[test]
fn a_waiting_stream_goes_on_when_what_it_sends_to_is_the_same_or_it_is_started_again() {
    let mut s = studio_with_two_destinations();
    let lock = s.hardware_test_lock();
    // The tests cannot end while this is held.
    let _tests_wait = lock.lock().unwrap();
    s.start_output(OutputKind::Streaming).unwrap();
    // The name of one that is on, spaces around its key, and the server of one that is off.
    change_destination(&mut s, 0, |d| d.name = "Main".into());
    s.hold_stream_key("a", " first ");
    change_destination(&mut s, 1, |d| d.server = "rtmp://127.0.0.1/c".into());
    s.tick();
    assert!(s.testing_hardware(OutputKind::Streaming), "the stream still sends to the same place");
    // A start after the change is for the destinations as they are now.
    change_destination(&mut s, 1, |d| d.enabled = true);
    s.start_output(OutputKind::Streaming).unwrap();
    s.tick();
    assert!(s.testing_hardware(OutputKind::Streaming), "the second start asked for both destinations");
    assert!(s.take_notices().iter().all(|n| n.template != outputs::DESTINATIONS_CHANGED));
    // They change once more after it, to ones no start takes.
    s.hold_stream_key("a", "");
    let e = s.start_output(OutputKind::Streaming).unwrap_err().to_string();
    assert!(e.contains("the stream key `a` for destination `a` is not set"), "{e}");
    s.tick();
    assert!(!s.testing_hardware(OutputKind::Streaming), "a change after the second start cancels it too");
}

#[test]
fn without_ffmpeg_an_mkv_recording_and_a_stream_test_the_hardware_encoders() {
    let dir = std::env::temp_dir().join(format!("studiocraft-no-ffmpeg-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut p = Profile::default();
    p.output.ffmpeg_path = dir.join("ffmpeg-missing").to_string_lossy().into_owned();
    p.output.video_encoder = "hardware".into();
    p.output.format = studiocraft_model::RecordingFormat::Mkv;
    p.output.folder = dir.to_string_lossy().into_owned();
    p.stream.video_encoder = "hardware".into();
    p.stream.primary_mut().server = "rtmp://127.0.0.1/live".into();
    let mut s = studio_with(Some(noop_gpu()), SceneCollection::new("Test", "Scene"), p.clone());
    for kind in [OutputKind::Recording, OutputKind::Streaming] {
        s.start_output(kind).unwrap();
        assert!(s.testing_hardware(kind), "{kind:?}: NVENC, Media Foundation, VideoToolbox and VA-API can still run in this process");
        while s.testing_hardware(kind) {
            s.tick();
            std::thread::yield_now();
        }
        s.stop_output(kind);
    }
    // A VA-API encoder chosen by name is tested in the process too; another named encoder needs
    // ffmpeg.
    for (named, tests) in [("vaapi_hevc", true), ("nvenc_h264", false)] {
        let mut named_p = p.clone();
        named_p.output.video_encoder = named.into();
        let mut s = studio_with(Some(noop_gpu()), SceneCollection::new("Test", "Scene"), named_p);
        match s.start_output(OutputKind::Recording) {
            Ok(()) => assert!(tests && s.testing_hardware(OutputKind::Recording), "{named}"),
            Err(e) => assert!(!tests && e.to_string().contains("ffmpeg"), "{named}: {e}"),
        }
        while s.testing_hardware(OutputKind::Recording) {
            s.tick();
            std::thread::yield_now();
        }
        s.stop_output(OutputKind::Recording);
    }
    // With an ffmpeg program present, a stream still neither looks for it nor runs it.
    let present = dir.join("ffmpeg-present");
    std::fs::write(&present, b"").unwrap();
    let mut with_ffmpeg = p.clone();
    with_ffmpeg.output.ffmpeg_path = present.to_string_lossy().into_owned();
    let mut s = studio_with(Some(noop_gpu()), SceneCollection::new("Test", "Scene"), with_ffmpeg);
    s.start_output(OutputKind::Streaming).unwrap();
    while s.testing_hardware(OutputKind::Streaming) {
        s.tick();
        std::thread::yield_now();
    }
    s.stop_output(OutputKind::Streaming);
    assert_eq!(s.ffmpeg_lists_read(), 0, "a stream ran ffmpeg");
    p.output.format = studiocraft_model::RecordingFormat::Mp4;
    let mut s = studio_with(Some(noop_gpu()), SceneCollection::new("Test", "Scene"), p);
    assert!(s.start_output(OutputKind::Recording).is_err(), "an MP4 recording runs in ffmpeg");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn graphics_notices_name_the_adapter_and_the_count() {
    use studiocraft_render::device::Notice as N;
    let n = gpu_notice(&N::SoftwareAfterLosses(3));
    assert_eq!(n.text(), "The graphics device stopped working 3 times; drawing in software");
    let failed = gpu_notice(&N::DeviceFailed { adapter: "GPU".into(), error: "out of memory".into() });
    assert_eq!(failed.text(), "The graphics adapter GPU could not be opened: out of memory");
}

/// The control channel answers with an error's own text and the window shows its message, so the
/// two read the same in English.
#[test]
fn an_errors_message_reads_as_its_own_text() {
    use studiocraft_render::RenderError;
    fn same<E: std::fmt::Display + Into<Message>>(e: E) {
        let own = e.to_string();
        assert_eq!(e.into().to_string(), own);
    }
    let id = || "7".to_string();
    same(EngineError::NoScene(id()));
    same(EngineError::NoSource(id()));
    same(EngineError::NoItem(id()));
    same(EngineError::NoFilter(7));
    same(EngineError::NameInUse("{name}".into()));
    same(EngineError::BadName);
    same(EngineError::LastScene);
    same(EngineError::Locked("Mic".into()));
    same(EngineError::FilterMismatch("audio", "video"));
    same(EngineError::Invalid(message!("`{name}` has no audio", name = "{name}")));
    same(StudioError::Engine(EngineError::Plugin(PluginError::Unknown { kind: "filter", id: "blur".into() })));
    same(StudioError::Plugin(PluginError::Duplicate { kind: "source", id: "color".into() }));
    same(StudioError::Gpu("lost".into()));
    same(StudioError::NoGpu);
    same(StudioError::CaptureTimeout(Duration::from_millis(1500)));
    same(StudioError::Image("full".into()));
    same(RenderError::NoAdapter("none".into()));
    same(RenderError::NoDevice("refused".into()));
    same(RenderError::Shader { key: "fade".into(), message: "bad token".into() });
    same(RenderError::Device("lost".into()));
}

mod audio_tracks {
    use studiocraft_audio_tracks::journal::{self, Line};
    use studiocraft_model::AudioTracksWhen;

    use super::*;

    fn studio(name: &str, enabled: bool) -> (Studio, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("studiocraft-tracks-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut p = Profile::default();
        p.output.folder = dir.to_string_lossy().into_owned();
        p.audio_tracks.enabled = enabled;
        p.audio_tracks.when = AudioTracksWhen::Streaming;
        p.audio_tracks.buffer_mib = 16;
        let mut s = studio_with(None, SceneCollection::new("Test", "Scene"), p);
        s.run("source.add", &json!({"kind": "audio_input", "name": "Mic"})).unwrap();
        s.run("source.add", &json!({"kind": "audio_output", "name": "Desk"})).unwrap();
        s.run("source.monitor", &json!({"source": "Desk", "mode": "monitor_only"})).unwrap();
        (s, dir)
    }

    fn sources(s: &Studio) -> Vec<SourceId> {
        s.audio_tracks.recorded.clone()
    }

    /// Tick until the running take is ready. Bounded by a count of ticks, so a fault fails the
    /// test instead of hanging it.
    fn armed(s: &mut Studio) {
        let mut spins = 0u64;
        while !s.audio_tracks_take().is_some_and(|t| t.status().ready()) {
            spins += 1;
            assert!(spins < 50_000_000, "the take never became ready");
            s.tick();
            std::thread::yield_now();
        }
    }

    #[test]
    fn with_the_setting_off_nothing_is_made() {
        let (mut s, dir) = studio("off", false);
        s.test_streaming = true;
        s.tick();
        s.run("source.set_record_track", &json!({"source": "Mic", "on": true})).unwrap();
        s.tick();
        assert!(s.audio_tracks_idle(), "no take, tap, thread or repair");
        assert_eq!(s.mixer.taps_applied(), 0);
        assert!(!dir.exists(), "no folder is made");
        assert_eq!(s.state_json()["audio_tracks"]["active"], json!(false));
    }

    #[test]
    fn a_take_records_at_most_64_tracks() {
        let (mut s, dir) = studio("many", true);
        for n in 0..70 {
            s.run("source.add", &json!({"kind": "audio_input", "name": format!("Mic {n}")})).unwrap();
        }
        // Mic and the 70 added sources want tracks; with the program that is 72.
        assert_eq!(s.audio_track_sources(), studiocraft_audio_tracks::MAX_TRACKS - 1);
        s.test_streaming = true;
        s.tick();
        armed(&mut s);
        assert_eq!(sources(&s).len(), studiocraft_audio_tracks::MAX_TRACKS - 1);
        assert_eq!(s.audio_tracks.slots.len(), studiocraft_audio_tracks::MAX_TRACKS - 1, "no tap for the sources after the limit");
        assert!(s.audio_tracks_source_limit(), "the sources left out are reported");
        assert_eq!(s.state_json()["audio_tracks"]["source_limit"], json!(true));
        // With 9 fewer sources set to record, every one fits.
        for n in 0..9 {
            s.run("source.set_record_track", &json!({"source": format!("Mic {n}"), "on": false})).unwrap();
        }
        s.tick();
        assert!(!s.audio_tracks_source_limit());
        s.test_streaming = false;
        s.tick();
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_take_records_the_program_and_the_program_sources_and_follows_changes() {
        let (mut s, dir) = studio("on", true);
        s.test_streaming = true;
        s.tick();
        assert_eq!(s.audio_tracks.generation, 1, "the taps go to the mixer with the take's start");
        armed(&mut s);
        assert_eq!(s.audio_tracks.generation, 1, "an unchanged collection sends nothing more");
        assert_eq!(s.state_json()["audio_tracks"]["anchor"], json!("stream"));
        let mic = s.collection().source_by_name("Mic").map(|x| x.id).unwrap();
        let desk = s.collection().source_by_name("Desk").map(|x| x.id).unwrap();
        assert!(s.audio_tracks_take().is_some());
        assert_eq!(sources(&s), [mic], "a monitor-only source is left out until it is set");
        assert!(s.audio_tracks.program.is_some());
        s.run("source.set_record_track", &json!({"source": "Desk", "on": true})).unwrap();
        assert_eq!(sources(&s), [mic, desk]);
        s.run("source.set_record_track", &json!({"source": "Mic", "on": false})).unwrap();
        assert_eq!(sources(&s), [desk]);
        assert_eq!(s.state_json()["audio_tracks"]["state"], json!("recording"));
        // A new write buffer applies from the next take, and the status says which one runs.
        let mut p = s.profile().clone();
        p.audio_tracks.buffer_mib = 32;
        s.set_profile(p).unwrap();
        let status = s.state_json()["audio_tracks"].clone();
        assert_eq!((status["buffer_mib"].clone(), status["take_buffer_mib"].clone()), (json!(32), json!(16)));
        s.test_streaming = false;
        s.tick();
        assert!(s.state_json()["audio_tracks"].get("take_buffer_mib").is_none());
        assert!(s.audio_tracks_take().is_none() && s.audio_tracks.slots.is_empty(), "stop removes the taps at once");
        s.finish_audio_tracks_blocking();
        let take = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).find(|p| p.to_string_lossy().contains("Stream ")).unwrap();
        let lines = journal::read(&take.join("Audio Files")).unwrap();
        assert!(matches!(lines.last(), Some(Line::End { .. })), "{lines:?}");
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_collection_during_a_take_gives_its_sources_their_own_files() {
        let (mut s, dir) = studio("replace", true);
        s.test_streaming = true;
        s.tick();
        armed(&mut s);
        let mic = s.collection().source_by_name("Mic").map(|x| x.id).unwrap();
        s.load_collection(SceneCollection::new("Other", "Scene"));
        s.run("source.add", &json!({"kind": "audio_input", "name": "Guitar"})).unwrap();
        let guitar = s.collection().source_by_name("Guitar").map(|x| x.id).unwrap();
        assert_eq!(guitar, mic, "the new collection reuses the id");
        s.tick();
        let status = Arc::clone(s.audio_tracks_status().unwrap());
        s.test_streaming = false;
        s.tick();
        s.finish_audio_tracks_blocking();
        assert_eq!(status.tracks(), 3, "the program, Mic and Guitar each have a track");
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_full_disk_stops_only_the_audio_tracks_and_removes_their_taps() {
        let (mut s, dir) = studio("full", true);
        s.test_faults.full_after_bytes = Some(0);
        s.test_streaming = true;
        s.tick();
        armed(&mut s);
        let status = Arc::clone(s.audio_tracks_status().unwrap());
        // The mixer fills the first chunk; the disk thread's write of it fails. The loop is
        // bounded by a count of yields, so a fault fails the test instead of hanging it.
        let mut spins = 0u64;
        while status.state() != Some(AudioTracksState::Stopped) {
            spins += 1;
            assert!(spins < 200_000_000, "the take never stopped: {:?}", status.state());
            std::thread::yield_now();
        }
        s.tick();
        assert_eq!(status.reason(), Some(AudioTracksStopReason::DiskFull));
        assert!(s.audio_tracks_take().is_none() && s.audio_tracks.slots.is_empty() && s.audio_tracks.program.is_none());
        let generation = s.audio_tracks.generation;
        let notices: Vec<String> = s.take_notices().into_iter().map(|n| n.text()).collect();
        assert!(notices.iter().any(|n| n.starts_with("Audio tracks stopped at ") && n.ends_with(": the disk is full")), "{notices:?}");
        // Its threads end; the stop was reported once and is not reported again.
        let mut spins = 0u64;
        while !s.audio_tracks.finishing.is_empty() {
            spins += 1;
            assert!(spins < 200_000_000, "the take never finished");
            s.tick();
            std::thread::yield_now();
        }
        let again: Vec<String> = s.take_notices().into_iter().map(|n| n.text()).collect();
        assert!(!again.iter().any(|n| n.starts_with("Audio tracks stopped")), "reported twice: {again:?}");
        s.tick();
        assert!(s.audio_tracks_take().is_none(), "no new take while the stream still runs");
        assert_eq!(s.audio_tracks.generation, generation);
        assert_eq!(s.state_json()["audio_tracks"]["reason"], json!("the disk is full"));
        s.test_streaming = false;
        s.tick();
        s.test_faults.full_after_bytes = None;
        s.test_streaming = true;
        s.tick();
        assert!(s.audio_tracks_take().is_some(), "the next stream starts a take again");
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_output_that_stops_in_the_tick_that_sees_an_early_stop_lets_the_next_one_record() {
        let (mut s, dir) = studio("full-then-stop", true);
        s.test_faults.full_after_bytes = Some(0);
        s.test_streaming = true;
        s.tick();
        armed(&mut s);
        let status = Arc::clone(s.audio_tracks_status().unwrap());
        let mut spins = 0u64;
        while status.state() != Some(AudioTracksState::Stopped) {
            spins += 1;
            assert!(spins < 200_000_000, "the take never stopped: {:?}", status.state());
            std::thread::yield_now();
        }
        // The stream stops before the studio sees the early stop; both are seen in one tick.
        s.test_streaming = false;
        s.tick();
        s.test_faults.full_after_bytes = None;
        s.test_streaming = true;
        s.tick();
        assert!(s.audio_tracks_take().is_some(), "the next stream starts a take");
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_out_of_range_are_refused_and_change_nothing() {
        let (mut s, dir) = studio("range", false);
        let mut p = s.profile().clone();
        p.audio_tracks.enabled = true;
        p.audio_tracks.segment_gib = 0;
        let e = s.set_profile(p).unwrap_err().to_string();
        assert!(e.contains("audio_tracks.segment_gib"), "{e}");
        assert!(!s.profile().audio_tracks.enabled, "the settings stay as they were");
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_write_that_fails_while_the_take_finishes_is_reported() {
        let (mut s, dir) = studio("finish-full", true);
        s.test_faults.full_after_bytes = Some(0);
        s.test_streaming = true;
        s.tick();
        armed(&mut s);
        let status = Arc::clone(s.audio_tracks_status().unwrap());
        // Some audio reaches the collect thread, less than a chunk, so nothing is written yet.
        let mut spins = 0u64;
        while status.seconds() == 0.0 {
            spins += 1;
            assert!(spins < 200_000_000, "no audio reached the take");
            std::thread::yield_now();
        }
        s.test_streaming = false;
        s.tick();
        let early: Vec<String> = s.take_notices().into_iter().map(|n| n.text()).collect();
        assert!(!early.iter().any(|n| n.starts_with("Audio tracks stopped")), "stopping is not an error: {early:?}");
        // The last chunk is written while the take finishes, and that write fails.
        let mut spins = 0u64;
        while !s.audio_tracks.finishing.is_empty() {
            spins += 1;
            assert!(spins < 200_000_000, "the take never finished");
            s.tick();
            std::thread::yield_now();
        }
        assert_eq!(status.state(), Some(AudioTracksState::Stopped));
        let notices: Vec<String> = s.take_notices().into_iter().map(|n| n.text()).collect();
        assert!(notices.iter().any(|n| n.starts_with("Audio tracks stopped at ") && n.ends_with(": the disk is full")), "{notices:?}");
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_take_follows_the_recording_when_it_starts_and_is_thrown_away_when_it_fails() {
        let (mut s, dir) = studio("anchor", true);
        let mut p = s.profile().clone();
        p.audio_tracks.when = AudioTracksWhen::Either;
        s.set_profile(p).unwrap();
        s.test_streaming = true;
        s.tick();
        armed(&mut s);
        assert_eq!(s.state_json()["audio_tracks"]["anchor"], json!("stream"));
        // A recording starts while the stream runs: the stream's take ends and one beside the
        // recording starts before the recording's first sample.
        let rec = dir.join("2026-11-18 21-00-00.mkv");
        let now = s.clock.now();
        s.audio_tracks_output_starting(OutputKind::Recording, now, Some(&rec));
        assert_eq!(s.state_json()["audio_tracks"]["anchor"], json!("recording"));
        assert_eq!(s.audio_tracks.finishing.len(), 1);
        // The recording does not start: its take, folder and files are removed, and the stream's
        // take continues at once from where it ended.
        s.audio_tracks_output_failed(OutputKind::Recording);
        assert!(s.audio_tracks_take().is_some(), "the stream has a take again");
        assert_eq!(s.state_json()["audio_tracks"]["anchor"], json!("stream"));
        s.test_streaming = false;
        s.tick();
        s.finish_audio_tracks_blocking();
        assert!(!dir.join("2026-11-18 21-00-00 Audio").exists(), "the take of a recording that never started leaves nothing");
        let streams: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("Stream ")))
            .collect();
        assert_eq!(streams.len(), 2, "the stream's take before the recording and the one after it");
        // The stream started at tick 0 in this test, so the second take's time reference is
        // where the first one ended.
        let mut offsets: Vec<u64> = streams
            .iter()
            .filter_map(|d| journal::read(&d.join("Audio Files")).ok())
            .filter_map(|lines| {
                lines.into_iter().find_map(|l| match l {
                    Line::Start { offset_frames, .. } => Some(offset_frames),
                    _ => None,
                })
            })
            .collect();
        offsets.sort_unstable();
        assert_eq!(offsets.len(), 2);
        assert_eq!(offsets[1], u64::try_from(now.0 / studiocraft_audio_tracks::collect::FRAME_TICKS).unwrap());
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The running take's `Audio Files` folder, once its disk thread has made it.
    fn take_files(s: &mut Studio) -> std::path::PathBuf {
        let mut spins = 0u64;
        loop {
            if let Some(files) = s.audio_tracks_take().and_then(|t| t.dir()) {
                return files.to_path_buf();
            }
            spins += 1;
            assert!(spins < 50_000_000, "the take never made its folder");
            s.tick();
            std::thread::yield_now();
        }
    }

    /// Tick until the stream has finished stopping.
    fn stream_stopped(s: &mut Studio) {
        let mut spins = 0u64;
        while s.output(OutputKind::Streaming).is_some() {
            spins += 1;
            assert!(spins < 200_000_000, "the stream never finished stopping");
            s.tick();
            std::thread::yield_now();
        }
    }

    #[test]
    fn a_streams_take_is_named_after_its_copy() {
        a_streams_take_is_named_after_its_copy_when(true);
    }

    #[test]
    fn a_take_started_during_a_stream_is_named_after_its_copy() {
        a_streams_take_is_named_after_its_copy_when(false);
    }

    #[test]
    fn a_stream_whose_keyframes_are_too_far_apart_starts_without_a_copy() {
        use studiocraft_model::{Destination, KeyRef};
        let temp = tempfile::tempdir().unwrap();
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("rtmp://127.0.0.1:{}/live", l.local_addr().unwrap().port());
        let incoming = connections(l);
        let mut p = small_profile();
        p.output.folder = temp.path().to_string_lossy().into_owned();
        p.stream.key = "profile-key".into();
        p.stream.save_copy = true;
        p.stream.keyframe_interval_s = studiocraft_encode::h264::RECORDING_KEYFRAME_S + 1;
        p.stream.destinations = vec![Destination { id: "a".into(), server: url, key: KeyRef::Profile, ..Destination::default() }];
        let mut s = studio_with(Some(noop_gpu()), SceneCollection::new("Test", "Scene"), p);
        s.take_notices();
        s.start_output(OutputKind::Streaming).unwrap();
        let conn = incoming.from(&s, "a");
        assert!(s.outputs.stream_copy().is_none(), "the stream has no copy");
        let notices = s.take_notices();
        assert!(
            notices.iter().any(|n| n.error && n.template.starts_with("The stream starts without a copy: a copy needs a keyframe")),
            "{:?}",
            notices.iter().map(|n| n.template).collect::<Vec<_>>()
        );
        let files: Vec<_> = std::fs::read_dir(temp.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert!(files.is_empty(), "no file was reserved for the copy: {files:?}");
        drop(conn);
        s.stop_output(OutputKind::Streaming);
        stream_stopped(&mut s);
        drop(s);
    }

    /// A stream with a copy runs, with audio tracks on from its start (`at_start`) or turned on
    /// while it runs: the take is named after the copy.
    fn a_streams_take_is_named_after_its_copy_when(at_start: bool) {
        use studiocraft_model::{Destination, KeyRef};
        // Declared before the studio, so the folder is removed after the studio stops, and also when
        // an assertion fails.
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        // The names of the next two minutes are taken, so the copy's name has a number.
        let now = chrono::Local::now();
        for s in 0..120 {
            let stamp = (now + chrono::TimeDelta::seconds(s)).format("%Y-%m-%d %H-%M-%S");
            std::fs::write(dir.join(format!("Stream {stamp}.mkv")), b"older").unwrap();
        }
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("rtmp://127.0.0.1:{}/live", l.local_addr().unwrap().port());
        let incoming = connections(l);
        let mut p = small_profile();
        p.output.folder = dir.to_string_lossy().into_owned();
        p.audio_tracks.enabled = at_start;
        p.audio_tracks.when = AudioTracksWhen::Streaming;
        p.audio_tracks.buffer_mib = 16;
        p.stream.key = "profile-key".into();
        p.stream.save_copy = true;
        p.stream.destinations = vec![Destination { id: "a".into(), server: url, key: KeyRef::Profile, ..Destination::default() }];
        let mut s = studio_with(Some(noop_gpu()), SceneCollection::new("Test", "Scene"), p);
        s.run("source.add", &json!({"kind": "audio_input", "name": "Mic"})).unwrap();
        s.run("source.add", &json!({"kind": "audio_output", "name": "Desk"})).unwrap();
        s.start_output(OutputKind::Streaming).unwrap();
        let conn = incoming.from(&s, "a");
        let copy = s.outputs.stream_copy().expect("the stream has a copy").path;
        let stem = copy.file_stem().unwrap().to_string_lossy().into_owned();
        assert!(stem.starts_with("Stream ") && stem.ends_with(" (2)"), "{stem}");
        if !at_start {
            assert!(s.audio_tracks_take().is_none());
            let mut p = s.profile().clone();
            p.audio_tracks.enabled = true;
            s.set_profile(p).unwrap();
            s.tick();
        }
        armed(&mut s);
        // The take's disk thread makes its folder after the take is ready.
        assert_eq!(take_files(&mut s), dir.join(format!("{stem} Audio")).join("Audio Files"), "the take has the copy's name");
        drop(conn);
        s.stop_output(OutputKind::Streaming);
        stream_stopped(&mut s);
        s.finish_audio_tracks_blocking();
        drop(s);
    }

    #[test]
    fn a_take_handed_to_an_output_that_fails_opens_when_nothing_follows_it() {
        let (mut s, dir) = studio("handoff-fails", true);
        let fake = Arc::new(crate::audio_editor::tests::Fake::default());
        s.audio_tracks.launcher = Some(fake.clone());
        let mut p = s.profile().clone();
        p.audio_tracks.when = AudioTracksWhen::Either;
        p.audio_tracks.after_stop = studiocraft_model::AfterStop::OpenEditor;
        s.set_profile(p).unwrap();
        s.test_streaming = true;
        s.tick();
        armed(&mut s);
        // A recording starts and hands the stream's take on; the stream stops before the
        // recording fails, so no take continues the stream's.
        let rec = dir.join("2026-11-18 22-00-00.mkv");
        let now = s.clock.now();
        s.audio_tracks_output_starting(OutputKind::Recording, now, Some(&rec));
        s.test_streaming = false;
        s.audio_tracks_output_failed(OutputKind::Recording);
        assert!(s.audio_tracks_take().is_none(), "nothing follows the stream's take");
        let mut spins = 0u64;
        while !s.audio_tracks.finishing.is_empty() {
            spins += 1;
            assert!(spins < 200_000_000, "the takes never finished");
            s.tick();
            std::thread::yield_now();
        }
        s.audio_tracks_opened();
        let session = s.state_json()["audio_tracks"]["last_session"].as_str().map(std::path::PathBuf::from).unwrap();
        let folder = session.parent().unwrap().to_path_buf();
        assert_eq!(*fake.log.lock().unwrap(), [format!("folder {}", folder.display())], "the stream's take opens as the last one");
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audio_tracks_status_and_repair_are_commands() {
        let (mut s, dir) = studio("cmd", false);
        let (v, _) = s.run("audio_tracks.status", &json!({})).unwrap();
        assert_eq!((v["enabled"].clone(), v["buffer_mib"].clone()), (json!(false), json!(16)));
        std::fs::create_dir_all(&dir).unwrap();
        // The repair runs on its own thread and the command returns at once. The gate holds the
        // repair until the status has been read, so the command's own tick cannot take it first.
        let (go, wait) = std::sync::mpsc::channel();
        s.audio_tracks.repair_gate = Some(wait);
        let (v, _) = s.run("audio_tracks.repair", &json!({"folder": dir.to_string_lossy()})).unwrap();
        assert_eq!(v["started"], json!(true));
        assert_eq!(s.state_json()["audio_tracks"]["repairing"], json!(true));
        let _ = go.send(());
        assert_eq!(s.audio_tracks_repair_result(), Some(json!({"repaired": [], "failed": []})));
        assert_eq!(s.state_json()["audio_tracks"]["repairing"], json!(false));
        assert_eq!(s.state_json()["audio_tracks"]["last_repair"], json!({"repaired": [], "failed": []}));
        let missing = s.run("audio_tracks.repair", &json!({"folder": dir.join("missing").to_string_lossy()}));
        assert!(missing.is_err(), "a folder that is not there is an error");
        assert_eq!(s.state_json()["audio_tracks"]["repairing"], json!(false), "and starts no repair");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_take_that_ends_opens_its_session_and_a_missing_editor_shows_its_folder() {
        let (mut s, dir) = studio("after-stop", true);
        let fake = Arc::new(crate::audio_editor::tests::Fake::default());
        s.audio_tracks.launcher = Some(fake.clone());
        let mut p = s.profile().clone();
        p.audio_tracks.after_stop = studiocraft_model::AfterStop::OpenEditor;
        s.set_profile(p).unwrap();
        let none = s.run("audio_tracks.open_last", &json!({})).unwrap_err().to_string();
        assert!(none.contains("no take of audio tracks has ended"), "{none}");
        s.test_streaming = true;
        s.tick();
        armed(&mut s);
        s.test_streaming = false;
        s.tick();
        let mut spins = 0u64;
        while !s.audio_tracks.finishing.is_empty() {
            spins += 1;
            assert!(spins < 200_000_000, "the take never finished");
            s.tick();
            std::thread::yield_now();
        }
        s.audio_tracks_opened();
        let session = s.state_json()["audio_tracks"]["last_session"].as_str().map(std::path::PathBuf::from).unwrap();
        assert!(session.is_file() && session.extension().is_some_and(|e| e == "scraft"), "{}", session.display());
        let folder = session.parent().unwrap().to_path_buf();
        assert_eq!(*fake.log.lock().unwrap(), [format!("folder {}", folder.display())], "the editor is not on the PATH, so the folder opens");
        let notices: Vec<String> = s.take_notices().into_iter().map(|n| n.text()).collect();
        assert!(notices.iter().any(|n| n.starts_with("The audio editor did not start") && n.contains(&folder.display().to_string())), "{notices:?}");
        // The command opens the same session again, and returns before the opening ends.
        let (v, _) = s.run("audio_tracks.open_last", &json!({})).unwrap();
        assert_eq!(v["session"], json!(session.display().to_string()));
        s.audio_tracks_opened();
        assert_eq!(fake.log.lock().unwrap().len(), 2);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_marker_set_during_a_take_is_in_its_session() {
        let (mut s, dir) = studio("take-marker", true);
        let none = s.run("audio_tracks.marker", &json!({})).unwrap_err().to_string();
        assert!(none.contains("no take of audio tracks is running"), "{none}");
        s.test_streaming = true;
        s.tick();
        armed(&mut s);
        let (v, _) = s.run("audio_tracks.marker", &json!({"name": "Goal"})).unwrap();
        assert_eq!(v["name"], json!("Goal"));
        assert!(v["seconds"].as_f64().is_some_and(|t| t >= 0.0), "{v}");
        let (v, _) = s.run("audio_tracks.marker", &json!({})).unwrap();
        assert_eq!(v["name"], json!("Marker 2"), "an unnamed marker is numbered in the take");
        s.test_streaming = false;
        s.tick();
        let mut spins = 0u64;
        while !s.audio_tracks.finishing.is_empty() {
            spins += 1;
            assert!(spins < 200_000_000, "the take never finished");
            s.tick();
            std::thread::yield_now();
        }
        let session = s.state_json()["audio_tracks"]["last_session"].as_str().map(std::path::PathBuf::from).unwrap();
        let text = std::fs::read_to_string(&session).unwrap();
        assert!(text.contains("\"Goal\"") && text.contains("\"Marker 2\""), "{text}");
        let after = s.run("audio_tracks.marker", &json!({})).unwrap_err().to_string();
        assert!(after.contains("no take of audio tracks is running"), "{after}");
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_marker_goes_to_the_take_and_is_listed() {
        let (mut s, dir) = studio("session-marker", true);
        s.test_streaming = true;
        s.tick();
        armed(&mut s);
        let (v, _) = s.run("marker.add", &json!({"name": "Goal"})).unwrap();
        assert_eq!((v["index"].clone(), v["name"].clone()), (json!(1), json!("Goal")));
        assert_eq!(v["recording"], json!(null), "no recording runs");
        assert!(v["audio_tracks"]["seconds"].as_f64().is_some_and(|t| t >= 0.0), "{v}");
        let (v, _) = s.run("marker.add", &json!({})).unwrap();
        assert_eq!(v["name"], json!("Marker 2"), "an unnamed marker is numbered in the session");
        let (list, _) = s.run("marker.list", &json!({})).unwrap();
        assert_eq!(list["running"], json!(true));
        let listed: Vec<&str> = list["markers"].as_array().unwrap().iter().map(|m| m["name"].as_str().unwrap()).collect();
        assert_eq!(listed, ["Goal", "Marker 2"]);
        s.test_streaming = false;
        s.tick();
        let mut spins = 0u64;
        while !s.audio_tracks.finishing.is_empty() {
            spins += 1;
            assert!(spins < 200_000_000, "the take never finished");
            s.tick();
            std::thread::yield_now();
        }
        let session = s.state_json()["audio_tracks"]["last_session"].as_str().map(std::path::PathBuf::from).unwrap();
        let text = std::fs::read_to_string(&session).unwrap();
        assert!(text.contains("\"Goal\"") && text.contains("\"Marker 2\""), "{text}");
        // The ended session's markers stay listed until the next session starts.
        let (list, _) = s.run("marker.list", &json!({})).unwrap();
        assert_eq!(list["running"], json!(false));
        assert_eq!(list["markers"].as_array().unwrap().len(), 2);
        let e = s.run("marker.add", &json!({})).unwrap_err().to_string();
        assert_eq!(e, "no recording, stream copy or take of audio tracks is running");
        s.test_streaming = true;
        s.tick();
        armed(&mut s);
        let (list, _) = s.run("marker.list", &json!({})).unwrap();
        assert_eq!(list, json!({"running": true, "markers": []}), "a new take starts a new session");
        s.test_streaming = false;
        s.tick();
        let mut spins = 0u64;
        while !s.audio_tracks.finishing.is_empty() {
            spins += 1;
            assert!(spins < 200_000_000, "the second take never finished");
            s.tick();
            std::thread::yield_now();
        }
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_marker_is_renamed_in_the_take_while_it_runs_and_after_it_ended() {
        let (mut s, dir) = studio("session-marker-rename", true);
        s.test_streaming = true;
        s.tick();
        armed(&mut s);
        s.run("marker.add", &json!({"name": "Goal"})).unwrap();
        s.run("marker.add", &json!({"name": "Save"})).unwrap();
        let (v, _) = s.run("marker.rename", &json!({"index": 1, "name": "Kickoff"})).unwrap();
        assert_eq!((v["index"].clone(), v["name"].clone(), v["recording"].clone()), (json!(1), json!("Kickoff"), json!(null)));
        assert!(v["audio_tracks"]["seconds"].as_f64().is_some(), "{v}");
        let e = s.run("marker.rename", &json!({"index": 3, "name": "Late"})).unwrap_err().to_string();
        assert_eq!(e, "there is no marker 3: the session holds markers 1 to 2");
        let (v, _) = s.run("marker.rename", &json!({"index": 2, "name": "Save"})).unwrap();
        assert!(v["audio_tracks"]["seconds"].as_f64().is_some(), "a running take keeps the name it has: {v}");
        s.test_streaming = false;
        s.tick();
        let mut spins = 0u64;
        while !s.audio_tracks.finishing.is_empty() {
            spins += 1;
            assert!(spins < 200_000_000, "the take never finished");
            s.tick();
            std::thread::yield_now();
        }
        let session = s.state_json()["audio_tracks"]["last_session"].as_str().map(std::path::PathBuf::from).unwrap();
        let names = |p: &std::path::Path| {
            let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
            v["markers"].as_array().unwrap().iter().map(|m| m["name"].as_str().unwrap().to_string()).collect::<Vec<_>>()
        };
        assert_eq!(names(&session), ["Kickoff", "Save"], "the session the take wrote has the new name");
        // After the take, the session file is written again with the new name.
        let (v, _) = s.run("marker.rename", &json!({"index": 2, "name": "Final save"})).unwrap();
        assert_eq!(v["name"], json!("Final save"));
        assert_eq!(names(&session), ["Kickoff", "Final save"]);
        let (list, _) = s.run("marker.list", &json!({})).unwrap();
        let listed: Vec<&str> = list["markers"].as_array().unwrap().iter().map(|m| m["name"].as_str().unwrap()).collect();
        assert_eq!(listed, ["Kickoff", "Final save"]);
        // The marker was renamed in the audio editor: the take reports it, and the marker keeps
        // its name.
        let text = std::fs::read_to_string(&session).unwrap().replace("\"Final save\"", "\"Edited\"");
        std::fs::write(&session, text).unwrap();
        let e = s.run("marker.rename", &json!({"index": 2, "name": "Again"})).unwrap_err().to_string();
        assert!(e.starts_with("the marker was not renamed (the audio tracks: the session file could not be written again"), "{e}");
        let (list, _) = s.run("marker.list", &json!({})).unwrap();
        assert_eq!(list["markers"][1]["name"], json!("Final save"), "a rename no output made keeps the old name");
        // A rename to the name the marker has is checked against the file too.
        let edited = std::fs::read(&session).unwrap();
        let e = s.run("marker.rename", &json!({"index": 2, "name": "Final save"})).unwrap_err().to_string();
        assert!(e.starts_with("the marker was not renamed (the audio tracks: the session file could not be written again"), "{e}");
        assert_eq!(std::fs::read(&session).unwrap(), edited, "the edited file is left as it is");
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_marker_is_renamed_in_a_take_after_its_repair() {
        let (mut s, dir) = studio("session-marker-repaired", true);
        s.test_streaming = true;
        s.tick();
        armed(&mut s);
        s.run("marker.add", &json!({"name": "Goal"})).unwrap();
        let mut spins = 0u64;
        while s.audio_tracks_take().is_some_and(|t| t.dir().is_none()) {
            spins += 1;
            assert!(spins < 200_000_000, "the take never made its folder");
            std::thread::yield_now();
        }
        let files = s.audio_tracks_take().and_then(|t| t.dir()).unwrap().to_path_buf();
        // A folder in the session file's place, so the take cannot write its session.
        let session = studiocraft_audio_tracks::session::path_for(&files).unwrap();
        std::fs::remove_file(&session).unwrap();
        std::fs::create_dir_all(session.join("blocked")).unwrap();
        s.test_streaming = false;
        s.tick();
        let mut spins = 0u64;
        while !s.audio_tracks.finishing.is_empty() {
            spins += 1;
            assert!(spins < 200_000_000, "the take never finished");
            s.tick();
            std::thread::yield_now();
        }
        assert_eq!(s.audio_tracks_last_session(), None);
        let e = s.run("marker.rename", &json!({"index": 1, "name": "Kickoff"})).unwrap_err().to_string();
        assert_eq!(e, "the marker was not renamed (the audio tracks: the take ended without a session file)");
        std::fs::remove_dir_all(&session).unwrap();
        s.run("audio_tracks.repair", &json!({"folder": dir.to_string_lossy()})).unwrap();
        let repaired = s.audio_tracks_repair_result().unwrap();
        assert_eq!(repaired["repaired"].as_array().map(Vec::len), Some(1), "{repaired}");
        let (v, _) = s.run("marker.rename", &json!({"index": 1, "name": "Kickoff"})).unwrap();
        assert!(v["audio_tracks"]["seconds"].as_f64().is_some(), "{v}");
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&session).unwrap()).unwrap();
        assert_eq!(v["markers"][0]["name"], json!("Kickoff"));
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_marker_past_the_ones_the_take_s_session_lists_reports_no_rename() {
        use crate::recording_markers::{InTake, Placed, Results};
        let (mut s, dir) = studio("session-marker-past-limit", true);
        s.test_streaming = true;
        s.tick();
        armed(&mut s);
        // A take writes its markers to the disk every few seconds, so the marker is kept in the
        // session by hand rather than after 10,000 others.
        let markers = s.audio_tracks_take().unwrap().markers().clone();
        let number = studiocraft_audio_tracks::session::MAX_LOCATIONS as u64 + 1;
        let held = InTake { markers, number, at: 0, name: "Goal".into() };
        let results = Results { recording: Placed::Off, stream_copy: Placed::Off, audio_tracks: Placed::Kept(0.0) };
        let now = s.clock.now();
        s.recording_markers.session_mut().push((1, "Goal".into()), now, results, (None, None, Some(held))).unwrap();
        for name in ["Late", "Goal"] {
            let e = s.run("marker.rename", &json!({"index": 1, "name": name})).unwrap_err().to_string();
            assert!(e.starts_with("the marker was not renamed (the audio tracks: "), "{name}: {e}");
        }
        s.test_streaming = false;
        s.tick();
        s.finish_audio_tracks_blocking();
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A studio whose takes show their folder when they end, through `fake`.
    fn showing_folders(name: &str, fake: &Arc<crate::audio_editor::tests::Fake>) -> (Studio, std::path::PathBuf) {
        let (mut s, dir) = studio(name, true);
        s.audio_tracks.launcher = Some(fake.clone());
        let mut p = s.profile().clone();
        p.audio_tracks.after_stop = studiocraft_model::AfterStop::ShowFolder;
        s.set_profile(p).unwrap();
        (s, dir)
    }

    #[test]
    fn takes_that_end_between_two_ticks_each_show_their_folder() {
        let fake = Arc::new(crate::audio_editor::tests::Fake::default());
        let (mut s, dir) = showing_folders("after-stop-two", &fake);
        // The first take is held back from the studio while the second runs, so no tick sees it
        // finish before the second ends.
        let mut held = None;
        for _ in 0..2 {
            s.test_streaming = true;
            s.tick();
            armed(&mut s);
            s.test_streaming = false;
            s.tick();
            if held.is_none() {
                held = Some(s.audio_tracks.finishing.remove(0));
            }
        }
        s.audio_tracks.finishing.extend(held);
        s.audio_tracks.finishing.swap(0, 1);
        assert_eq!(s.audio_tracks.finishing.len(), 2, "both takes are still finishing");
        // Both takes finish before the next tick looks at them; the mixer's handed-back tap sets
        // are freed here as a tick would.
        let mut spins = 0u64;
        while !s.audio_tracks.finishing.iter().all(|f| f.0.finished()) {
            spins += 1;
            assert!(spins < 200_000_000, "the takes never finished");
            s.mixer.free_retired();
            std::thread::yield_now();
        }
        // The newer take is looked at first, as when it finishes writing before the older one:
        // the last session is still the newer take's.
        let newer = s.audio_tracks.finishing[1].0.status().session().map(std::path::Path::to_path_buf);
        assert!(newer.is_some());
        s.audio_tracks.finishing.swap(0, 1);
        s.tick();
        s.audio_tracks_opened();
        let log = fake.log.lock().unwrap().clone();
        assert_eq!(log.len(), 2, "{log:?}");
        assert_eq!(s.audio_tracks_last_session().map(std::path::Path::to_path_buf), newer);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_older_take_that_finishes_after_a_newer_one_opens_nothing() {
        let fake = Arc::new(crate::audio_editor::tests::Fake::default());
        let (mut s, dir) = showing_folders("after-stop-late", &fake);
        s.test_streaming = true;
        s.tick();
        armed(&mut s);
        s.test_streaming = false;
        s.tick();
        // The older take is held back from the studio until the newer one has been seen, as when
        // its files take longer to finish. The tick that stopped it has not looked at it yet.
        let older = s.audio_tracks.finishing.remove(0);
        s.test_streaming = true;
        s.tick();
        armed(&mut s);
        s.test_streaming = false;
        s.tick();
        let mut spins = 0u64;
        while !(older.0.finished() && s.audio_tracks.finishing.iter().all(|f| f.0.finished())) {
            spins += 1;
            assert!(spins < 200_000_000, "the takes never finished");
            s.mixer.free_retired();
            std::thread::yield_now();
        }
        let newer = s.audio_tracks.finishing[0].0.status().session().map(std::path::Path::to_path_buf);
        s.tick();
        s.audio_tracks.finishing.push(older);
        s.tick();
        s.audio_tracks_opened();
        let log = fake.log.lock().unwrap().clone();
        assert_eq!(log.len(), 1, "only the newer take opens: {log:?}");
        assert_eq!(s.audio_tracks_last_session().map(std::path::Path::to_path_buf), newer);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Start a repair that writes `session` once `go` is sent, as a repair that takes a while.
    fn held_repair(s: &mut Studio, session: &std::path::Path) -> std::sync::mpsc::Sender<()> {
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let session = session.to_path_buf();
        let h = std::thread::spawn(move || {
            let _ = wait.recv();
            let dir = session.with_file_name("Audio Files");
            let repaired = studiocraft_audio_tracks::recover::Repaired { dir, files: Vec::new(), synced: Vec::new(), session: Some(session) };
            studiocraft_audio_tracks::recover::Outcome { repaired: vec![repaired], failed: Vec::new() }
        });
        s.push_repair(h);
        go
    }

    /// Run the repairs that are ready to end and take their results.
    fn end_repairs(s: &mut Studio, go: std::sync::mpsc::Sender<()>) {
        let _ = go.send(());
        let _ = s.audio_tracks_repair_result();
    }

    #[test]
    fn a_repair_that_finishes_after_a_newer_take_keeps_that_take_as_the_last() {
        let fake = Arc::new(crate::audio_editor::tests::Fake::default());
        let (mut s, dir) = showing_folders("after-stop-repair", &fake);
        let old = dir.join("Old Audio").join("Old.scraft");
        let go = held_repair(&mut s, &old);
        // A take starts and ends while the repair runs.
        s.test_streaming = true;
        s.tick();
        armed(&mut s);
        s.test_streaming = false;
        s.tick();
        let mut spins = 0u64;
        while !s.audio_tracks.finishing.is_empty() {
            spins += 1;
            assert!(spins < 200_000_000, "the take never finished");
            s.tick();
            std::thread::yield_now();
        }
        let take = s.audio_tracks_last_session().map(std::path::Path::to_path_buf);
        assert!(take.is_some());
        end_repairs(&mut s, go);
        assert_eq!(s.audio_tracks_last_session().map(std::path::Path::to_path_buf), take, "the repair started before the take stopped");
        // A repair started after that replaces it.
        let newer = dir.join("Newer Audio").join("Newer.scraft");
        let go = held_repair(&mut s, &newer);
        end_repairs(&mut s, go);
        assert_eq!(s.audio_tracks_last_session(), Some(newer.as_path()));
        // A take that stopped before a repair started still opens when it ends after the repair,
        // and the repair's session stays the last one.
        s.test_streaming = true;
        s.tick();
        armed(&mut s);
        s.test_streaming = false;
        s.tick();
        let held = s.audio_tracks.finishing.remove(0);
        let later = dir.join("Later Audio").join("Later.scraft");
        let go = held_repair(&mut s, &later);
        end_repairs(&mut s, go);
        s.audio_tracks.finishing.push(held);
        let mut spins = 0u64;
        while !s.audio_tracks.finishing.is_empty() {
            spins += 1;
            assert!(spins < 200_000_000, "the take never finished");
            s.tick();
            std::thread::yield_now();
        }
        s.audio_tracks_opened();
        assert_eq!(fake.log.lock().unwrap().len(), 2, "each take opens its folder");
        assert_eq!(s.audio_tracks_last_session(), Some(later.as_path()));
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_take_that_ends_for_the_next_one_opens_nothing_when_both_end_between_two_ticks() {
        let fake = Arc::new(crate::audio_editor::tests::Fake::default());
        let (mut s, dir) = showing_folders("after-stop-next", &fake);
        let mut p = s.profile().clone();
        p.audio_tracks.when = AudioTracksWhen::Either;
        s.set_profile(p).unwrap();
        s.test_streaming = true;
        s.tick();
        armed(&mut s);
        // A recording starts during the stream: the stream's take ends for the recording's.
        let rec = dir.join("2026-11-20 09-00-00.mkv");
        let now = s.clock.now();
        s.audio_tracks_output_starting(OutputKind::Recording, now, Some(&rec));
        s.test_streaming = false;
        s.stop_audio_tracks();
        assert_eq!(s.audio_tracks.finishing.len(), 2, "both takes are still finishing");
        let mut spins = 0u64;
        while !s.audio_tracks.finishing.iter().all(|f| f.0.finished()) {
            spins += 1;
            assert!(spins < 200_000_000, "the takes never finished");
            s.mixer.free_retired();
            std::thread::yield_now();
        }
        s.tick();
        s.audio_tracks_opened();
        let log = fake.log.lock().unwrap().clone();
        let folder = dir.join("2026-11-20 09-00-00 Audio");
        assert_eq!(log, [format!("folder {}", folder.display())], "only the recording's take opens");
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_take_running_when_the_app_closes_shows_its_folder() {
        let fake = Arc::new(crate::audio_editor::tests::Fake::default());
        let (mut s, dir) = showing_folders("after-stop-close", &fake);
        s.test_streaming = true;
        s.tick();
        armed(&mut s);
        drop(s);
        let log = fake.log.lock().unwrap().clone();
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(log[0].starts_with("folder "), "{log:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_repair_reads_only_folders_inside_the_recording_folder() {
        let (mut s, dir) = studio("repair-roots", false);
        let take = dir.join("Show Audio").join("Audio Files");
        std::fs::create_dir_all(&take).unwrap();
        // A sibling whose name starts with the recording folder's is outside it.
        let sibling = std::path::PathBuf::from(format!("{}-other", dir.display()));
        std::fs::create_dir_all(&sibling).unwrap();
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut outside = vec![sibling.clone(), dir.join("Show Audio").join("..").join("..")];
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&sibling, dir.join("link")).unwrap();
            outside.push(dir.join("link"));
        }
        for folder in &outside {
            let r = s.run("audio_tracks.repair", &json!({"folder": folder.to_string_lossy()}));
            let Err(e) = r else { panic!("{} was repaired", folder.display()) };
            assert!(e.to_string().contains("not inside the recording folder"), "{}: {e}", folder.display());
            assert_eq!(s.state_json()["audio_tracks"]["repairing"], json!(false), "{} started a repair", folder.display());
        }
        for folder in [dir.clone(), take, dir.join("Show Audio").join("..")] {
            let (v, _) = s.run("audio_tracks.repair", &json!({"folder": folder.to_string_lossy()})).unwrap();
            assert_eq!(v["started"], json!(true), "{}", folder.display());
            assert_eq!(s.audio_tracks_repair_result(), Some(json!({"repaired": [], "failed": []})));
        }
        // Without the recording folder nothing is repaired.
        let _ = std::fs::remove_dir_all(&dir);
        let r = s.run("audio_tracks.repair", &json!({"folder": sibling.to_string_lossy()}));
        assert!(r.is_err_and(|e| e.to_string().contains("could not be read, so nothing is repaired")));
        let _ = std::fs::remove_dir_all(&sibling);
    }
}

mod captions {
    use super::*;
    use craft_speech::{Options, ProgressFn, SpeechError, Transcriber, Transcript};
    use studiocraft_plugin::{SourceIo, VideoContent};

    struct Quiet;
    impl Transcriber for Quiet {
        fn id(&self) -> String {
            "quiet".into()
        }
        fn transcribe(&self, _: &[f32], _: &Options, _: ProgressFn) -> Result<Transcript, SpeechError> {
            Ok(Transcript::default())
        }
    }

    fn captioned() -> Studio {
        headless()
    }

    #[test]
    fn each_studio_shows_only_the_captions_it_heard() {
        let (a, b) = (headless(), headless());
        assert!(!Arc::ptr_eq(&a.caption_board(), &b.caption_board()));
        a.caption_board().push_final("only for the first studio", Tick::from_units(0, 1000));
        let source = b.registry().source("captions").unwrap();
        let io = SourceIo::new(MasterClock::new());
        let mut i = source.create(&source.schema().defaults().with("clear_after", 0), &io).unwrap();
        i.produce(&io).unwrap();
        assert!(matches!(io.video.take(), Some(VideoContent::Empty)), "the second studio's source shows nothing");
    }

    #[test]
    fn captions_need_a_downloaded_model_and_valid_settings() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = captioned();
        s.set_models_dir(dir.path().to_path_buf());
        let e = s.run("captions.start", &json!({})).unwrap_err().to_string();
        assert!(e.contains("not downloaded") && e.contains("captions.download"), "{e}");
        let e = s.run("captions.start", &json!({"model": "nope"})).unwrap_err().to_string();
        assert!(e.contains("no speech model `nope`"), "{e}");
        let e = s.run("captions.start", &json!({"model": "whisper-tiny", "language": "English"})).unwrap_err().to_string();
        assert!(e.contains("not a language the speech models recognize"), "{e}");
        let e = s.run("captions.start", &json!({"model": "whisper-tiny", "language": "zz"})).unwrap_err().to_string();
        assert!(e.contains("not a language the speech models recognize"), "{e}");
        let e = s.run("captions.download", &json!({"model": "nope"})).unwrap_err().to_string();
        assert!(e.contains("no speech model `nope`"), "{e}");
        assert_eq!(s.captions_state(), CaptionState::Stopped);
        let status = s.run("captions.status", &json!({})).unwrap().0;
        assert_eq!(status["state"], "stopped");
        assert_eq!(status["models"].as_array().map(Vec::len), Some(craft_speech::models::catalog().len()));
        assert!(status["models"].as_array().unwrap().iter().all(|m| m["downloaded"] == false));
        assert_eq!(s.state_json()["captions"], status);
        assert!(!dir.path().join("whisper-base").exists(), "a failed start downloads nothing");
    }

    #[test]
    fn captions_start_once_and_stop_with_a_notice() {
        let mut s = captioned();
        s.set_caption_loader(Arc::new(|_: &Path, _: &str| Ok(Arc::new(Quiet) as Arc<dyn Transcriber>)));
        let (v, _) = s.run("captions.start", &json!({"model": "whisper-tiny", "language": "de"})).unwrap();
        assert_eq!(v, json!({"model": "whisper-tiny", "language": "de"}));
        assert!(matches!(s.captions_state(), CaptionState::Loading | CaptionState::Running));
        let e = s.run("captions.start", &json!({})).unwrap_err().to_string();
        assert!(e.contains("already running"), "{e}");
        assert_eq!(s.state_json()["captions"]["model"], "whisper-tiny");
        assert_eq!(s.run("captions.toggle", &json!({})).unwrap().0, json!({"running": false}));
        s.finish_captions_blocking();
        assert_eq!(s.captions_state(), CaptionState::Stopped);
        let notices: Vec<&str> = s.take_notices().iter().map(|n| n.template).collect();
        assert!(notices.contains(&"Live captions started with {model}"), "{notices:?}");
        assert!(notices.contains(&"Live captions stopped"), "{notices:?}");
        // Stopped, it starts again.
        s.run("captions.toggle", &json!({})).unwrap();
        assert!(matches!(s.captions_state(), CaptionState::Loading | CaptionState::Running));
    }

    #[test]
    fn a_failed_model_load_is_reported_and_ends_the_run() {
        let mut s = captioned();
        s.set_caption_loader(Arc::new(|_: &Path, _: &str| Err(SpeechError::Model("broken weights".into()))));
        s.run("captions.start", &json!({})).unwrap();
        s.finish_captions_blocking();
        let notices = s.take_notices();
        let failed = notices.iter().find(|n| n.template == "Live captions stopped: {error}");
        let why = message!("model: {error}").with("error", Message::plain("broken weights"));
        assert_eq!(failed, Some(&Notice::failed("Live captions stopped: {error}", why.clone())), "{notices:?}");
        assert!(!notices.iter().any(|n| n.template == "Live captions stopped"), "{notices:?}");
        // The failure stays readable after the run ends, until the next start.
        assert_eq!(s.captions_state(), CaptionState::Failed(why));
        let (status, _) = s.run("captions.status", &json!({})).unwrap();
        assert!(status["state"].as_str().is_some_and(|t| t.starts_with("failed") && t.contains("broken weights")), "{status}");
        s.set_caption_loader(Arc::new(|_: &Path, _: &str| Err(SpeechError::Model("still broken".into()))));
        s.run("captions.start", &json!({})).unwrap();
        assert!(!matches!(s.captions_state(), CaptionState::Failed(why) if why.to_string().contains("broken weights")));
        s.finish_captions_blocking();
    }
}

mod pause_screen {
    use super::*;

    /// The ids of the sources a plan draws in the program, bottom to top.
    fn program_sources(s: &mut Studio) -> Vec<u64> {
        s.plan().program.items.iter().map(|i| i.source.0).collect()
    }

    /// The ids of the sources the running transition starts from.
    fn transition_from(s: &mut Studio) -> Vec<u64> {
        s.plan().transition.as_ref().map(|t| t.from.items.iter().map(|i| i.source.0).collect()).unwrap_or_default()
    }

    /// The pause screen's background draws under this id while no source holds it.
    const BACKGROUND: u64 = u64::MAX;

    fn with_a_scene_source() -> (Studio, u64) {
        let mut s = headless();
        let (out, _) = s.run("source.add", &json!({"kind": "color", "name": "Card"})).unwrap();
        let id = out["source"].as_u64().unwrap_or_else(|| panic!("{out}"));
        s.tick();
        (s, id)
    }

    #[test]
    fn a_pause_shows_the_pause_screen_and_resuming_shows_the_scene() {
        let (mut s, card) = with_a_scene_source();
        s.transition = None;
        assert_eq!(program_sources(&mut s), [card]);
        let rev = s.engine().revision();
        let dirty = s.engine().is_dirty();
        let (status, _) = s.run("pause.start", &json!({"countdown_s": 90})).unwrap();
        assert_eq!(status["paused"], json!(true));
        assert_eq!(status["countdown"]["total_s"], json!(90));
        assert_eq!(program_sources(&mut s).first(), Some(&BACKGROUND), "the background is drawn first");
        assert_eq!(transition_from(&mut s), [card], "the collection's fade runs from the scene into the pause screen");
        assert_eq!((s.engine().revision(), s.engine().is_dirty()), (rev, dirty), "a pause changes nothing in the collection");
        assert_eq!(s.state_json()["pause"]["paused"], json!(true));
        s.run("pause.stop", &json!({})).unwrap();
        assert_eq!(program_sources(&mut s), [card]);
        assert_eq!(transition_from(&mut s).first(), Some(&BACKGROUND), "the fade back runs from the pause screen");
        assert!(s.pause_layers.is_some(), "the pause screen keeps drawing until the fade has ended");
        assert_eq!(s.run("pause.status", &json!({})).unwrap().0, json!({"paused": false}));
        let notices: Vec<&str> = s.take_notices().iter().map(|n| n.template).collect();
        assert!(notices.contains(&"The program is paused") && notices.contains(&"The program resumed"), "{notices:?}");
        // Once the fade has ended, the pause screen's threads stop.
        s.transition = None;
        s.tick();
        assert!(s.pause_layers.is_none());
    }

    #[test]
    fn resuming_or_adding_time_while_not_paused_is_an_error() {
        let mut s = headless();
        assert!(s.run("pause.stop", &json!({})).is_err());
        assert!(s.run("pause.extend", &json!({"seconds": 60})).is_err());
        assert!(s.pause.is_none());
    }

    #[test]
    fn toggling_pauses_with_the_profile_settings_and_resumes() {
        let mut profile = Profile::default();
        profile.pause.countdown_s = 0;
        profile.pause.mute_scene = false;
        let mut s = studio_with(None, SceneCollection::new("Test", "Scene"), profile);
        let (status, _) = s.run("pause.toggle", &json!({})).unwrap();
        assert_eq!((status["paused"].clone(), status["countdown"].clone()), (json!(true), Value::Null), "no countdown: the profile's 0");
        let (status, _) = s.run("pause.toggle", &json!({})).unwrap();
        assert_eq!(status, json!({"paused": false}), "resuming reports the status too");
        assert!(s.pause.is_none());
    }

    #[test]
    fn settings_with_a_countdown_text_without_its_time_are_refused() {
        let mut s = headless();
        let mut p = s.profile().clone();
        p.pause.text = "Back soon".into();
        assert!(s.set_profile(p).is_err());
        assert_ne!(s.profile().pause.text, "Back soon", "the old settings stay");
    }

    #[test]
    fn a_file_the_screen_cannot_show_is_an_error_and_does_not_pause() {
        let mut s = headless();
        for bad in ["song.mp3", "notes.txt", "noextension"] {
            assert!(s.run("pause.start", &json!({"media": bad})).is_err(), "{bad}");
        }
        assert!(s.pause.is_none());
        // While paused, a bad file is refused and the pause keeps its media.
        s.run("pause.start", &json!({"media": ""})).unwrap();
        assert!(s.run("pause.start", &json!({"media": "x.doc"})).is_err());
        assert_eq!(s.pause.as_ref().map(|p| p.settings.media.as_str()), Some(""));
    }

    #[test]
    fn values_given_while_paused_apply_without_a_new_transition() {
        let mut s = headless();
        s.run("transition.set", &json!({"kind": "cut"})).unwrap();
        s.transition = None;
        s.run("pause.start", &json!({"countdown_s": 600})).unwrap();
        assert!(s.transition.is_none(), "a cut shows the pause screen at once");
        s.run("transition.set", &json!({"kind": "fade"})).unwrap();
        // An hour's countdown, so that it has not run out when the minute is added.
        let (status, _) = s.run("pause.start", &json!({"countdown_s": 3600, "at_zero": "resume"})).unwrap();
        assert!(s.transition.is_none(), "no new transition while paused");
        assert_eq!(status["countdown"]["total_s"], json!(3600));
        assert_eq!(status["countdown"]["at_zero"], json!("resume"));
        let set = s.pause.as_ref().and_then(|p| p.deadline_ms);
        let (status, _) = s.run("pause.extend", &json!({"seconds": 60})).unwrap();
        // The countdown's end moves by the minute.
        let end = s.pause.as_ref().and_then(|p| p.deadline_ms);
        assert_eq!(end, set.map(|d| d + 60_000), "the minute is added to the time left");
        // The length the status reports is the time left when the minute was added, rounded up to a
        // whole second: at most an hour and a minute, and no less than the time left when the status
        // was read.
        let total_ms = status["countdown"]["total_s"].as_u64().map(|s| s * 1000);
        let left = status["countdown"]["remaining_ms"].as_u64();
        assert!(total_ms.zip(left).is_some_and(|(total, left)| total >= left && total <= 3_660_000), "the length counts the added minute: {status}");
    }

    #[test]
    fn every_pause_screen_setting_can_be_given_for_one_pause() {
        use studiocraft_model::PauseAnchor;
        let mut s = headless();
        s.run("transition.set", &json!({"kind": "cut"})).unwrap();
        s.transition = None;
        let before = s.profile().pause.clone();
        assert!(before.mute_scene, "the default profile holds the scene's audio");
        let given = json!({
            "text": "On air in {time}", "zero_text": "Starting now", "anchor": "top_left", "size_pct": 12,
            "fit": "fill", "background": "#20304080", "mute_scene": false
        });
        s.run("pause.start", &given).unwrap();
        let Some(p) = &s.pause else { panic!("the program is paused") };
        let set = p.settings.clone();
        assert_eq!((set.text.as_str(), set.zero_text.as_str()), ("On air in {time}", "Starting now"));
        assert_eq!((set.anchor, set.size_pct, set.fit, set.background.as_str()), (PauseAnchor::TopLeft, 12, FitMode::Fill, "#20304080"));
        assert!(!set.mute_scene);
        assert_eq!(s.pause_layers.as_ref().map(|l| l.look.clone()), Some(set), "the screen is drawn with the given values");
        assert!(s.hold_fade.is_none(), "the scene's audio is not held");
        assert_eq!(s.profile().pause, before, "the profile keeps its settings");

        // While paused, a given value applies at once, and the scene's audio fades out over the
        // collection's transition length.
        s.run("transition.set", &json!({"kind": "fade"})).unwrap();
        let ms = s.engine().collection().transition.duration_ms;
        assert!(ms > 0);
        s.run("pause.start", &json!({"mute_scene": true, "anchor": "center"})).unwrap();
        assert!(s.transition.is_none(), "no new transition while paused");
        let Some(h) = s.hold_fade else { panic!("the scene's audio fades out") };
        assert!(h.down && h.ms == ms, "{h:?}");
        assert_eq!(s.pause_layers.as_ref().map(|l| l.look.anchor), Some(PauseAnchor::Center));
        assert_eq!(s.pause.as_ref().map(|p| p.settings.text.as_str()), Some("On air in {time}"), "the values not given stay");
        // The value the pause already has starts no new fade.
        s.run("pause.start", &json!({"mute_scene": true})).unwrap();
        assert_eq!(s.hold_fade.map(|h| h.start), Some(h.start));
        s.run("pause.stop", &json!({})).unwrap();
        assert!(s.hold_fade.is_some_and(|h| !h.down), "resuming brings the scene's audio back");
        assert_eq!(s.profile().pause, before);
    }

    /// Every param `pause.start` takes.
    const START_KEYS: [&str; 10] = ["media", "countdown_s", "text", "zero_text", "at_zero", "anchor", "size_pct", "fit", "background", "mute_scene"];

    #[test]
    fn the_status_reports_every_setting_the_running_pause_uses() {
        let mut s = headless();
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("break.png").to_string_lossy().into_owned();
        let given = json!({
            "media": media, "countdown_s": 240, "text": "Starting again in {time}", "zero_text": "Any moment now", "at_zero": "resume",
            "anchor": "bottom_right", "size_pct": 9, "fit": "stretch", "background": "#10203040", "mute_scene": false
        });
        let profile = s.profile().pause.clone();
        let defaults = json!({
            "media": profile.media, "countdown_s": profile.countdown_s, "text": profile.text, "zero_text": profile.zero_text,
            "at_zero": profile.at_zero.id(), "anchor": profile.anchor.id(), "size_pct": profile.size_pct, "fit": profile.fit,
            "background": profile.background, "mute_scene": profile.mute_scene
        });
        // Each value differs from the profile's, so a status that reports the profile fails.
        for key in START_KEYS {
            assert_ne!(given[key], defaults[key], "{key}");
        }
        s.run("pause.start", &given).unwrap();
        let (status, _) = s.run("pause.status", &json!({})).unwrap();
        for key in START_KEYS {
            assert_eq!(status[key], given[key], "{key}: {status}");
        }

        // A value given while paused shows at once, and the values not given stay.
        let (status, _) = s.run("pause.start", &json!({"anchor": "center", "size_pct": 3, "countdown_s": 0})).unwrap();
        assert_eq!((&status["anchor"], &status["size_pct"], &status["countdown_s"]), (&json!("center"), &json!(3), &json!(0)));
        assert_eq!((&status["text"], &status["at_zero"]), (&given["text"], &given["at_zero"]), "{status}");
        assert_eq!(status["countdown"], Value::Null, "{status}");
        // Added time is the countdown's new length.
        let (status, _) = s.run("pause.extend", &json!({"seconds": 90})).unwrap();
        assert_eq!(status["countdown_s"], json!(90), "{status}");

        // The settings read back are accepted by pause.start and leave the settings the same.
        let back: serde_json::Map<String, Value> = START_KEYS.iter().map(|k| ((*k).to_owned(), status[*k].clone())).collect();
        let before = s.pause.as_ref().map(|p| p.settings.clone());
        s.run("pause.start", &Value::Object(back)).unwrap();
        assert_eq!(s.pause.as_ref().map(|p| p.settings.clone()), before);
        s.run("pause.stop", &json!({})).unwrap();

        // A pause that gives no values reports the profile's settings.
        let (status, _) = s.run("pause.start", &json!({})).unwrap();
        for key in START_KEYS {
            assert_eq!(status[key], defaults[key], "{key}: {status}");
        }
        s.run("pause.stop", &json!({})).unwrap();
        assert_eq!(s.run("pause.status", &json!({})).unwrap().0, json!({"paused": false}), "a resumed program reports no settings");
    }

    #[test]
    fn a_scene_switch_while_paused_changes_what_resuming_shows() {
        let (mut s, _) = with_a_scene_source();
        s.run("pause.start", &json!({})).unwrap();
        s.transition = None;
        s.run("scene.add", &json!({"name": "After the break"})).unwrap();
        assert!(s.transition.is_none(), "the scene changes under the pause screen");
        assert_eq!(program_sources(&mut s).first(), Some(&BACKGROUND));
        let second = s.collection().program_scene;
        s.run("pause.stop", &json!({})).unwrap();
        assert_eq!(s.shown_program, second, "resuming shows the new scene");
        assert!(program_sources(&mut s).is_empty(), "the new scene is empty");
    }

    #[test]
    fn pausing_during_the_fade_back_turns_the_fade_around_where_it_stands() {
        let mut s = headless();
        s.run("pause.start", &json!({})).unwrap();
        s.transition = None;
        s.run("pause.stop", &json!({})).unwrap();
        // The fade back is held at its very start, so turning it around leaves nothing to run.
        let Some(t) = &mut s.transition else { panic!("the collection's fade runs") };
        t.start = Tick(s.clock.now().0.saturating_add(10_000_000_000));
        s.run("pause.start", &json!({})).unwrap();
        let Some(t) = &s.transition else { panic!("a fade runs into the pause screen") };
        assert!(matches!(t.from, Origin::Scene(_)));
        assert!(t.start.0.saturating_add(t.duration.0) <= s.clock.now().0, "the new fade starts where the old one stood");
    }

    #[test]
    fn a_swipe_starts_over_instead_of_turning_around() {
        let mut s = headless();
        s.run("transition.set", &json!({"kind": "swipe"})).unwrap();
        s.run("pause.start", &json!({})).unwrap();
        s.transition = None;
        s.run("pause.stop", &json!({})).unwrap();
        let Some(t) = &mut s.transition else { panic!("the collection's swipe runs") };
        t.start = Tick(s.clock.now().0.saturating_add(10_000_000_000));
        let before = s.clock.now().0;
        s.run("pause.start", &json!({})).unwrap();
        let Some(t) = &s.transition else { panic!("a swipe runs into the pause screen") };
        assert!(t.start.0 >= before, "the new swipe starts from the beginning");
    }

    #[test]
    fn pausing_during_the_fade_back_keeps_the_layers_that_draw() {
        let mut s = headless();
        s.run("pause.start", &json!({})).unwrap();
        let before = s.plan().program.items[0].video.clone();
        s.run("pause.stop", &json!({})).unwrap();
        assert!(s.transition.is_some(), "the fade back runs");
        s.run("pause.start", &json!({})).unwrap();
        let after = s.plan().program.items[0].video.clone();
        assert!(Arc::ptr_eq(&before, &after), "the background's thread was kept");
    }

    #[test]
    fn an_eased_fade_turns_around_at_the_blend_it_shows() {
        let mut s = headless();
        s.run("transition.set", &json!({"kind": "fade"})).unwrap();
        s.run("transition.settings", &json!({"settings": {"fade_easing": "ease_in"}})).unwrap();
        s.run("pause.start", &json!({})).unwrap();
        s.transition = None;
        s.run("pause.stop", &json!({})).unwrap();
        // A quarter of the fade back's time has passed, where ease in shows 1/16 of the scene.
        let Some(t) = &mut s.transition else { panic!("the collection's fade runs") };
        t.start = Tick(s.clock.now().0.saturating_sub(t.duration.0 / 4));
        s.run("pause.start", &json!({})).unwrap();
        let Some(t) = &s.transition else { panic!("a fade runs into the pause screen") };
        // The new fade shows 15/16 of the pause screen, which ease in reaches at sqrt(15)/4 of
        // its time (0.968); turning the time around would give 0.75.
        let along = s.clock.now().0.saturating_sub(t.start.0) as f64 / t.duration.0 as f64;
        assert!(along > 0.9, "{along}");
    }

    #[test]
    fn the_progress_showing_a_blend_inverts_the_ease() {
        let quad_in = |x: f64| x * x;
        assert!((progress_showing(quad_in, 0.0625) - 0.25).abs() < 1e-9);
        assert!((progress_showing(|x| x, 0.4) - 0.4).abs() < 1e-9);
        assert!(progress_showing(quad_in, 0.0) < 1e-9, "at the start");
        assert!(progress_showing(|_| 0.0, 0.5) > 0.999_999, "a blend that never gets there gives the end");
    }

    #[test]
    fn a_turned_around_fade_ends_the_audio_fade_with_the_picture() {
        // Linear: halfway back takes half the time, at the full fade's rate.
        assert_eq!(turned_fade_ms(1000, 0.5, 0.5), 1000);
        // Ease in, turned around a quarter of the way: the picture has 1 - sqrt(15)/4 of its time
        // left, and the audio a quarter of its range to go back in that time.
        let left = 1.0 - 15f64.sqrt() / 4.0;
        assert_eq!(turned_fade_ms(1000, 0.25, left), (1000.0 * left / 0.25).round() as u32);
        assert!(turned_fade_ms(1000, 0.25, left) < 200, "the audio does not run on after the picture");
        assert_eq!(turned_fade_ms(1000, 0.0, 0.3), 1000, "audio with nothing to move keeps the length for the scene sources' fades");
        assert_eq!(turned_fade_ms(u32::MAX, 1e-12, 1.0), u32::MAX, "no overflow");
    }

    #[test]
    fn the_program_audio_ends_its_fade_with_the_picture_after_each_turn() {
        let mut s = headless();
        s.run("transition.set", &json!({"kind": "fade"})).unwrap();
        s.run("transition.settings", &json!({"settings": {"fade_easing": "ease_out"}})).unwrap();
        s.run("pause.start", &json!({})).unwrap();
        for turn in 0..4 {
            // A third of the running fade's time passes, for the picture and for the audio.
            let (Some(t), Some(h)) = (&mut s.transition, &mut s.hold_fade) else { panic!("turn {turn}: a fade runs with the audio") };
            let third = t.duration.0 / 3;
            t.start = Tick(t.start.0.saturating_sub(third));
            h.start = Tick(h.start.0.saturating_sub(third));
            let id = if s.pause.is_some() { "pause.stop" } else { "pause.start" };
            s.run(id, &json!({})).unwrap();
            let now = s.clock.now();
            let (Some(t), Some(h)) = (&s.transition, &s.hold_fade) else { panic!("turn {turn}: the fade was turned around") };
            let picture_left = duration_of(Tick(t.start.0.saturating_add(t.duration.0).saturating_sub(now.0))).as_secs_f64() * 1000.0;
            let audio_left = (if h.down { h.from } else { 1.0 - h.from }) * f64::from(h.ms);
            assert!((picture_left - audio_left).abs() < 5.0, "turn {turn}: the picture has {picture_left} ms left, the audio {audio_left} ms");
        }
    }

    #[test]
    fn a_scene_switch_during_the_fade_back_keeps_the_fade_from_the_pause_screen() {
        let (mut s, _) = with_a_scene_source();
        s.run("pause.start", &json!({})).unwrap();
        s.transition = None;
        s.run("pause.stop", &json!({})).unwrap();
        assert_eq!(transition_from(&mut s).first(), Some(&BACKGROUND), "the fade back runs");
        s.run("scene.add", &json!({"name": "After the break"})).unwrap();
        let second = s.collection().program_scene;
        assert_eq!(transition_from(&mut s).first(), Some(&BACKGROUND), "the fade still runs from the pause screen");
        assert_eq!(s.shown_program, second, "and ends on the new scene");
        assert!(program_sources(&mut s).is_empty(), "the new scene is empty");
    }

    #[test]
    fn the_countdown_at_zero_resumes_once_when_set_to_resume() {
        let mut s = headless();
        s.run("pause.start", &json!({"countdown_s": 300, "at_zero": "resume"})).unwrap();
        s.take_notices();
        // The countdown's end is moved to the start of the clock instead of waiting for it.
        if let Some(p) = &mut s.pause {
            p.deadline_ms = Some(0);
        }
        s.tick();
        assert!(s.pause.is_none(), "zero resumed the program");
        s.tick();
        let notices: Vec<&str> = s.take_notices().iter().map(|n| n.template).collect();
        assert_eq!(notices.iter().filter(|n| **n == "The countdown ended").count(), 1, "{notices:?}");
        assert!(notices.contains(&"The program resumed"), "{notices:?}");
    }

    #[test]
    fn the_countdown_at_zero_keeps_the_screen_with_the_text_at_zero() {
        let mut s = headless();
        s.run("pause.start", &json!({"countdown_s": 300})).unwrap();
        if let Some(p) = &mut s.pause {
            p.deadline_ms = Some(0);
        }
        s.tick();
        s.tick();
        let status = s.pause_json();
        assert_eq!((status["paused"].clone(), status["countdown"]["reached"].clone()), (json!(true), json!(true)));
        let notices: Vec<&str> = s.take_notices().iter().map(|n| n.template).collect();
        assert_eq!(notices.iter().filter(|n| **n == "The countdown ended").count(), 1, "{notices:?}");
        let now = s.now_ms();
        assert_eq!(s.pause.as_ref().and_then(|p| p.text(now)).as_deref(), Some("Back in a moment"));
    }

    #[test]
    fn a_pause_lasts_through_a_new_collection_and_ends_only_on_resume() {
        let mut s = headless();
        s.run("pause.start", &json!({})).unwrap();
        s.load_collection(SceneCollection::new("Other", "Main"));
        s.tick();
        assert!(s.pause.is_some(), "a new collection does not resume the program");
        assert_eq!(program_sources(&mut s).first(), Some(&BACKGROUND));
    }

    /// The picture source. The first instance it creates takes `told` and `go`. When its first
    /// load does not fail, it sends `false` on `told` at once. When it fails, the source thread
    /// stores the error and tries again later; that second load sends `true` and waits on `go`
    /// before it runs, so the test reads the stored error while the thread waits. When that
    /// instance ends first, the receiver sees the channel close.
    struct Telling {
        inner: Arc<dyn studiocraft_plugin::Source>,
        told: std::sync::Mutex<Option<std::sync::mpsc::Sender<bool>>>,
        go: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl studiocraft_plugin::Plugin for Telling {
        fn id(&self) -> &'static str {
            self.inner.id()
        }
        fn name(&self) -> &'static str {
            self.inner.name()
        }
        fn schema(&self) -> studiocraft_model::SettingsSchema {
            self.inner.schema()
        }
    }

    impl studiocraft_plugin::Source for Telling {
        fn caps(&self) -> studiocraft_plugin::SourceCaps {
            self.inner.caps()
        }
        fn create(&self, settings: &Settings, io: &studiocraft_plugin::SourceIo) -> Result<Box<dyn studiocraft_plugin::SourceInstance>, PluginError> {
            let told = self.told.lock().ok().and_then(|mut t| t.take());
            let go = self.go.lock().ok().and_then(|mut g| g.take());
            Ok(Box::new(TellingInstance { inner: self.inner.create(settings, io)?, told, go, loads: 0 }))
        }
    }

    struct TellingInstance {
        inner: Box<dyn studiocraft_plugin::SourceInstance>,
        told: Option<std::sync::mpsc::Sender<bool>>,
        go: Option<std::sync::mpsc::Receiver<()>>,
        loads: u32,
    }

    impl studiocraft_plugin::SourceInstance for TellingInstance {
        fn pace(&self) -> studiocraft_plugin::Pace {
            self.inner.pace()
        }
        fn produce(&mut self, io: &studiocraft_plugin::SourceIo) -> Result<(), PluginError> {
            self.loads += 1;
            if self.loads == 2
                && let Some(tx) = self.told.take()
            {
                // The thread stored the first load's error before this call.
                let _ = tx.send(true);
                if let Some(go) = self.go.take() {
                    let _ = go.recv();
                }
            }
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.inner.produce(io)));
            // A first load that panics is told as one that did not fail, so the test stops.
            if self.loads == 1
                && !matches!(r, Ok(Err(_)))
                && let Some(tx) = self.told.take()
            {
                let _ = tx.send(false);
            }
            r.unwrap_or_else(|p| std::panic::resume_unwind(p))
        }
        fn update(&mut self, settings: &Settings, io: &studiocraft_plugin::SourceIo) -> Result<(), PluginError> {
            self.inner.update(settings, io)
        }
    }

    /// A studio whose picture source is a [`Telling`], with its `told` receiver and `go` sender.
    fn telling_studio() -> (Studio, std::sync::mpsc::Receiver<bool>, std::sync::mpsc::Sender<()>) {
        let ffmpeg: FfmpegSetting = Arc::new(RwLock::new(String::new()));
        let captions = Arc::new(CaptionBoard::new());
        let all = builtin_registry(&ffmpeg, &captions).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel();
        let (told, go) = (std::sync::Mutex::new(Some(tx)), std::sync::Mutex::new(Some(go_rx)));
        let telling = Arc::new(Telling { inner: all.source("image").unwrap(), told, go });
        let mut reg = Registry::new();
        for p in all.sources() {
            if p.id() == "image" {
                reg.register_source(telling.clone()).unwrap();
            } else {
                reg.register_source(p.clone()).unwrap();
            }
        }
        for p in all.filters() {
            reg.register_filter(p.clone()).unwrap();
        }
        for p in all.transitions() {
            reg.register_transition(p.clone()).unwrap();
        }
        let s = Studio::new(None, SceneCollection::new("Test", "Scene"), Profile::default(), Arc::new(reg), ffmpeg, captions);
        (s, rx, go_tx)
    }

    /// Pause on `media` with a minute's countdown, wait for the picture to fail, and check that
    /// the screen still shows its background and countdown and reports the error.
    fn pauses_with_a_media_error(media: &std::path::Path) {
        // The source thread waits before its second load until `_go` is dropped at the end.
        let (mut s, failed, _go) = telling_studio();
        let media = media.to_string_lossy().into_owned();
        let (status, _) = s.run("pause.start", &json!({"media": media, "countdown_s": 60})).unwrap();
        assert_eq!((status["paused"].clone(), status["countdown"]["total_s"].clone()), (json!(true), json!(60)), "{status}");
        assert_eq!(program_sources(&mut s).first(), Some(&BACKGROUND), "the background is up");
        // The text at the moment the pause started, so the time that has passed since does not
        // change it.
        let text = s.pause.as_ref().and_then(|p| p.text(p.since_ms));
        assert_eq!(text.as_deref(), Some("Back in 1:00"), "the countdown is up");
        let error = match s.pause_json()["media_error"].as_str() {
            // The error was already stored.
            Some(e) => e.to_owned(),
            None => {
                // Once the second load is told, the first load's error is stored and the thread
                // waits, so nothing holds the error while it is read.
                assert_eq!(failed.recv(), Ok(true), "the picture's first load failed");
                s.pause_json()["media_error"].as_str().map(str::to_owned).unwrap_or_else(|| panic!("the status reports no error"))
            }
        };
        assert!(error.contains(&media), "{error}");
        assert_eq!(s.pause_json()["paused"], json!(true), "the pause continues");
        s.tick();
        let notices: Vec<String> = s.take_notices().iter().map(|n| n.template.to_string()).collect();
        assert!(notices.iter().any(|n| n == pause::MEDIA_NOTICE), "{notices:?}");
    }

    #[test]
    fn a_missing_picture_still_pauses_and_reports_the_error() {
        let dir = tempfile::tempdir().unwrap();
        pauses_with_a_media_error(&dir.path().join("missing.png"));
    }

    #[test]
    fn a_picture_wider_than_a_frame_still_pauses_and_reports_the_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wide.bmp");
        // A 24-bit picture one pixel wider than the 16,384-pixel frame limit, with all its pixels
        // present.
        let (w, h): (u32, u32) = (16_385, 1);
        let row = (w * 3).div_ceil(4) * 4;
        let mut bmp = Vec::new();
        bmp.extend(b"BM");
        bmp.extend((54 + row * h).to_le_bytes());
        bmp.extend(0u32.to_le_bytes());
        bmp.extend(54u32.to_le_bytes());
        bmp.extend(40u32.to_le_bytes());
        bmp.extend(w.to_le_bytes());
        bmp.extend(h.to_le_bytes());
        bmp.extend(1u16.to_le_bytes());
        bmp.extend(24u16.to_le_bytes());
        bmp.extend(0u32.to_le_bytes());
        bmp.extend((row * h).to_le_bytes());
        bmp.extend(2835u32.to_le_bytes());
        bmp.extend(2835u32.to_le_bytes());
        bmp.extend(0u32.to_le_bytes());
        bmp.extend(0u32.to_le_bytes());
        bmp.resize(bmp.len() + (row * h) as usize, 0x80);
        std::fs::write(&path, bmp).unwrap();
        pauses_with_a_media_error(&path);
    }
}

mod virtual_camera {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use studiocraft_media::audio::PooledBlock;
    use studiocraft_media::video::PixelFormat;
    use studiocraft_model::{Settings, SettingsSchema};
    use studiocraft_plugin::{Output, OutputInstance, OutputJob, OutputStatus, Plugin};

    use super::*;

    /// What the stand-in virtual camera was started at, its frame queue, whether it was stopped,
    /// and a switch that makes its device fail.
    #[derive(Default)]
    struct Board {
        size: Mutex<Option<(u32, u32)>>,
        queue: Mutex<Option<Arc<Fifo<Arc<PooledFrame>>>>>,
        fail: AtomicBool,
        stopped: AtomicBool,
    }

    struct FakeOutput(Arc<Board>);

    impl Plugin for FakeOutput {
        fn id(&self) -> &'static str {
            "vcam"
        }
        fn name(&self) -> &'static str {
            "Virtual Camera"
        }
        fn schema(&self) -> SettingsSchema {
            SettingsSchema::default()
        }
    }

    impl Output for FakeOutput {
        fn start(&self, _: &Settings, job: OutputJob) -> Result<Box<dyn OutputInstance>, PluginError> {
            let video = Arc::new(Fifo::new(2));
            *self.0.queue.lock().unwrap() = Some(Arc::clone(&video));
            *self.0.size.lock().unwrap() = Some((job.video.width, job.video.height));
            Ok(Box::new(FakeRun { board: Arc::clone(&self.0), video }))
        }
    }

    struct FakeRun {
        board: Arc<Board>,
        video: Arc<Fifo<Arc<PooledFrame>>>,
    }

    impl OutputInstance for FakeRun {
        fn video(&self) -> Arc<Fifo<Arc<PooledFrame>>> {
            Arc::clone(&self.video)
        }
        fn audio(&self) -> Arc<Fifo<PooledBlock>> {
            Arc::new(Fifo::new(1))
        }
        fn status(&self) -> OutputStatus {
            if self.board.fail.load(Ordering::SeqCst) { OutputStatus::Failed("unplugged".into()) } else { OutputStatus::Running }
        }
        fn target(&self) -> String {
            "Test camera".into()
        }
        fn stop(&mut self) -> Result<(), PluginError> {
            self.board.stopped.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    /// A studio whose `vcam` output is the stand-in, with its board.
    fn studio(gpu: Option<Gpu>) -> (Studio, Arc<Board>) {
        let ffmpeg: FfmpegSetting = Arc::new(RwLock::new(String::new()));
        let captions = Arc::new(CaptionBoard::new());
        let all = builtin_registry(&ffmpeg, &captions).unwrap();
        let mut reg = Registry::new();
        for p in all.sources() {
            reg.register_source(p.clone()).unwrap();
        }
        for p in all.filters() {
            reg.register_filter(p.clone()).unwrap();
        }
        for p in all.transitions() {
            reg.register_transition(p.clone()).unwrap();
        }
        for p in all.encoders() {
            reg.register_encoder(p.clone()).unwrap();
        }
        for p in all.outputs().iter().filter(|p| p.id() != "vcam") {
            reg.register_output(p.clone()).unwrap();
        }
        let board = Arc::new(Board::default());
        reg.register_output(Arc::new(FakeOutput(Arc::clone(&board)))).unwrap();
        let s = Studio::new(gpu, SceneCollection::new("Test", "Scene"), small_profile(), Arc::new(reg), ffmpeg, captions);
        (s, board)
    }

    #[test]
    fn the_virtual_camera_needs_the_graphics_device() {
        let (mut s, board) = studio(None);
        let e = s.run("vcam.start", &json!({})).unwrap_err();
        assert!(e.to_string().contains("graphics device"), "{e}");
        assert!(board.size.lock().unwrap().is_none(), "nothing was started");
        s.run("vcam.stop", &json!({})).unwrap();
        assert_eq!(s.state_json()["virtual_camera"], json!({"active": false}));
    }

    #[test]
    fn the_virtual_camera_gets_the_program_at_the_output_size_until_it_stops() {
        let Some(gpu) = shared_gpu() else {
            eprintln!("no graphics device; skipped");
            return;
        };
        let (mut s, board) = studio(Some(gpu));
        s.run("vcam.start", &json!({})).unwrap();
        assert_eq!(*board.size.lock().unwrap(), Some((320, 180)));
        let state = s.state_json()["virtual_camera"].clone();
        assert_eq!((state["active"].clone(), state["target"].clone()), (json!(true), json!("Test camera")), "{state}");
        // A second start keeps the running camera.
        s.run("vcam.start", &json!({})).unwrap();
        let queue = board.queue.lock().unwrap().clone().unwrap();
        // Each capture waits for a compositor frame, which also sends the camera its copy.
        let mut got = None;
        for _ in 0..50 {
            capture(&s, View::Program).unwrap();
            got = queue.pop();
            if got.is_some() {
                break;
            }
        }
        let f = got.expect("a frame reached the virtual camera");
        assert_eq!((f.width, f.height, f.format), (320, 180, PixelFormat::Nv12));
        // Its frame size is fixed while it runs.
        let mut p = s.profile().clone();
        p.video.output_width = 640;
        p.video.output_height = 360;
        let e = s.set_profile(p).unwrap_err();
        assert!(e.to_string().contains("virtual camera"), "{e}");
        s.run("vcam.toggle", &json!({})).unwrap();
        assert!(board.stopped.load(Ordering::SeqCst));
        assert_eq!(s.state_json()["virtual_camera"], json!({"active": false}));
    }

    #[test]
    fn a_failed_virtual_camera_stops_with_a_notice() {
        let Some(gpu) = shared_gpu() else {
            eprintln!("no graphics device; skipped");
            return;
        };
        let (mut s, board) = studio(Some(gpu));
        s.run("vcam.start", &json!({})).unwrap();
        s.tick();
        assert_eq!(s.state_json()["virtual_camera"]["active"], json!(true));
        board.fail.store(true, Ordering::SeqCst);
        s.tick();
        assert!(board.stopped.load(Ordering::SeqCst));
        assert_eq!(s.state_json()["virtual_camera"], json!({"active": false}));
        let notices = s.take_notices();
        let n = notices.iter().find(|n| n.template == "The virtual camera stopped: {error}").expect("a notice");
        assert_eq!(*n, Notice::failed(n.template, Message::plain("unplugged")), "the reason is a message of its own");
        assert_eq!(n.text(), "The virtual camera stopped: unplugged");
    }

    #[test]
    fn the_virtual_camera_stops_when_the_graphics_device_goes_and_runs_on_when_it_changes() {
        let Some(gpu) = shared_gpu() else {
            eprintln!("no graphics device; skipped");
            return;
        };
        let (mut s, board) = studio(Some(gpu.clone()));
        s.run("vcam.start", &json!({})).unwrap();
        // A new device restarts the compositor, and the camera keeps running.
        s.set_gpu(Some(gpu));
        assert!(!board.stopped.load(Ordering::SeqCst));
        assert_eq!(s.state_json()["virtual_camera"]["active"], json!(true));
        // Without a device nothing is drawn, so the camera stops.
        s.set_gpu(None);
        assert!(board.stopped.load(Ordering::SeqCst));
        assert_eq!(s.state_json()["virtual_camera"], json!({"active": false}));
        // The video settings can change again.
        let mut p = s.profile().clone();
        p.video.output_width = 640;
        p.video.output_height = 360;
        s.set_profile(p).unwrap();
    }
}
