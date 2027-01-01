use std::time::{Duration, Instant};

use super::*;

fn frame(ring: &std::sync::Arc<SharedRing>, slot: usize, ready: u64) -> SharedFrame {
    SharedFrame::new(std::sync::Arc::clone(ring), slot, ready).unwrap()
}

#[test]
fn free_textures_are_written_oldest_first() {
    let t0 = Instant::now();
    let ring = SharedRing::detached(1, 1);
    let mut slots = SlotTable::default();
    let mut order = Vec::new();
    for _ in 0..SLOTS {
        let s = slots.pick(&ring, 0, t0).unwrap();
        assert!(!order.contains(&s), "a texture handed out is not picked again");
        order.push(s);
        slots.fill(&ring, s, t0).unwrap();
    }
    assert_eq!(slots.last(), 3);
    assert_eq!(slots.pick(&ring, 0, t0), None, "every texture is waiting for the compositor");
    // The compositor read frame 1: its texture is the one written again.
    assert_eq!(slots.pick(&ring, 1, t0), Some(order[0]));
    // Frame 3 read means frames 1 and 2 were passed over; all are free, the oldest first.
    assert_eq!(slots.pick(&ring, 3, t0), Some(order[0]));
}

#[test]
fn a_texture_the_compositor_never_releases_is_taken_back() {
    let t0 = Instant::now();
    let ring = SharedRing::detached(1, 1);
    let mut slots = SlotTable::default();
    for _ in 0..SLOTS {
        let s = slots.pick(&ring, 0, t0).unwrap();
        slots.fill(&ring, s, t0).unwrap();
    }
    assert_eq!(slots.pick(&ring, 0, t0 + RECLAIM - Duration::from_millis(1)), None);
    let s = slots.pick(&ring, 0, t0 + RECLAIM).unwrap();
    assert_eq!(slots.fill(&ring, s, t0 + RECLAIM), Some(4));
    // A clock that went back does not free a texture.
    let later = t0 + RECLAIM * 4;
    let mut slots = SlotTable::default();
    for _ in 0..SLOTS {
        let s = slots.pick(&ring, 0, later).unwrap();
        slots.fill(&ring, s, later).unwrap();
    }
    assert_eq!(slots.pick(&ring, 0, t0), None);
}

#[test]
fn a_texture_the_compositor_started_to_read_waits_for_the_released_fence() {
    let t0 = Instant::now();
    let ring = SharedRing::detached(1, 1);
    let mut slots = SlotTable::default();
    let mut frames = Vec::new();
    for _ in 0..SLOTS {
        let s = slots.pick(&ring, 0, t0).unwrap();
        frames.push(frame(&ring, s, slots.fill(&ring, s, t0).unwrap()));
    }
    // The compositor submits a draw of frame 1 that is still running after RECLAIM.
    assert!(frames[0].start_reading());
    assert!(!frames[0].start_reading(), "a frame is read once");
    let late = t0 + RECLAIM * 2;
    let s = slots.pick(&ring, 0, late).unwrap();
    assert_ne!(s, frames[0].slot(), "the texture being read is not written");
    assert_eq!(s, frames[1].slot(), "the oldest texture nobody reads is taken back");
    // A frame taken back is not drawn: its texture may hold another picture.
    assert!(!frames[1].start_reading());
    assert!(!frames[2].start_reading(), "a texture past RECLAIM that was passed over is taken back too");
    slots.fill(&ring, s, late).unwrap();
    assert_eq!(slots.pick(&ring, 0, late), Some(frames[2].slot()));
    // Once the released fence passes frame 1, its texture is free again.
    assert_eq!(slots.pick(&ring, 1, late), Some(frames[0].slot()));
}

#[test]
fn an_export_texture_is_written_again_only_once_it_is_released() {
    let t0 = Instant::now();
    let ring = SharedRing::detached(4, 2);
    let mut slots = SlotTable::default();
    for _ in 0..SLOTS {
        let s = slots.pick_released(0).unwrap();
        slots.fill_released(s, t0).unwrap();
    }
    assert_eq!(slots.pick_released(0), None, "every texture is being encoded");
    // However long the encoder holds them, the textures are not taken back: they were never
    // handed out as shared frames, so the capture side's time limit does not apply.
    assert_eq!(slots.pick(&ring, 0, t0 + RECLAIM * 10), None);
    assert_eq!(slots.pick_released(0), None);
    assert_eq!(slots.pick_released(2), slots.pick(&ring, 2, t0), "frames 1 and 2 were read; the oldest goes first");
}

#[test]
fn a_slot_outside_the_ring_is_refused() {
    let ring = SharedRing::detached(4, 2);
    let mut slots = SlotTable::default();
    assert_eq!(slots.fill(&ring, SLOTS, Instant::now()), None);
    assert_eq!(slots.last(), 0, "a refused fill hands out no value");
    assert!(SharedFrame::new(ring.clone(), SLOTS, 1).is_none());
    assert!(SharedFrame::new(ring.clone(), usize::MAX, 1).is_none());
    let f = frame(&ring, SLOTS - 1, 9);
    assert_eq!((f.slot(), f.ready(), f.width(), f.height()), (SLOTS - 1, 9, 4, 2));
}

#[test]
fn a_late_copy_leaves_the_frame_waiting_and_the_caller_goes_on() {
    let ring = SharedRing::detached(1, 1);
    let mut handoff = Handoff::default();
    assert!(handoff.take_ready(u64::MAX).is_none(), "nothing offered");
    handoff.offer(frame(&ring, 0, 5));
    // The capture side's fence is behind: each call returns at once and the frame stays.
    for completed in [0, 3, 4] {
        assert!(handoff.take_ready(completed).is_none());
        assert_eq!(handoff.pending().map(SharedFrame::ready), Some(5));
    }
    // A newer frame takes the waiting one's place.
    handoff.offer(frame(&ring, 1, 6));
    assert!(handoff.take_ready(4).is_none());
    assert_eq!(handoff.pending().map(SharedFrame::ready), Some(6));
    let taken = handoff.take_ready(6).unwrap();
    assert_eq!((taken.slot(), taken.ready()), (1, 6));
    assert!(handoff.pending().is_none(), "a frame is taken once");
    assert!(handoff.take_ready(u64::MAX).is_none(), "the frame it replaced is dropped with it");
}

#[test]
fn a_finished_frame_is_drawn_while_the_newer_one_is_copied() {
    let ring = SharedRing::detached(1, 1);
    let mut handoff = Handoff::default();
    handoff.offer(frame(&ring, 0, 5));
    handoff.offer(frame(&ring, 1, 6));
    // Frame 5's copy is done and frame 6's is not: frame 5 is taken and frame 6 keeps waiting.
    assert_eq!(handoff.take_ready(5).map(|f| f.ready()), Some(5));
    assert_eq!(handoff.pending().map(SharedFrame::ready), Some(6));
    assert!(handoff.take_ready(5).is_none(), "the older frame is taken once");
    // Only the frame the newest one replaced is kept: frame 6 is dropped.
    handoff.offer(frame(&ring, 2, 7));
    handoff.offer(frame(&ring, 0, 8));
    assert!(handoff.take_ready(6).is_none());
    assert_eq!(handoff.take_ready(7).map(|f| f.ready()), Some(7));
    // A frame from another ring is not kept.
    let other = SharedRing::detached(1, 1);
    handoff.offer(frame(&other, 0, 9));
    assert!(handoff.take_ready(8).is_none());
    assert_eq!(handoff.take_ready(9).map(|f| f.ready()), Some(9));
}

#[test]
fn the_first_fallback_reason_is_kept() {
    let ring = SharedRing::detached(1, 1);
    assert_eq!(ring.fallback(), None);
    ring.refuse(Fallback::UnsupportedBackend);
    ring.refuse(Fallback::OtherAdapter);
    assert_eq!(ring.fallback(), Some(Fallback::UnsupportedBackend));
    for f in Fallback::ALL {
        assert_eq!(Fallback::from_code(f.code()), Some(f));
        assert!(!f.to_string().is_empty());
    }
    assert_eq!(Fallback::from_code(0), None);
    assert_eq!(Fallback::from_code(200), None);
    assert_ne!(SharedRing::detached(1, 1).id(), ring.id(), "every ring has its own id");
}

#[test]
fn an_import_needs_direct3d_12_on_the_display_adapter() {
    let a = AdapterId::from_parts(7, 0);
    let b = AdapterId::from_parts(7, 1);
    assert_eq!(check_import(Backend::Dx12, a, Some(a)), Ok(()));
    assert_eq!(check_import(Backend::Other, a, Some(a)), Err(Fallback::UnsupportedBackend));
    assert_eq!(check_import(Backend::Dx12, a, Some(b)), Err(Fallback::OtherAdapter));
    assert_eq!(check_import(Backend::Dx12, a, None), Err(Fallback::OtherAdapter));
}

#[test]
fn a_vulkan_import_needs_the_display_adapter_the_external_memory_extension_and_timeline_semaphores() {
    let a = AdapterId::from_parts(7, 0);
    let b = AdapterId::from_parts(8, 0);
    let with = Backend::Vulkan { external_memory: true, timeline: true };
    let without = Backend::Vulkan { external_memory: false, timeline: true };
    let no_timeline = Backend::Vulkan { external_memory: true, timeline: false };
    assert_eq!(check_import(with, a, Some(a)), Ok(()), "a Vulkan compositor on the display's adapter opens the ring");
    assert_eq!(check_import(without, a, Some(a)), Err(Fallback::MissingExtension));
    assert_eq!(check_import(no_timeline, a, Some(a)), Err(Fallback::MissingExtension));
    assert_eq!(check_import(Backend::Vulkan { external_memory: false, timeline: false }, a, Some(a)), Err(Fallback::MissingExtension));
    // The adapter is checked before the extension: either way the ring cannot be opened.
    assert_eq!(check_import(with, a, Some(b)), Err(Fallback::OtherAdapter));
    assert_eq!(check_import(without, a, Some(b)), Err(Fallback::OtherAdapter));
    // A driver that does not report its adapter counts as another adapter.
    assert_eq!(check_import(with, a, None), Err(Fallback::OtherAdapter));
    assert_eq!(check_import(Backend::Other, a, None), Err(Fallback::UnsupportedBackend));
}

#[test]
fn a_failed_open_destroys_the_resources_opened_before_it() {
    let mut destroyed = Vec::new();
    let result = crate::fallback::open_all(&[1, 2, 3], |h| if h == 3 { Err(Fallback::ImportFailed) } else { Ok(h * 10) }, |r| destroyed.push(r));
    assert_eq!(result, Err(Fallback::ImportFailed));
    assert_eq!(destroyed, [10, 20], "both textures opened before the failure are destroyed");

    let mut destroyed = Vec::new();
    let result = crate::fallback::open_all(&[1, 2, 3], |h| Ok::<_, Fallback>(h * 10), |r| destroyed.push(r));
    assert_eq!(result, Ok(vec![10, 20, 30]));
    assert!(destroyed.is_empty(), "nothing is destroyed when every open succeeds");

    let result = crate::fallback::open_all(&[1], |_| Err::<u32, _>(Fallback::ImportFailed), |_| panic!("nothing was opened"));
    assert_eq!(result, Err(Fallback::ImportFailed));
}

#[test]
fn an_adapter_id_keeps_both_parts() {
    assert_eq!(AdapterId::from_parts(1, 2).0, (2 << 32) | 1);
    assert_eq!(AdapterId::from_parts(u32::MAX, -1).0, u64::MAX);
    assert_ne!(AdapterId::from_parts(0, -1), AdapterId::from_parts(0, 1));
    for (low, high) in [(0, 0), (1, 2), (u32::MAX, -1), (0x1234_5678, i32::MIN)] {
        assert_eq!(AdapterId::from_parts(low, high).parts(), (low, high));
    }
}

#[test]
fn an_adapter_id_from_vulkan_is_the_one_windows_reports() {
    // Vulkan's deviceLUID is the Windows LUID's bytes: the low part, then the high part.
    let mut bytes = [0u8; 8];
    bytes[..4].copy_from_slice(&0x0000_d2a1u32.to_le_bytes());
    bytes[4..].copy_from_slice(&(-2i32).to_le_bytes());
    assert_eq!(AdapterId::from_luid_bytes(bytes), AdapterId::from_parts(0x0000_d2a1, -2));
    assert_eq!(AdapterId::from_luid_bytes([0; 8]), AdapterId(0));
}

#[cfg(not(windows))]
#[test]
fn elsewhere_than_windows_the_capture_reports_the_fallback() {
    assert_eq!(Duplication::open("display").err(), Some(CaptureError::Fallback(Fallback::Unsupported)));
    assert_eq!(WindowCapture::open(1, "display").err(), Some(CaptureError::Fallback(Fallback::Unsupported)));
}

/// A device that can import BGRx and BGRA buffers laid out linearly or with modifier 7, and nothing
/// in RGB order.
fn dmabuf_caps_of(device: AdapterId) -> DmabufCaps {
    DmabufCaps {
        device,
        formats: vec![(DmabufFormat::Bgrx, vec![MOD_LINEAR, 7]), (DmabufFormat::Bgra, vec![MOD_LINEAR]), (DmabufFormat::Rgbx, vec![])],
    }
}

#[test]
fn a_dmabuf_import_needs_vulkan_the_two_extensions_the_streams_device_and_a_known_modifier() {
    let a = AdapterId(11);
    let caps = dmabuf_caps_of(a);
    let linear = DmabufLayout { format: DmabufFormat::Bgrx, modifier: MOD_LINEAR };
    assert_eq!(check_dmabuf(true, true, Some(&caps), a, linear), Ok(()));
    assert_eq!(check_dmabuf(true, true, Some(&caps), a, DmabufLayout { format: DmabufFormat::Bgrx, modifier: 7 }), Ok(()));
    // A compositor on another backend.
    assert_eq!(check_dmabuf(false, true, Some(&caps), a, linear), Err(Fallback::UnsupportedBackend));
    // A Vulkan device opened without the extensions, or one that reports nothing it can import.
    assert_eq!(check_dmabuf(true, false, Some(&caps), a, linear), Err(Fallback::MissingExtension));
    assert_eq!(check_dmabuf(true, true, None, a, linear), Err(Fallback::MissingExtension));
    // A stream negotiated for another device.
    assert_eq!(check_dmabuf(true, true, Some(&caps), AdapterId(12), linear), Err(Fallback::OtherAdapter));
    // A modifier or a format the device cannot read, and the implicit modifier, which the import
    // cannot take.
    assert_eq!(check_dmabuf(true, true, Some(&caps), a, DmabufLayout { format: DmabufFormat::Bgra, modifier: 7 }), Err(Fallback::Modifier));
    assert_eq!(check_dmabuf(true, true, Some(&caps), a, DmabufLayout { format: DmabufFormat::Rgbx, modifier: MOD_LINEAR }), Err(Fallback::Modifier));
    assert_eq!(check_dmabuf(true, true, Some(&caps), a, DmabufLayout { format: DmabufFormat::Rgba, modifier: MOD_LINEAR }), Err(Fallback::Modifier));
    assert_eq!(check_dmabuf(true, true, Some(&caps), a, DmabufLayout { format: DmabufFormat::Bgrx, modifier: MOD_INVALID }), Err(Fallback::Modifier));
    // The backend comes first, then the extensions, then the device.
    assert_eq!(check_dmabuf(false, false, None, AdapterId(12), linear), Err(Fallback::UnsupportedBackend));
    assert_eq!(check_dmabuf(true, false, None, AdapterId(12), linear), Err(Fallback::MissingExtension));
    assert_eq!(
        check_dmabuf(true, true, Some(&caps), AdapterId(12), DmabufLayout { format: DmabufFormat::Rgba, modifier: 9 }),
        Err(Fallback::OtherAdapter)
    );
}

#[test]
fn published_dmabuf_caps_drop_repeats_and_the_implicit_modifier_and_a_device_without_any_clears_them() {
    let mut caps = dmabuf_caps_of(AdapterId(3));
    caps.formats[0].1 = vec![7, MOD_INVALID, 7, MOD_LINEAR, 7];
    caps.formats.push((DmabufFormat::Rgba, (0..1000).collect()));
    publish_dmabuf_caps(Some(caps));
    let published = dmabuf_caps().unwrap();
    assert_eq!(published.modifiers(DmabufFormat::Bgrx), [7, MOD_LINEAR]);
    assert_eq!(published.modifiers(DmabufFormat::Rgbx), [] as [u64; 0]);
    assert_eq!(published.modifiers(DmabufFormat::Rgba).len(), 64, "a driver's list is capped");
    publish_dmabuf_caps(Some(DmabufCaps { device: AdapterId(3), formats: vec![(DmabufFormat::Bgrx, vec![MOD_INVALID])] }));
    assert!(dmabuf_caps().is_none(), "a device that imports nothing publishes nothing");
    publish_dmabuf_caps(Some(dmabuf_caps_of(AdapterId(3))));
    publish_dmabuf_caps(None);
    assert!(dmabuf_caps().is_none());
}

#[test]
fn a_device_uuid_names_one_device() {
    let mut uuid = [0u8; 16];
    let a = crate::dmabuf::adapter_from_uuid(uuid);
    uuid[15] = 1;
    let b = crate::dmabuf::adapter_from_uuid(uuid);
    uuid[15] = 0;
    uuid[7] = 2;
    let c = crate::dmabuf::adapter_from_uuid(uuid);
    assert!(a != b && b != c && a != c);
    assert_eq!(crate::dmabuf::adapter_from_uuid(uuid), c);
}

#[test]
fn kept_buffers_go_back_only_once_their_frames_are_read_and_a_buffer_past_the_limit_is_not_kept() {
    let mut held = HoldQueue::new();
    let mut back = Vec::new();
    assert_eq!(held.keep('a', 1, 2), Ok(()));
    assert_eq!(held.keep('b', 2, 2), Ok(()));
    // A third buffer with a limit of two is not kept, and the two being read stay.
    assert_eq!(held.keep('c', 3, 2), Err('c'));
    assert_eq!(held.len(), 2);
    held.release(0, |b| back.push(b));
    assert!(back.is_empty(), "nothing has been read yet");
    // The GPU has read frame 1, so its buffer goes back and the one of frame 2 stays.
    held.release(1, |b| back.push(b));
    assert_eq!((back.as_slice(), held.len()), (['a'].as_slice(), 1));
    held.release(0, |b| back.push(b));
    assert_eq!(held.len(), 1, "an older value gives nothing back");
    // A limit of 0 keeps nothing, and no limit keeps more than MAX_HELD.
    assert_eq!(held.keep('d', 4, 0), Err('d'));
    assert_eq!(held.keep('e', 5, 100), Ok(()));
    assert_eq!(held.keep('f', 6, 100), Ok(()));
    assert_eq!(held.keep('g', 7, 100), Err('g'));
    assert_eq!(held.len(), MAX_HELD);
    // One value covers every earlier frame.
    held.release(6, |b| back.push(b));
    assert_eq!(back, ['a', 'b', 'e', 'f']);
    // A buffer the stream removed is forgotten, not given back.
    assert_eq!(held.keep('h', 8, 100), Ok(()));
    assert!(held.forget(|&b| b == 'h'));
    assert!(!held.forget(|&b| b == 'h'));
    assert!(held.is_empty());
    assert_eq!(held.keep('i', 9, 100), Ok(()));
    held.release_all(|b| back.push(b));
    assert!(held.is_empty());
    assert_eq!(back, ['a', 'b', 'e', 'f', 'i']);
}

#[test]
fn the_newest_picture_replaces_one_not_taken_or_waits_for_room_instead_of_being_lost() {
    let ring = SharedRing::detached(4, 4);
    let frame = |ready| SharedFrame::watched(std::sync::Arc::clone(&ring), 0, ready).unwrap();
    let ready = |f: Option<SharedFrame>| f.map(|f| f.ready());
    let mut held = HoldQueue::new();
    let mut back = Vec::new();
    // Frame 1 is being drawn; frame 2 is published and nothing has taken it.
    let first = held.keep_newest('a', frame(1), 2, || panic!("there is room"), |b| back.push(b)).unwrap();
    first.mark_drawn();
    drop(first);
    let mut untaken = held.keep_newest('b', frame(2), 2, || panic!("there is room"), |b| back.push(b));
    // Frame 3 finds no room: the one not taken yet gives way to it.
    let third = held.keep_newest('c', frame(3), 2, || drop(untaken.take()), |b| back.push(b)).unwrap();
    assert_eq!((third.ready(), back.as_slice()), (3, ['b'].as_slice()));
    // Frame 3 is taken too, so frame 4 waits, and frame 5 replaces it.
    assert!(held.keep_newest('d', frame(4), 2, || (), |b| back.push(b)).is_none());
    assert_eq!(held.waiting().map(|f| f.ready()), Some(4));
    assert!(held.keep_newest('e', frame(5), 2, || (), |b| back.push(b)).is_none());
    assert_eq!((held.waiting().map(|f| f.ready()), back.as_slice()), (Some(5), ['b', 'd'].as_slice()));
    assert_eq!(ready(held.admit(2)), None, "both kept buffers are still being read");
    // The GPU has read frame 1: the waiting picture is published, though the screen sent no other.
    held.release(1, |(b, _)| back.push(b));
    assert_eq!(ready(held.admit(2)), Some(5));
    assert!(held.waiting().is_none());
    assert_eq!(ready(held.admit(3)), None, "a picture is published once");
    held.release(5, |(b, _)| back.push(b));
    assert_eq!(back, ['b', 'd', 'a', 'c', 'e']);
}

#[test]
fn a_waiting_buffer_is_forgotten_or_given_back_with_its_frame() {
    let ring = SharedRing::detached(4, 4);
    let frame = |ready| SharedFrame::watched(std::sync::Arc::clone(&ring), 0, ready).unwrap();
    let mut held = HoldQueue::new();
    let mut back = Vec::new();
    // A limit of 0 has room for nothing.
    assert!(held.keep_newest('a', frame(1), 0, || (), |b| back.push(b)).is_none());
    assert!(held.forget(|(b, _)| *b == 'a'), "the stream removed it");
    assert!(held.waiting().is_none() && back.is_empty());
    assert!(held.keep_newest('b', frame(2), 0, || (), |b| back.push(b)).is_none());
    held.give_back_waiting(|(b, _)| back.push(b));
    assert!(held.waiting().is_none());
    assert!(held.keep_newest('c', frame(3), 1, || (), |b| back.push(b)).is_some());
    assert!(held.keep_newest('d', frame(4), 0, || (), |b| back.push(b)).is_none());
    held.release_all(|(b, _)| back.push(b));
    assert!(held.is_empty() && held.waiting().is_none());
    // A frame without a watch could never be given back, so its buffer goes back at once.
    let plain = SharedFrame::new(std::sync::Arc::clone(&ring), 0, 5).unwrap();
    assert!(held.keep_newest('e', plain, 1, || (), |b| back.push(b)).is_none());
    assert!(held.is_empty() && held.waiting().is_none());
    assert_eq!(back, ['b', 'c', 'd', 'e']);
}

#[test]
fn kept_buffers_whose_frames_were_dropped_undrawn_go_back_without_a_read() {
    // A frame replaced before the compositor drew it, or dropped when the capture left the GPU, is
    // never recorded as read, so its buffer goes back once every copy of it is gone.
    let ring = SharedRing::detached(4, 4);
    let frame = |ready| SharedFrame::watched(std::sync::Arc::clone(&ring), 0, ready).unwrap();
    let (first, second, third) = (frame(1), frame(2), frame(3));
    let copy = second.clone();
    let mut held = HoldQueue::new();
    for (name, f) in [('a', &first), ('b', &second), ('c', &third)] {
        assert!(held.keep((name, f.watch().unwrap()), f.ready(), 100).is_ok());
    }
    let mut back = Vec::new();
    let mut release = |held: &mut HoldQueue<(char, FrameWatch)>| held.release_unread(|(_, w)| w.dropped_undrawn(), |(b, _)| back.push(b));
    release(&mut held);
    assert_eq!(held.len(), 3, "every frame is still held");
    // A buffer behind one whose frame is still held goes back too, but not while a copy is left.
    drop(second);
    release(&mut held);
    assert_eq!(held.len(), 3, "a copy of the second frame is left");
    drop(copy);
    release(&mut held);
    assert_eq!(held.len(), 2);
    // A drawn frame waits for the compositor's read, even once it is gone.
    third.mark_drawn();
    drop(third);
    drop(first);
    release(&mut held);
    assert_eq!(back, ['b', 'a']);
    assert_eq!(held.len(), 1);
    // A frame made without a watch has none.
    assert!(SharedFrame::new(std::sync::Arc::clone(&ring), 0, 4).unwrap().watch().is_none());
}

#[test]
fn a_kept_record_of_draws_is_reused_once_its_frames_are_gone() {
    use std::sync::Arc;
    let ring = SharedRing::detached(4, 4);
    let mut record = None;
    let frame = |record: &mut _, ready| SharedFrame::watched_with(Arc::clone(&ring), 0, ready, record).unwrap();
    let first = frame(&mut record, 1);
    let kept = Arc::clone(record.as_ref().unwrap());
    let mut watch = first.watch().unwrap();
    assert!(!watch.dropped_undrawn(), "the frame is still alive");
    // While the first frame's watch is held, a second frame gets a record of its own.
    let second = frame(&mut record, 2);
    let mut second_watch = second.watch().unwrap();
    first.mark_drawn();
    drop(first);
    assert!(!watch.dropped_undrawn(), "a drawn frame waits for its read");
    drop(second);
    assert!(second_watch.dropped_undrawn(), "the second frame's own record shows no draw");
    drop((watch, second_watch));
    // The kept record is free again: the next frame reuses it, with no draw recorded.
    drop(kept);
    let third = frame(&mut record, 3);
    let mut third_watch = third.watch().unwrap();
    assert_eq!(Arc::strong_count(record.as_ref().unwrap()), 3, "the record, the frame and its watch share one allocation");
    assert!(!third_watch.dropped_undrawn(), "the frame is still alive");
    drop(third);
    assert!(third_watch.dropped_undrawn(), "the reused record starts with no draw");
}

#[cfg(target_os = "linux")]
mod dmabuf {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::sync::Arc;

    use super::*;

    const LINEAR: DmabufLayout = DmabufLayout { format: DmabufFormat::Bgrx, modifier: MOD_LINEAR };

    #[test]
    fn every_frame_of_a_dmabuf_ring_is_readable_without_being_handed_out() {
        // The capture side keeps each buffer itself and never takes one back, so the compositor
        // reads any slot of the ring, beyond the shared textures' SLOTS too.
        let ring = SharedRing::dmabuf(64, 1, LINEAR, AdapterId(1));
        for (slot, ready) in [(0, 1), (SLOTS, 2), (MAX_BUFFERS - 1, 3)] {
            assert!(frame(&ring, slot, ready).start_reading(), "slot {slot}");
        }
        // Shared textures are read only once the capture side has handed the frame out.
        assert!(!frame(&SharedRing::detached(64, 1), 0, 1).start_reading());
    }

    #[test]
    fn a_plane_holds_its_own_copy_of_the_descriptor() {
        let (reader, mut writer) = std::io::pipe().unwrap();
        let plane = DmabufPlane::duplicate(reader.as_raw_fd(), 64, 7680).unwrap();
        assert_ne!(plane.fd.as_raw_fd(), reader.as_raw_fd());
        assert_eq!((plane.offset(), plane.stride()), (64, 7680));
        writer.write_all(&[1]).unwrap();
        drop(reader);
        drop(writer);
        // The copy stays open after the stream's own descriptor is closed.
        assert!(plane.ready(), "the copy still polls the pipe's byte");
        assert!(DmabufPlane::duplicate(-1, 0, 4).is_err());
        assert!(DmabufPlane::duplicate(i32::MAX, 0, 4).is_err(), "a number that is not open is refused");
    }

    #[test]
    fn a_frame_whose_buffer_is_still_being_written_waits_and_the_compositor_goes_on() {
        let (reader, mut writer) = std::io::pipe().unwrap();
        let ring = SharedRing::dmabuf(4, 2, LINEAR, AdapterId(1));
        assert!(ring.set_plane(0, DmabufPlane::duplicate(reader.as_raw_fd(), 0, 16).unwrap()));
        let mut handoff = Handoff::default();
        handoff.offer(frame(&ring, 0, 1));
        // The pipe stands in for a buffer whose producer has not finished: every check returns at
        // once and the frame stays.
        for _ in 0..3 {
            let done = handoff.pending().and_then(crate::dmabuf::completed).unwrap_or(0);
            assert!(handoff.take_ready(done).is_none());
        }
        assert_eq!(handoff.pending().map(SharedFrame::ready), Some(1));
        writer.write_all(&[1]).unwrap();
        let done = handoff.pending().and_then(crate::dmabuf::completed).unwrap_or(0);
        assert_eq!(handoff.take_ready(done).map(|f| f.slot()), Some(0));
        // A slot without its plane is never ready.
        assert_eq!(crate::dmabuf::completed(&frame(&ring, 1, 2)), None);
    }

    #[test]
    fn a_dmabuf_frame_with_a_pending_write_is_not_taken_on_another_frames_value() {
        let (done_reader, mut done_writer) = std::io::pipe().unwrap();
        let (busy_reader, _busy_writer) = std::io::pipe().unwrap();
        let ring = SharedRing::dmabuf(4, 2, LINEAR, AdapterId(1));
        assert!(ring.set_plane(0, DmabufPlane::duplicate(busy_reader.as_raw_fd(), 0, 16).unwrap()));
        assert!(ring.set_plane(1, DmabufPlane::duplicate(done_reader.as_raw_fd(), 0, 16).unwrap()));
        done_writer.write_all(&[1]).unwrap();
        let mut handoff = Handoff::default();
        // Readable frame 2 is offered, then frame 1, whose buffer has a write outstanding.
        handoff.offer(frame(&ring, 1, 2));
        handoff.offer(frame(&ring, 0, 1));
        let done = handoff.reached(crate::dmabuf::completed);
        assert_eq!(done, 2);
        let own = |f: &SharedFrame| crate::dmabuf::completed(f).is_some();
        assert_eq!(handoff.take_ready_where(done, own).map(|f| f.slot()), Some(1), "the readable frame is taken");
        assert!(handoff.take_ready_where(done, own).is_none(), "frame 1 keeps waiting for its buffer");
        assert_eq!(handoff.pending().map(SharedFrame::ready), Some(1));
    }

    #[test]
    fn a_finished_dmabuf_frame_is_drawn_while_the_newer_buffer_is_still_being_written() {
        let (done_reader, mut done_writer) = std::io::pipe().unwrap();
        let (busy_reader, _busy_writer) = std::io::pipe().unwrap();
        let ring = SharedRing::dmabuf(4, 2, LINEAR, AdapterId(1));
        assert!(ring.set_plane(0, DmabufPlane::duplicate(done_reader.as_raw_fd(), 0, 16).unwrap()));
        assert!(ring.set_plane(1, DmabufPlane::duplicate(busy_reader.as_raw_fd(), 0, 16).unwrap()));
        done_writer.write_all(&[1]).unwrap();
        let mut handoff = Handoff::default();
        handoff.offer(frame(&ring, 0, 1));
        handoff.offer(frame(&ring, 1, 2));
        // Frame 2's buffer still has a write outstanding; frame 1's buffer is readable.
        let done = handoff.reached(crate::dmabuf::completed);
        assert_eq!(done, 1);
        assert_eq!(handoff.take_ready(done).map(|f| f.slot()), Some(0));
        assert_eq!(handoff.pending().map(SharedFrame::ready), Some(2), "the newer frame keeps waiting");
        assert_eq!(Handoff::default().reached(crate::dmabuf::completed), 0, "nothing waits");
    }

    #[test]
    fn a_dmabuf_ring_has_a_slot_per_buffer_and_each_slot_gets_one_plane() {
        let (reader, _writer) = std::io::pipe().unwrap();
        let plane = || DmabufPlane::duplicate(reader.as_raw_fd(), 0, 16).unwrap();
        let ring = SharedRing::dmabuf(4, 2, LINEAR, AdapterId(1));
        assert_eq!((ring.slots(), ring.dmabuf_layout(), ring.adapter(), ring.keeps_alpha()), (MAX_BUFFERS, Some(LINEAR), AdapterId(1), false));
        assert!(SharedFrame::new(Arc::clone(&ring), MAX_BUFFERS - 1, 1).is_some());
        assert!(SharedFrame::new(Arc::clone(&ring), MAX_BUFFERS, 1).is_none());
        assert!(ring.set_plane(3, plane()));
        assert!(!ring.set_plane(3, plane()), "a slot's plane is set once");
        assert!(!ring.set_plane(MAX_BUFFERS, plane()));
        assert!(ring.plane(3).is_some() && ring.plane(2).is_none());
        let detached = SharedRing::detached(4, 2);
        assert!(!detached.set_plane(0, plane()), "a ring of shared textures takes no planes");
        assert_eq!((detached.slots(), detached.dmabuf_layout()), (SLOTS, None));
    }

    #[test]
    fn a_stream_reuses_the_slot_of_a_buffer_it_has_seen_and_starts_a_new_ring_when_its_buffers_change() {
        let pipes: Vec<_> = (0..MAX_BUFFERS + 1).map(|_| std::io::pipe().unwrap()).collect();
        let fd = |i: usize| pipes[i].0.as_raw_fd();
        let mut stream = DmabufStream::new();
        assert!(matches!(stream.frame(fd(0), 0, 16), Ok(None)), "a stream in memory gives no frames");
        assert!(!stream.active());
        stream.set_format(Some((4, 2, LINEAR, AdapterId(5))));
        assert!(stream.active());
        let a = stream.frame(fd(0), 0, 16).unwrap().unwrap();
        let b = stream.frame(fd(1), 0, 16).unwrap().unwrap();
        let a2 = stream.frame(fd(0), 0, 16).unwrap().unwrap();
        assert_eq!((a.slot(), b.slot(), a2.slot()), (0, 1, 0));
        assert_eq!((a.ready(), b.ready(), a2.ready()), (1, 2, 3));
        assert!(Arc::ptr_eq(a.ring(), a2.ring()));
        assert_eq!((a.width(), a.height(), a.ring().adapter()), (4, 2, AdapterId(5)));
        // A buffer whose stride changed starts a new ring.
        let c = stream.frame(fd(0), 0, 32).unwrap().unwrap();
        assert!(!Arc::ptr_eq(a.ring(), c.ring()));
        assert_eq!((c.slot(), c.ring().plane(0).map(DmabufPlane::stride)), (0, Some(32)));
        // Added or removed buffers start a new ring too.
        stream.buffers_changed();
        let d = stream.frame(fd(1), 0, 16).unwrap().unwrap();
        assert!(!Arc::ptr_eq(c.ring(), d.ring()));
        // One buffer more than the ring holds starts a new ring.
        let ring = Arc::clone(d.ring());
        for i in 2..=MAX_BUFFERS {
            let f = stream.frame(fd(i), 0, 16).unwrap().unwrap();
            assert!(Arc::ptr_eq(&ring, f.ring()), "buffer {i} fits");
        }
        let e = stream.frame(fd(0), 0, 16).unwrap().unwrap();
        assert!(!Arc::ptr_eq(&ring, e.ring()));
        assert_eq!(e.slot(), 0);
        // The compositor's refusal is seen on the stream; a new format forgets the ring.
        assert_eq!(stream.refused(), None);
        e.ring().refuse(Fallback::Modifier);
        assert_eq!(stream.refused(), Some(Fallback::Modifier));
        stream.set_format(None);
        assert_eq!(stream.refused(), None);
        assert!(matches!(stream.frame(fd(0), 0, 16), Ok(None)));
    }

    #[test]
    fn only_a_dmabuf_whose_rows_hold_the_picture_goes_to_the_driver() {
        use crate::dmabuf_ffi::{is_dmabuf, plane_fits};
        use std::os::fd::AsFd;
        let (reader, _writer) = std::io::pipe().unwrap();
        assert!(!is_dmabuf(reader.as_fd()), "a pipe is not a DMA-BUF");
        assert!(plane_fits(1920, 1080, 0, 7680, true));
        assert!(plane_fits(1920, 1080, 4096, 8192, true));
        assert!(!plane_fits(1920, 1080, 0, 7676, true), "a linear row shorter than its pixels");
        assert!(plane_fits(1920, 1080, 0, 7676, false), "a tiled layout's stride is the driver's");
        assert!(!plane_fits(0, 1080, 0, 7680, true));
        assert!(!plane_fits(1920, 0, 0, 7680, true));
        assert!(!plane_fits(1920, 1080, 0, 0, false));
        assert!(plane_fits(u32::MAX, u32::MAX, u32::MAX, u32::MAX, false), "the largest sizes do not overflow");
        assert!(!plane_fits(u32::MAX, 1, 0, u32::MAX, true), "a row of u32::MAX pixels is longer than any stride");
    }

    #[test]
    fn a_buffer_that_cannot_be_read_is_an_error_not_a_frame() {
        let mut stream = DmabufStream::new();
        stream.set_format(Some((4, 2, LINEAR, AdapterId(5))));
        assert_eq!(stream.frame(-1, 0, 16).err(), Some(Fallback::ImportFailed));
        assert_eq!(stream.frame(i32::MAX, 0, 16).err(), Some(Fallback::ImportFailed), "a closed descriptor");
        let (reader, _writer) = std::io::pipe().unwrap();
        assert_eq!(stream.frame(reader.as_raw_fd(), 0, 0).err(), Some(Fallback::ImportFailed), "a stride of 0");
        assert!(stream.frame(reader.as_raw_fd(), 0, 16).unwrap().is_some());
    }

    #[test]
    fn a_dmabuf_ring_records_the_newest_frame_the_compositor_has_read() {
        let ring = SharedRing::dmabuf(4, 2, LINEAR, AdapterId(1));
        assert_eq!(ring.dmabuf_released(), 0);
        ring.release_dmabuf(3);
        ring.release_dmabuf(2);
        assert_eq!(ring.dmabuf_released(), 3, "a frame read late does not move the value back");
        let textures = SharedRing::detached(4, 2);
        textures.release_dmabuf(5);
        assert_eq!(textures.dmabuf_released(), 0, "a ring of shared textures has no such value");
        // All of a stream's rings record into one value, which the stream reads.
        let (reader, _writer) = std::io::pipe().unwrap();
        let mut stream = DmabufStream::new();
        stream.set_format(Some((4, 2, LINEAR, AdapterId(1))));
        let first = stream.frame(reader.as_raw_fd(), 0, 16).unwrap().unwrap();
        assert_eq!(stream.released(), 0);
        stream.buffers_changed();
        let second = stream.frame(reader.as_raw_fd(), 0, 16).unwrap().unwrap();
        assert!(!Arc::ptr_eq(first.ring(), second.ring()));
        first.ring().release_dmabuf(first.ready());
        assert_eq!(stream.released(), first.ready(), "a frame of an earlier ring is seen");
        second.ring().release_dmabuf(second.ready());
        assert_eq!((stream.released(), first.ring().dmabuf_released()), (second.ready(), second.ready()));
        stream.set_format(None);
        assert_eq!(stream.released(), second.ready(), "the value outlives the stream's format");
    }
}

mod window {
    use std::collections::VecDeque;

    use super::*;
    use crate::window_capture::{Capture, MAX_SIDE, Plan, Step, Target, open_error, plan, sides};

    struct Picture {
        content: (i32, i32),
        size: (u32, u32),
    }

    fn picture(w: u32, h: u32) -> Picture {
        Picture { content: (w as i32, h as i32), size: (w, h) }
    }

    /// The system side of a window capture, without a system: pictures are queued by the test.
    struct Fake {
        alive: bool,
        pictures: VecDeque<Picture>,
        pool: (i32, i32),
        released: u64,
        rings: Vec<(u32, u32)>,
        resized: Vec<(i32, i32)>,
        copies: Vec<(usize, u64, (u32, u32))>,
    }

    impl Fake {
        fn new(w: i32, h: i32) -> Fake {
            Fake { alive: true, pictures: VecDeque::new(), pool: (w, h), released: 0, rings: Vec::new(), resized: Vec::new(), copies: Vec::new() }
        }
    }

    impl Target for Fake {
        type Picture = Picture;
        fn alive(&self) -> bool {
            self.alive
        }
        fn next(&mut self) -> Result<Option<Picture>, CaptureError> {
            // The newest picture wins, as the system's frame pool hands out the newest one.
            let newest = self.pictures.pop_back();
            self.pictures.clear();
            Ok(newest)
        }
        fn sizes(p: &Picture) -> ((i32, i32), (u32, u32)) {
            (p.content, p.size)
        }
        fn pool_size(&self) -> (i32, i32) {
            self.pool
        }
        fn resize_pool(&mut self, width: i32, height: i32) -> Result<(), CaptureError> {
            self.pool = (width, height);
            self.resized.push((width, height));
            Ok(())
        }
        fn new_ring(&mut self, width: u32, height: u32) -> Result<std::sync::Arc<SharedRing>, CaptureError> {
            self.rings.push((width, height));
            Ok(SharedRing::detached(width, height))
        }
        fn released(&self) -> u64 {
            self.released
        }
        fn copy(&mut self, p: Picture, slot: usize, ready: u64) -> Result<(), CaptureError> {
            self.copies.push((slot, ready, p.size));
            Ok(())
        }
    }

    fn shared(g: Result<Grab, CaptureError>) -> SharedFrame {
        match g {
            Ok(Grab::Frame(f)) => f,
            other => panic!("expected a frame, got {other:?}"),
        }
    }

    #[test]
    fn an_older_windows_or_a_refused_window_falls_back_and_a_closed_one_is_looked_for_again() {
        const E_NOINTERFACE: i32 = 0x8000_4002_u32 as i32;
        const REGDB_E_CLASSNOTREG: i32 = 0x8004_0154_u32 as i32;
        const E_ACCESSDENIED: i32 = 0x8007_0005_u32 as i32;
        const E_INVALIDARG: i32 = 0x8007_0057_u32 as i32;
        const INVALID_WINDOW: i32 = 0x8007_0578_u32 as i32;
        const DEVICE_REMOVED: i32 = 0x887A_0005_u32 as i32;
        let unsupported = CaptureError::Fallback(Fallback::Unsupported);
        let refused = CaptureError::Fallback(Fallback::Refused);
        // An older Windows: no capture classes, or a pool or session interface it does not have.
        assert_eq!(open_error(Step::Support, REGDB_E_CLASSNOTREG, ""), unsupported);
        assert_eq!(open_error(Step::Support, E_INVALIDARG, ""), unsupported);
        assert_eq!(open_error(Step::Item, REGDB_E_CLASSNOTREG, ""), unsupported);
        assert_eq!(open_error(Step::Pool, E_NOINTERFACE, ""), unsupported);
        // A window the system does not let be captured.
        assert_eq!(open_error(Step::Item, E_ACCESSDENIED, ""), refused);
        assert_eq!(open_error(Step::Item, E_INVALIDARG, ""), refused);
        assert_eq!(open_error(Step::Session, E_ACCESSDENIED, ""), refused);
        // A window that closed before it was opened, and a device that went away.
        assert!(matches!(open_error(Step::Item, INVALID_WINDOW, "gone"), CaptureError::Lost(m) if m.contains("gone")));
        assert!(matches!(open_error(Step::Pool, DEVICE_REMOVED, ""), CaptureError::Failed(_)));
        assert!(matches!(open_error(Step::Device, E_INVALIDARG, ""), CaptureError::Failed(_)));
    }

    #[test]
    fn a_window_ring_on_another_adapter_or_that_failed_to_import_sends_the_capture_back_to_memory() {
        for reason in [Fallback::OtherAdapter, Fallback::ImportFailed, Fallback::UnsupportedBackend] {
            let mut capture = Capture::new(Fake::new(4, 2)).unwrap();
            capture.ring().refuse(reason);
            assert_eq!(capture.grab(Instant::now()).err(), Some(CaptureError::Fallback(reason)));
        }
        // The importer's adapter check is the one the display capture uses.
        let window = AdapterId::from_parts(3, 0);
        assert_eq!(check_import(Backend::Dx12, window, Some(AdapterId::from_parts(4, 0))), Err(Fallback::OtherAdapter));
    }

    #[test]
    fn a_window_picture_is_copied_into_the_ring_and_a_closed_window_is_lost() {
        let mut capture = Capture::new(Fake::new(4, 2)).unwrap();
        let now = Instant::now();
        assert!(matches!(capture.grab(now), Ok(Grab::Unchanged)), "no picture yet");
        capture.target.pictures.push_back(picture(4, 2));
        let f = shared(capture.grab(now));
        assert_eq!((f.slot(), f.ready(), f.width(), f.height()), (0, 1, 4, 2));
        assert_eq!(capture.target.copies, vec![(0, 1, (4, 2))]);
        assert!(matches!(capture.grab(now), Ok(Grab::Unchanged)), "an unchanged window gives nothing");
        capture.target.alive = false;
        assert!(matches!(capture.grab(now), Err(CaptureError::Lost(_))));
    }

    #[test]
    fn a_resized_window_gets_buffers_and_then_a_ring_of_its_new_size() {
        let mut capture = Capture::new(Fake::new(4, 2)).unwrap();
        let now = Instant::now();
        let first = capture.ring().id();
        // The window grew: the picture in the old buffer holds only part of it and is dropped.
        capture.target.pictures.push_back(Picture { content: (8, 6), size: (4, 2) });
        assert!(matches!(capture.grab(now), Ok(Grab::Unchanged)));
        assert_eq!(capture.target.resized, vec![(8, 6)]);
        assert!(capture.target.copies.is_empty());
        // The next picture is in a buffer of the new size and goes into a new ring of that size.
        capture.target.pictures.push_back(picture(8, 6));
        let f = shared(capture.grab(now));
        assert_eq!((f.width(), f.height(), f.ready()), (8, 6, 1));
        assert_ne!(f.ring().id(), first);
        assert_eq!(capture.target.rings, vec![(4, 2), (8, 6)]);
    }

    #[test]
    fn a_minimized_or_oversized_window_gives_no_picture() {
        let mut capture = Capture::new(Fake::new(4, 2)).unwrap();
        let now = Instant::now();
        capture.target.pictures.push_back(Picture { content: (0, 0), size: (4, 2) });
        assert!(matches!(capture.grab(now), Ok(Grab::Unchanged)));
        assert!(capture.target.resized.is_empty() && capture.target.copies.is_empty(), "a minimized window keeps its buffers");
        let big = MAX_SIDE as i32 + 1;
        capture.target.pictures.push_back(Picture { content: (big, 2), size: (4, 2) });
        assert!(matches!(capture.grab(now), Err(CaptureError::Failed(_))), "no shared texture holds it");
        assert!(matches!(sides(0, 5), Err(CaptureError::Lost(_))));
        assert!(matches!(sides(-1, 5), Err(CaptureError::Lost(_))));
        assert_eq!(sides(MAX_SIDE as i32, 1).ok(), Some((MAX_SIDE, 1)));
        assert!(Capture::new(Fake::new(0, 0)).is_err(), "a window with no area opens no ring");
        assert_eq!(plan((4, 2), (4, 2), (4, 2), (4, 2)).ok(), Some(Plan::Copy { new_ring: false }));
        assert_eq!(plan((4, 2), (0, 2), (4, 2), (4, 2)).ok(), Some(Plan::Skip));
    }

    #[test]
    fn a_late_release_leaves_the_newest_picture_held_and_the_capture_goes_on() {
        let mut capture = Capture::new(Fake::new(4, 2)).unwrap();
        let now = Instant::now();
        for ready in 1..=SLOTS as u64 {
            capture.target.pictures.push_back(picture(4, 2));
            assert_eq!(shared(capture.grab(now)).ready(), ready);
        }
        // The compositor has released none of them: the capture returns at once and keeps the
        // newest picture, and a newer one replaces it.
        capture.target.pictures.push_back(picture(4, 2));
        assert!(matches!(capture.grab(now), Ok(Grab::Unchanged)));
        capture.target.pictures.push_back(Picture { content: (4, 2), size: (4, 2) });
        assert!(matches!(capture.grab(now), Ok(Grab::Unchanged)));
        assert_eq!(capture.target.copies.len(), SLOTS);
        // Once the first texture is released, the held picture is copied without a new one.
        capture.target.released = 1;
        let f = shared(capture.grab(now));
        assert_eq!((f.slot(), f.ready()), (0, SLOTS as u64 + 1));
        assert!(matches!(capture.grab(now), Ok(Grab::Unchanged)), "the held picture is copied once");
    }
}

fn exported(ring: &std::sync::Arc<ExportRing>, slot: usize, ready: u64) -> ExportFrame {
    ExportFrame::new(std::sync::Arc::clone(ring), slot, ready).unwrap()
}

#[test]
fn an_export_needs_a_known_compositor_adapter_and_a_backend_that_shares_textures() {
    let a = AdapterId::from_parts(7, 0);
    let with = Backend::Vulkan { external_memory: true, timeline: true };
    assert_eq!(check_export(Backend::Dx12, Some(a)), Ok(a), "the ring is made on the compositor's own adapter");
    assert_eq!(check_export(with, Some(a)), Ok(a));
    assert_eq!(check_export(Backend::Other, Some(a)), Err(Fallback::UnsupportedBackend));
    assert_eq!(check_export(Backend::Other, None), Err(Fallback::UnsupportedBackend));
    assert_eq!(check_export(Backend::Dx12, None), Err(Fallback::OtherAdapter), "a driver that does not report its adapter");
    assert_eq!(check_export(with, None), Err(Fallback::OtherAdapter));
    assert_eq!(check_export(Backend::Vulkan { external_memory: false, timeline: true }, Some(a)), Err(Fallback::MissingExtension));
    assert_eq!(check_export(Backend::Vulkan { external_memory: true, timeline: false }, Some(a)), Err(Fallback::MissingExtension));
}

#[test]
fn a_dmabuf_export_needs_vulkan_the_extensions_timeline_semaphores_and_a_modifier() {
    let a = AdapterId::from_parts(7, 0);
    let with = Backend::Vulkan { external_memory: true, timeline: true };
    let linear = [MOD_LINEAR];
    assert_eq!(check_dmabuf_export(with, Some(a), &linear), Ok(a));
    assert_eq!(check_dmabuf_export(Backend::Other, Some(a), &linear), Err(Fallback::UnsupportedBackend));
    assert_eq!(check_dmabuf_export(Backend::Vulkan { external_memory: false, timeline: true }, Some(a), &linear), Err(Fallback::MissingExtension));
    assert_eq!(check_dmabuf_export(Backend::Vulkan { external_memory: true, timeline: false }, Some(a), &linear), Err(Fallback::MissingExtension));
    assert_eq!(check_dmabuf_export(with, None, &linear), Err(Fallback::OtherAdapter), "a driver that does not report its device");
    assert_eq!(check_dmabuf_export(with, Some(a), &[]), Err(Fallback::Modifier), "no modifier the device can export the picture in");
    assert_eq!(check_dmabuf_export(Backend::Other, Some(a), &[]), Err(Fallback::UnsupportedBackend), "the backend is checked first");
    // A Windows export runs on Direct3D 12; DMA-BUFs are shared through Vulkan only.
    assert_eq!(check_dmabuf_export(Backend::Dx12, Some(a), &linear), Err(Fallback::UnsupportedBackend));
    assert_eq!(check_export(Backend::Dx12, Some(a)), Ok(a), "the Windows check is unchanged");
}

#[test]
fn an_nv12_picture_fits_its_buffer_only_with_rows_and_planes_inside_it() {
    // A 64 x 2 picture: two luma rows of 64 bytes, then one chroma row.
    assert!(nv12_planes_fit(64, 2, 192, [0, 128], [64, 64], [128, 64], true));
    assert!(nv12_planes_fit(64, 2, 4096, [0, 2048], [256, 256], [512, 256], true), "padded rows");
    assert!(!nv12_planes_fit(64, 2, 191, [0, 128], [64, 64], [128, 63], true), "the chroma row ends past the buffer");
    assert!(!nv12_planes_fit(64, 2, 192, [0, 128], [63, 64], [128, 64], true), "a linear row shorter than the picture");
    assert!(nv12_planes_fit(64, 2, 192, [0, 128], [32, 64], [128, 64], false), "a tiled layout's pitch is the driver's");
    assert!(!nv12_planes_fit(64, 2, 192, [0, 128], [0, 64], [128, 64], false), "a pitch of 0");
    assert!(!nv12_planes_fit(0, 2, 192, [0, 128], [64, 64], [128, 64], true));
    assert!(!nv12_planes_fit(64, 0, 192, [0, 128], [64, 64], [128, 64], true));
    assert!(!nv12_planes_fit(64, 2, 192, [0, u32::MAX], [64, 64], [128, 64], true), "a chroma plane past the end");
    let largest = u64::MAX - u64::from(u32::MAX);
    assert!(
        nv12_planes_fit(u32::MAX - 1, u32::MAX, u64::MAX, [u32::MAX; 2], [u32::MAX; 2], [largest; 2], true),
        "the largest values do not overflow"
    );
    // Linear rows must lie inside their plane's reported bytes, not only inside the buffer.
    assert!(!nv12_planes_fit(4, 4, 24, [0, 16], [4, 4], [1, 1], true), "no reported plane holds a row");
    assert!(!nv12_planes_fit(4, 4, 24, [0, 16], [4, 4], [16, 7], true), "the chroma plane holds 7 of its 8 bytes");
    assert!(nv12_planes_fit(4, 4, 24, [0, 16], [4, 4], [16, 8], true));
    assert!(nv12_planes_fit(4, 2, 20, [0, 16], [8, 8], [12, 4], true), "a last row without padding after it");
    assert!(nv12_planes_fit(3, 3, 22, [0, 12], [4, 4], [11, 8], true), "the last row needs only its pixels");
    // A 3-pixel row has two chroma pairs: 4 bytes, past a 3-byte pitch.
    assert!(!nv12_planes_fit(3, 2, 9, [0, 6], [3, 3], [6, 3], true), "an odd width needs a whole chroma pair");
    assert!(nv12_planes_fit(3, 2, 10, [0, 6], [3, 4], [6, 4], true));
    assert!(!nv12_planes_fit(u32::MAX, 2, u64::MAX, [0, 0], [u32::MAX; 2], [1, 1], true), "the chroma row of the widest odd picture");
    assert!(nv12_planes_fit(4, 3, 64, [0, 32], [4, 4], [12, 8], true), "an odd height rounds the chroma rows up");
    assert!(!nv12_planes_fit(4, 3, 39, [0, 32], [4, 4], [12, 7], true));
    assert!(!nv12_planes_fit(64, 2, 192, [0, 128], [64, 64], [0, 64], true), "a plane of no bytes");
}

/// In a tiled layout the driver's plane sizes, not pitch x rows, are the planes' extent.
#[test]
fn a_tiled_nv12_picture_fits_by_the_plane_sizes_the_driver_reports() {
    // A pitch of 4096 bytes times 2 rows ends past the 6144-byte buffer, but the driver reports a
    // 4096-byte luma plane and a 2048-byte chroma plane, both inside it.
    assert!(nv12_planes_fit(64, 2, 6144, [0, 4096], [4096, 4096], [4096, 2048], false), "pitch x rows is not a tiled plane's extent");
    // Pitches that read as fitting, with reported planes that end past the buffer.
    assert!(!nv12_planes_fit(64, 2, 192, [0, 128], [64, 64], [128, 4096], false), "the reported chroma plane ends past the buffer");
    assert!(!nv12_planes_fit(64, 2, 192, [0, 128], [64, 64], [256, 64], false), "the reported luma plane ends past the buffer");
}

/// Tickets are signaled in the order they were handed out; one never submitted may be skipped,
/// and an older one after a newer one is refused.
#[test]
fn export_tickets_are_signaled_in_the_order_they_were_handed_out() {
    let mut signaled = 0;
    assert!(crate::export::in_order(&mut signaled, 1));
    assert!(crate::export::in_order(&mut signaled, 3), "ticket 2 was never submitted");
    assert!(!crate::export::in_order(&mut signaled, 2), "ticket 3's signal went out first");
    assert!(!crate::export::in_order(&mut signaled, 3), "a ticket handed in twice");
    assert_eq!(signaled, 3);
    assert!(crate::export::in_order(&mut signaled, 4));
}

#[test]
fn a_linux_export_image_holds_whole_16_pixel_blocks() {
    assert_eq!(ExportRing::padded_size(1920, 1080), Some((1920, 1088)));
    assert_eq!(ExportRing::padded_size(1280, 720), Some((1280, 720)));
    assert_eq!(ExportRing::padded_size(2, 2), Some((16, 16)));
    assert_eq!(ExportRing::padded_size(u32::MAX - 1, 2), None, "no overflow");
}

#[test]
fn a_device_number_is_the_one_the_c_library_makes() {
    // /dev/dri/renderD128 is 226:128.
    assert_eq!(crate::export::dev_number(226, 128), 0xe280);
    assert_eq!(crate::export::dev_number(226, 0), 226 << 8);
    assert_eq!(crate::export::dev_number(0x1000, 0), 0x1000 << 32, "the high bits of a major number");
    assert_eq!(crate::export::dev_number(0, 0x100), 0x100 << 12, "the high bits of a minor number");
    assert_eq!(crate::export::dev_number(u32::MAX, u32::MAX), u64::MAX, "every bit has its place");
}

struct Counter(std::sync::atomic::AtomicU64, std::sync::atomic::AtomicBool);

impl crate::export::ReadyCounter for Counter {
    fn reached(&self) -> Option<u64> {
        let readable = self.1.load(std::sync::atomic::Ordering::Acquire);
        readable.then(|| self.0.load(std::sync::atomic::Ordering::Acquire))
    }
}

#[test]
fn a_ring_reads_its_counter_while_it_exists_and_keeps_the_last_value() {
    use std::sync::atomic::Ordering;
    let ring = ExportRing::detached(64, 2);
    let counter = std::sync::Arc::new(Counter(0.into(), true.into()));
    let weak: std::sync::Weak<Counter> = std::sync::Arc::downgrade(&counter);
    ring.count_ready_with(weak);
    let late = exported(&ring, 0, 2);
    assert!(!late.is_ready(), "the copy is still running");
    counter.0.store(2, Ordering::Release);
    assert!(late.is_ready(), "the encoder side reads the counter without the compositor");
    counter.0.store(5, Ordering::Release);
    assert_eq!(ring.ready(), 5);
    ring.set_ready(4);
    assert_eq!(ring.ready(), 5, "the value only grows");
    // A second counter is ignored.
    let other = std::sync::Arc::new(Counter(9.into(), true.into()));
    let weak: std::sync::Weak<Counter> = std::sync::Arc::downgrade(&other);
    ring.count_ready_with(weak);
    assert_eq!(ring.ready(), 5);
    drop(counter);
    assert_eq!(ring.ready(), 5, "the value stays once the compositor side is gone");
}

/// A counter whose value grows on every read, like a semaphore the queue signals between reads.
struct Advancing(std::sync::atomic::AtomicU64);

impl crate::export::ReadyCounter for Advancing {
    fn reached(&self) -> Option<u64> {
        Some(self.0.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1)
    }
}

/// The value a caller compares is the value the ring keeps: a counter read again after the ring
/// took its value would leave the ring behind once the counter is gone.
#[test]
fn a_ring_keeps_the_counter_value_its_caller_compares() {
    let ring = ExportRing::detached(64, 2);
    let counter = Advancing(0.into());
    let read = ring.observe_counter(&counter);
    assert_eq!(read, Some(ring.ready()), "the ring keeps the value that was compared");
    assert_eq!(read, Some(1), "the counter was read once");
}

/// A counter that cannot be read records why later frames may never become ready, whichever side
/// reads it, and leaves the value it last gave. A copy still running records nothing.
#[test]
fn a_counter_that_cannot_be_read_stops_the_export_and_keeps_its_last_value() {
    use std::sync::atomic::Ordering;
    let ring = ExportRing::detached(64, 2);
    let counter = std::sync::Arc::new(Counter(2.into(), true.into()));
    let weak: std::sync::Weak<Counter> = std::sync::Arc::downgrade(&counter);
    ring.count_ready_with(weak);
    let (done, late) = (exported(&ring, 0, 2), exported(&ring, 1, 3));
    assert!(done.is_ready() && !late.is_ready());
    assert_eq!(ring.fallback(), None, "the copy of the later frame is still running");
    counter.1.store(false, Ordering::Release);
    assert!(!late.is_ready());
    assert_eq!(ring.fallback(), Some(Fallback::DeviceLost), "the encoder side's read failed");
    assert!(done.is_ready(), "the frame seen to finish stays ready");

    let ring = ExportRing::detached(64, 2);
    ring.observe_ready(1);
    assert_eq!(ring.observe_counter(&*counter), None);
    assert_eq!((ring.ready(), ring.fallback()), (1, Some(Fallback::DeviceLost)), "the compositor side's read failed");
}

/// Only the compositor's device moves a Linux ring with DMA-BUFs to a new ready value.
#[cfg(target_os = "linux")]
#[test]
fn a_linux_ring_with_buffers_ignores_set_ready() {
    let ring = ExportRing::of_dmabufs(AdapterId::from_parts(7, 0), 64, 2, vec![], None);
    ring.set_ready(1);
    assert_eq!(ring.ready(), 0, "the copy of frame 1 may still run");
    ring.observe_ready(1);
    assert_eq!(ring.ready(), 1);
}

/// The last ready value is the one read from the device: an unread or short value records why
/// the later frames never become ready.
#[test]
fn a_ring_settles_on_the_value_its_device_reached() {
    let ring = ExportRing::detached(64, 2);
    ring.settle_ready(Some(3), 3);
    assert_eq!((ring.ready(), ring.fallback()), (3, None));
    let ring = ExportRing::detached(64, 2);
    ring.settle_ready(Some(2), 3);
    assert_eq!((ring.ready(), ring.fallback()), (2, Some(Fallback::DeviceLost)));
    let ring = ExportRing::detached(64, 2);
    ring.settle_ready(None, 3);
    assert_eq!((ring.ready(), ring.fallback()), (0, Some(Fallback::DeviceLost)));
}

#[test]
fn an_export_ring_needs_even_sides() {
    let a = AdapterId::from_parts(7, 0);
    for (w, h) in [(0, 2), (2, 0), (3, 2), (2, 3), (u32::MAX, 2)] {
        assert_eq!(ExportRing::open(a, w, h).err(), Some(Fallback::ImportFailed), "{w} x {h}");
    }
    #[cfg(not(windows))]
    assert_eq!(ExportRing::open(a, 64, 2).err(), Some(Fallback::Unsupported));
}

#[test]
fn the_encoders_refusal_is_kept_and_frames_name_a_slot_of_the_ring() {
    let ring = ExportRing::detached(4, 2);
    assert_eq!(ring.fallback(), None);
    ring.refuse(Fallback::NoEncoder);
    ring.refuse(Fallback::ImportFailed);
    assert_eq!(ring.fallback(), Some(Fallback::NoEncoder));
    assert_eq!(Fallback::from_code(Fallback::NoEncoder.code()), Some(Fallback::NoEncoder));
    assert!(ExportFrame::new(ring.clone(), SLOTS, 1).is_none());
    assert!(ExportFrame::new(ring.clone(), usize::MAX, 1).is_none());
    let f = exported(&ring, SLOTS - 1, 9);
    assert_eq!((f.slot(), f.ready(), f.width(), f.height()), (SLOTS - 1, 9, 4, 2));
    assert_ne!(ExportRing::detached(4, 2).id(), ring.id(), "every ring has its own id");
}

#[test]
fn a_late_copy_leaves_the_frame_queued_and_the_encoder_goes_on() {
    let ring = ExportRing::detached(64, 2);
    let mut feed = Feed::default();
    assert!(feed.take_ready().is_none(), "nothing offered");
    assert!(!feed.copy_running(), "nothing waits for a copy");
    assert!(feed.offer(exported(&ring, 0, 1), 100).is_none());
    assert!(feed.offer(exported(&ring, 1, 2), 200).is_none());
    // The compositor's copy is behind: each call returns at once and both frames stay queued.
    for _ in 0..3 {
        assert!(feed.take_ready().is_none());
        assert_eq!((feed.waiting(), feed.reading()), (2, 0));
        assert!(feed.copy_running(), "a flush waits for this copy");
    }
    // The first copy finished: only that frame is taken, in order.
    ring.set_ready(1);
    assert!(!feed.copy_running(), "the oldest frame can be encoded");
    let (first, pts) = feed.take_ready().unwrap();
    assert_eq!((first.ready(), pts), (1, 100));
    assert!(feed.take_ready().is_none(), "the second copy is still running");
    assert!(feed.copy_running());
    assert_eq!((feed.waiting(), feed.reading()), (1, 1));
    // The texture goes back only once the frame's packet is out.
    assert_eq!(feed.out(0), 0);
    assert_eq!(ring.released(), 0);
    assert_eq!(feed.out(1), 1);
    assert_eq!(ring.released(), 1);
    ring.set_ready(2);
    assert_eq!(feed.take_ready().map(|(f, p)| (f.ready(), p)), Some((2, 200)));
    assert_eq!(feed.out(5), 1, "only frames being read are handed back");
    assert_eq!(ring.released(), 2);
    // A lower value does not take the released fence back.
    ring.release(1);
    assert_eq!(ring.released(), 2);
}

#[test]
fn a_frame_beyond_the_rings_textures_drops_the_oldest_and_a_stopped_encoder_hands_back_finished_copies() {
    let ring = ExportRing::detached(64, 2);
    let mut feed = Feed::default();
    for value in 1..=SLOTS as u64 {
        assert!(feed.offer(exported(&ring, value as usize - 1, value), value as i64).is_none());
    }
    let dropped = feed.offer(exported(&ring, 0, SLOTS as u64 + 1), SLOTS as i64 + 1).unwrap();
    assert_eq!(dropped.ready(), 1, "the oldest frame, whose texture was written again");
    assert_eq!(ring.released(), 0, "a dropped frame does not hand back the frames before it");
    assert_eq!(feed.waiting(), SLOTS);
    ring.set_ready(2);
    assert!(feed.take_ready().is_some());
    // A frame being encoded is not handed back by a later frame that is dropped.
    assert!(feed.offer(exported(&ring, 1, SLOTS as u64 + 2), SLOTS as i64 + 2).is_none());
    assert_eq!(feed.offer(exported(&ring, 2, SLOTS as u64 + 3), SLOTS as i64 + 3).map(|f| f.ready()), Some(3));
    assert_eq!(ring.released(), 0);
    assert_eq!(feed.reading(), 1);
    assert!(!feed.stalled());
    // The copy of the newest frame is still running when the encoder stops.
    ring.set_ready(SLOTS as u64 + 2);
    assert_eq!(feed.drain(), SLOTS, "the frames not taken are not encoded");
    assert_eq!((feed.waiting(), feed.reading()), (0, 0));
    assert_eq!(ring.released(), SLOTS as u64 + 2, "every texture but the one still being written is handed back");
    assert_eq!(feed.drain(), 0);
    assert_eq!(ring.released(), SLOTS as u64 + 2);
}

#[test]
fn an_encoder_that_holds_every_texture_with_no_packet_out_is_stalled() {
    let ring = ExportRing::detached(64, 2);
    let mut feed = Feed::default();
    ring.set_ready(u64::MAX);
    for value in 1..=SLOTS as u64 {
        assert!(!feed.stalled(), "a texture is still free");
        assert!(feed.offer(exported(&ring, value as usize - 1, value), value as i64).is_none());
        assert!(feed.take_ready().is_some());
    }
    assert!(feed.stalled(), "the compositor has no texture left to export into");
    assert_eq!(feed.out(1), 1);
    assert!(!feed.stalled(), "a packet out frees a texture");
}

#[test]
fn frames_the_queue_dropped_still_hold_their_textures_until_a_later_release() {
    let ring = ExportRing::detached(64, 2);
    let mut feed = Feed::default();
    // The queue to the encoder dropped frame 1; frames 2 and 3 arrive and are being read.
    ring.set_ready(3);
    for value in 2..=3 {
        assert!(feed.offer(exported(&ring, value as usize - 1, value), value as i64).is_none());
        assert!(feed.take_ready().is_some());
    }
    assert!(feed.stalled(), "frame 1's texture is not handed back yet either");
    assert_eq!(feed.out(1), 1);
    assert!(!feed.stalled(), "frame 2's release covers frame 1");
    // A frame still to be encoded is not a stall.
    let mut feed = Feed::default();
    for value in 4..=6 {
        assert!(feed.offer(exported(&ring, value as usize - 4, value), value as i64).is_none());
    }
    ring.set_ready(5);
    assert!(feed.take_ready().is_some() && feed.take_ready().is_some());
    assert!(!feed.stalled(), "frame 6 still waits for its copy");
}

#[test]
fn a_session_on_a_ring_read_before_counts_only_its_own_frames() {
    let ring = ExportRing::detached(64, 2);
    ring.set_ready(10);
    ring.release(8);
    let mut feed = Feed::default();
    for value in 9..=10 {
        assert!(feed.offer(exported(&ring, value as usize - 9, value), value as i64).is_none());
        assert!(feed.take_ready().is_some());
    }
    assert!(!feed.stalled(), "one texture is still free");
}

/// How long a test waits for another thread before it reports that thread as stuck.
const WAIT: Duration = Duration::from_secs(10);

#[test]
fn a_release_while_another_is_signaling_returns_at_once_and_its_value_is_signaled() {
    let gate = std::sync::Arc::new(export::ReleaseGate::default());
    let mut signaled = Vec::new();
    let mut contender = None;
    let mut returned = None;
    let held = gate.release(5, |value| {
        if signaled.is_empty() {
            // A second thread releases while this call holds the gate; it must not wait for it. A
            // release that waited would never return while the gate is held, so the holder stops
            // waiting after `WAIT` and opens the gate, and the test fails instead of hanging.
            let (done, answer) = std::sync::mpsc::channel();
            let other = std::sync::Arc::clone(&gate);
            let signaled_too = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let flag = std::sync::Arc::clone(&signaled_too);
            let thread = std::thread::spawn(move || {
                let result = other.release(9, |_| {
                    flag.store(true, std::sync::atomic::Ordering::Release);
                    true
                });
                let _ = done.send(result);
            });
            returned = Some(answer.recv_timeout(WAIT).ok());
            contender = Some((thread, signaled_too));
        }
        signaled.push(value);
        true
    });
    let (thread, signaled_too) = contender.unwrap();
    assert!(thread.join().is_ok());
    assert_eq!(returned, Some(Some(true)), "the second release returns at once, without signaling");
    assert!(!signaled_too.load(std::sync::atomic::Ordering::Acquire), "only the caller that holds the gate signals");
    assert!(held);
    assert_eq!(signaled, [5, 9], "the holder signals the value left while it was signaling");
    // A value not above the highest one signaled is not signaled again.
    assert!(gate.release(7, |_| panic!("the fence never goes back")));
    // A signal that cannot be queued is reported, and the next release tries the value again.
    assert!(!gate.release(12, |_| false));
    let mut again = Vec::new();
    assert!(gate.release(10, |value| {
        again.push(value);
        true
    }));
    assert_eq!(again, [12]);
}

#[test]
fn a_removed_device_counts_no_frame_as_done_and_records_why() {
    let ring = ExportRing::detached(64, 2);
    assert_eq!(ring.completed(7), 7);
    assert_eq!(ring.fallback(), None, "an ordinary fence value is kept");
    assert_eq!(ring.completed(export::REMOVED), 0);
    assert_eq!(ring.fallback(), Some(Fallback::DeviceRemoved));
    // With nothing counted as done, no frame is ready and no written texture is free.
    let frame = exported(&ring, 0, 1);
    assert!(frame.ring().completed(export::REMOVED) < frame.ready());
    let mut slots = SlotTable::default();
    for _ in 0..SLOTS {
        let slot = slots.pick_released(0).unwrap();
        slots.fill_released(slot, Instant::now()).unwrap();
    }
    assert!(slots.pick_released(export::REMOVED).is_some(), "the raw value would free a texture");
    assert_eq!(slots.pick_released(ring.completed(export::REMOVED)), None, "every texture holds a frame");
}

/// Once the queue has finished, a fence is raised only to the value its semaphore was read at:
/// a short or unread value leaves the later frames not done and says the work did not finish. A
/// fence that cannot be raised to a value the semaphore reached is recorded as a failed import.
#[test]
fn a_fence_is_raised_only_to_the_value_its_semaphore_reached() {
    let mut raised = Vec::new();
    let mut raise = |v| {
        raised.push(v);
        true
    };
    assert_eq!(export::settle(Some(3), 3, &mut raise), None);
    assert_eq!(export::settle(Some(4), 3, &mut raise), None);
    assert_eq!(export::settle(Some(2), 3, &mut raise), Some(Fallback::DeviceRemoved), "a device lost before the last signal");
    assert_eq!(export::settle(None, 3, &mut raise), Some(Fallback::DeviceRemoved), "a value that could not be read");
    assert_eq!(raised, [3, 4, 2]);
    assert_eq!(export::settle(Some(3), 3, |_| false), Some(Fallback::ImportFailed), "the fence could not be set");
    assert_eq!(export::settle(Some(2), 3, |_| false), Some(Fallback::DeviceRemoved), "a short value stays a lost device");
}

#[test]
fn a_frame_given_again_is_refused_while_it_waits_and_after_its_texture_went_back() {
    let ring = ExportRing::detached(64, 2);
    let mut feed = Feed::default();
    let first = exported(&ring, 0, 1);
    assert!(feed.offer(first.clone(), 100).is_none());
    // The same frame again while it waits.
    assert!(!feed.accepts(&first));
    assert_eq!(feed.offer(first.clone(), 101).map(|f| f.ready()), Some(1));
    assert_eq!(feed.waiting(), 1, "the copy is not queued");
    ring.set_ready(1);
    assert!(feed.take_ready().is_some());
    assert_eq!(feed.out(1), 1);
    // Its texture went back and the compositor wrote frame 4 into it: the old frame is refused.
    let newer = exported(&ring, 0, 4);
    assert!(feed.offer(newer, 400).is_none());
    assert!(!feed.accepts(&first));
    assert_eq!(feed.offer(first, 102).map(|f| f.ready()), Some(1));
    assert_eq!(feed.waiting(), 1);
    // A frame older than the newest offered is refused too.
    assert!(!feed.accepts(&exported(&ring, 1, 3)));
    // A session on a ring read before refuses the frames that went back before it started.
    ring.set_ready(4);
    ring.release(4);
    let feed = Feed::default();
    assert!(!feed.accepts(&exported(&ring, 0, 4)));
    assert!(feed.accepts(&exported(&ring, 1, 5)));
}

#[test]
fn a_session_on_a_ring_refuses_a_frame_whose_release_is_queued_but_not_finished() {
    let ring = ExportRing::detached(64, 2);
    ring.hold_releases.store(true, std::sync::atomic::Ordering::Release);
    ring.set_ready(2);
    let mut feed = Feed::default();
    for value in 1..=2 {
        assert!(feed.offer(exported(&ring, value as usize - 1, value), value as i64).is_none());
        assert!(feed.take_ready().is_some());
    }
    assert_eq!(feed.out(2), 2);
    assert_eq!(ring.released(), 0, "the release is queued and has not run");
    // A replacement session gets a copy of frame 2: its texture may be written again any moment.
    let mut next = Feed::default();
    assert!(!next.accepts(&exported(&ring, 1, 2)));
    assert_eq!(next.offer(exported(&ring, 1, 2), 2).map(|f| f.ready()), Some(2));
    assert!(next.accepts(&exported(&ring, 2, 3)));
    ring.finish_releases();
    assert_eq!(ring.released(), 2);
}

#[test]
fn a_stopped_encoders_textures_go_back_once_their_copies_finish() {
    let ring = ExportRing::detached(64, 2);
    let mut feed = Feed::default();
    for value in 1..=SLOTS as u64 {
        assert!(feed.offer(exported(&ring, value as usize - 1, value), value as i64).is_none());
    }
    // Every copy is still running when the encoder stops.
    assert_eq!(feed.drain(), SLOTS);
    assert_eq!(ring.released(), 0, "a texture being written is not handed back");
    assert_eq!(ring.handed_back(), SLOTS as u64, "no later session takes those frames");
    ring.reclaim();
    assert_eq!(ring.released(), 0, "the copies have not finished");
    ring.set_ready(SLOTS as u64 - 1);
    ring.reclaim();
    assert_eq!(ring.released(), 0, "the newest copy has not finished");
    // Every copy finished: the compositor gets the whole ring back.
    ring.set_ready(SLOTS as u64);
    ring.reclaim();
    assert_eq!(ring.released(), SLOTS as u64);
    let mut slots = SlotTable::default();
    for _ in 0..SLOTS {
        let slot = slots.pick_released(0).unwrap();
        slots.fill_released(slot, Instant::now()).unwrap();
    }
    assert!(slots.pick_released(ring.released()).is_some());
}

/// A session that starts while the compositor hands back a stopped encoder's frame still refuses
/// that frame: the frame stays counted as handed back between the reads of the ring's counters.
#[test]
fn a_session_started_while_a_stopped_encoders_frame_is_reclaimed_refuses_that_frame() {
    let ring = ExportRing::detached(64, 2);
    let mut feed = Feed::default();
    assert!(feed.offer(exported(&ring, 2, 3), 3).is_none());
    // The encoder stops during the copy of frame 3, and the copy then finishes.
    assert_eq!(feed.drain(), 1);
    ring.set_ready(3);
    assert_eq!(ring.released(), 0);
    // The compositor reclaims frame 3 while the next session reads the ring.
    let weak = std::sync::Arc::downgrade(&ring);
    *ring.between_reads.lock().unwrap() = Some(Box::new(move || {
        if let Some(ring) = weak.upgrade() {
            ring.reclaim();
        }
    }));
    let mut next = Feed::default();
    assert_eq!(next.offer(exported(&ring, 2, 3), 3).map(|f| f.ready()), Some(3), "frame 3's texture went back");
    assert_eq!(ring.released(), 3, "the reclaim ran during the reads");
    assert!(next.offer(exported(&ring, 0, 4), 4).is_none(), "a newer frame is taken");
}

#[test]
fn a_removed_device_on_the_compositors_side_counts_no_captured_frame_as_done() {
    let ring = SharedRing::detached(64, 2);
    assert_eq!(ring.completed(7), 7);
    assert_eq!(ring.fallback(), None, "an ordinary fence value is kept");
    assert_eq!(ring.completed(export::REMOVED), 0);
    assert_eq!(ring.fallback(), Some(Fallback::DeviceRemoved));
    let mut handoff = Handoff::default();
    handoff.offer(frame(&ring, 0, 1));
    assert!(handoff.take_ready(ring.completed(export::REMOVED)).is_none());
}

#[test]
fn an_imported_handle_gets_a_memory_type_both_it_and_the_image_allow() {
    use crate::fallback::memory_type;
    // The image allows types 0 and 1, the handle only type 1.
    assert_eq!(memory_type(0b11, 0b10, [true, true]), Some(1));
    assert_eq!(memory_type(0b11, 0b11, [true, true]), Some(0));
    // Only device-local types count.
    assert_eq!(memory_type(0b111, 0b111, [false, false, true]), Some(2));
    assert_eq!(memory_type(0b01, 0b10, [true, true]), None, "no type is in both masks");
    assert_eq!(memory_type(0b10, 0b10, [true]), None, "a type the device does not list");
}

#[test]
fn the_export_copy_needs_a_luma_plane_of_the_rings_size_and_a_chroma_plane_of_half() {
    use crate::export::planes_fit;
    assert!(planes_fit(64, 2, (64, 2), (32, 1)));
    assert!(!planes_fit(64, 2, (128, 2), (32, 1)), "a luma plane wider than the ring");
    assert!(!planes_fit(64, 2, (64, 2), (64, 2)), "a chroma plane of the full size");
    assert!(!planes_fit(64, 2, (64, 4), (32, 2)));
}

#[test]
fn a_vulkan_device_without_external_memory_or_timeline_semaphores_says_which_is_needed() {
    let message = Fallback::MissingExtension.to_string();
    assert!(message.contains("shared textures") && message.contains("timeline semaphores"), "{message}");
}

#[test]
fn packets_hand_back_frames_by_count_even_when_two_frames_share_a_time() {
    let ring = ExportRing::detached(64, 2);
    let mut feed = Feed::default();
    ring.set_ready(u64::MAX);
    for value in 1..=2 {
        assert!(feed.offer(exported(&ring, value as usize - 1, value), 7).is_none());
        assert!(feed.take_ready().is_some());
    }
    assert_eq!(feed.out(1), 1, "the first packet is out; the second frame is still being read");
    assert_eq!((ring.released(), feed.reading()), (1, 1));
    assert_eq!(feed.out(1), 1);
    assert_eq!((ring.released(), feed.reading()), (2, 0));
}

#[cfg(feature = "wgpu")]
mod gpu {
    use super::*;

    /// The tests in this module run one at a time, so no two threads create instances and devices
    /// at once.
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        static GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());
        GPU.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn device() -> Option<(wgpu::Device, wgpu::Queue)> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let Ok(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())) else {
            eprintln!("no graphics adapter: this test is skipped");
            return None;
        };
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()
    }

    fn texture(device: &wgpu::Device, w: u32, h: u32, usage: wgpu::TextureUsages) -> wgpu::Texture {
        device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8Unorm,
            usage,
            view_formats: &[],
        })
    }

    /// Read a 64 x 1 BGRA texture back (64 texels make a 256-byte row).
    fn read(device: &wgpu::Device, queue: &wgpu::Queue, tex: &wgpu::Texture) -> Vec<u8> {
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 256,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        enc.copy_texture_to_buffer(
            tex.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(256), rows_per_image: Some(1) },
            },
            wgpu::Extent3d { width: 64, height: 1, depth_or_array_layers: 1 },
        );
        queue.submit([enc.finish()]);
        buffer.map_async(wgpu::MapMode::Read, .., |r| r.unwrap());
        device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        buffer.get_mapped_range(..).unwrap().to_vec()
    }

    #[test]
    fn the_opaque_copy_keeps_the_color_and_sets_alpha() {
        let _gpu = serial();
        let Some((device, queue)) = device() else { return };
        let src = texture(&device, 64, 1, wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST);
        let dst = texture(&device, 64, 1, wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC);
        let mut texels = Vec::new();
        for i in 0..64u8 {
            texels.extend([i, i.wrapping_mul(3), 255 - i, i % 2 * 255]);
        }
        queue.write_texture(
            src.as_image_copy(),
            &texels,
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(256), rows_per_image: Some(1) },
            wgpu::Extent3d { width: 64, height: 1, depth_or_array_layers: 1 },
        );
        let mut opaque = Opaque::new(&device);
        let bind = opaque.bind(&device, &src.create_view(&Default::default()));
        let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        opaque.draw(&device, &mut enc, &bind, &dst.create_view(&Default::default()), wgpu::TextureFormat::Bgra8Unorm);
        queue.submit([enc.finish()]);
        let out = read(&device, &queue, &dst);
        for (i, (got, want)) in out.chunks(4).zip(texels.chunks(4)).enumerate() {
            assert_eq!(&got[..3], &want[..3], "texel {i} keeps its color");
            assert_eq!(got[3], 255, "texel {i} is opaque");
        }
    }

    #[test]
    fn a_window_picture_keeps_its_alpha_and_a_display_picture_does_not() {
        let _gpu = serial();
        assert!(!SharedRing::detached(4, 2).keeps_alpha(), "a display's ring is drawn opaque");
        let Some((device, queue)) = device() else { return };
        let src = texture(&device, 64, 1, wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST);
        let dst = texture(&device, 64, 1, wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC);
        // Premultiplied texels: opaque, half covered, and one with no coverage.
        let mut texels = Vec::new();
        let mut want = Vec::new();
        for i in 0..64u8 {
            let alpha: u8 = match i {
                0 => 0,
                _ if i % 2 == 0 => 255,
                _ => 128,
            };
            let straight = if alpha == 0 { [0, 0, 0] } else { [i.wrapping_mul(4), 255 - i, i.wrapping_mul(3)] };
            let pre = straight.map(|c| ((u32::from(c) * u32::from(alpha) + 127) / 255) as u8);
            texels.extend([pre[0], pre[1], pre[2], alpha]);
            want.push([straight[0], straight[1], straight[2], alpha]);
        }
        queue.write_texture(
            src.as_image_copy(),
            &texels,
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(256), rows_per_image: Some(1) },
            wgpu::Extent3d { width: 64, height: 1, depth_or_array_layers: 1 },
        );
        let mut opaque = Opaque::new(&device);
        let bind = opaque.bind(&device, &src.create_view(&Default::default()));
        let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        opaque.draw_keeping_alpha(&device, &mut enc, &bind, &dst.create_view(&Default::default()), wgpu::TextureFormat::Bgra8Unorm);
        queue.submit([enc.finish()]);
        let out = read(&device, &queue, &dst);
        for (i, (got, want)) in out.chunks(4).zip(&want).enumerate() {
            assert_eq!(got[3], want[3], "texel {i} keeps its alpha");
            for c in 0..3 {
                // Undoing the multiplication of an 8-bit value is exact to within 2 steps.
                assert!(got[c].abs_diff(want[c]) <= 2, "texel {i} has straight color: {got:?}, want {want:?}");
            }
        }
    }

    #[test]
    fn a_ring_the_device_cannot_open_records_why_and_drops_the_frame() {
        let _gpu = serial();
        let Some((device, queue)) = device() else { return };
        let ring = SharedRing::detached(64, 1);
        let format = wgpu::TextureFormat::Bgra8Unorm;
        let asked = std::cell::Cell::new(0);
        let target = || {
            asked.set(asked.get() + 1);
            Some(texture(&device, 64, 1, wgpu::TextureUsages::RENDER_ATTACHMENT).create_view(&Default::default()))
        };
        let mut importer = Importer::new();
        importer.poll();
        assert_eq!(importer.draw(&device, &queue, format, |_, _| target()), Ok(Drawn::Idle));
        importer.offer(frame(&ring, 0, 1));
        let reason = importer.draw(&device, &queue, format, |_, _| target()).unwrap_err();
        assert_eq!(ring.fallback(), Some(reason));
        assert!(importer.pending().is_none());
        // A later frame of the same ring is dropped with the recorded reason, without another
        // attempt to open it.
        importer.offer(frame(&ring, 1, 2));
        assert_eq!(importer.draw(&device, &queue, format, |_, _| target()), Err(reason));
        assert_eq!(importer.draw(&device, &queue, format, |_, _| target()), Ok(Drawn::Idle));
        assert_eq!(asked.get(), 0, "no target is made for a frame that is not drawn");
    }

    /// wgpu's no-op adapter, which every machine has.
    fn noop_adapter() -> wgpu::Adapter {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = wgpu::Backends::NOOP;
        desc.backend_options.noop = wgpu::NoopBackendOptions { enable: true, ..Default::default() };
        let instance = wgpu::Instance::new(desc);
        pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())).expect("the no-op adapter")
    }

    /// A device of `adapter` with those of `features` it has.
    fn open(adapter: &wgpu::Adapter, features: wgpu::Features) -> (wgpu::Device, wgpu::Queue) {
        let desc = wgpu::DeviceDescriptor { required_features: features & adapter.features(), ..Default::default() };
        pollster::block_on(adapter.request_device(&desc)).expect("the adapter opens a device")
    }

    #[test]
    fn only_textures_of_the_device_pass_the_device_check() {
        let _gpu = serial();
        // Both devices come from one adapter: wgpu resolves a texture through its own instance.
        let adapter = noop_adapter();
        let (device, _queue) = open(&adapter, wgpu::Features::empty());
        let (other, _other_queue) = open(&adapter, wgpu::Features::empty());
        let plane = |device: &wgpu::Device| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d { width: 4, height: 4, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::R8Unorm,
                usage: wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            })
        };
        let (own, foreign) = (plane(&device), plane(&other));
        assert!(crate::export::textures_of(&device, std::slice::from_ref(&own)), "a texture of the device");
        assert!(!crate::export::textures_of(&device, std::slice::from_ref(&foreign)), "a texture of another device");
        assert!(!crate::export::textures_of(&device, &[own, foreign]), "one texture of another device among the planes");
    }

    #[test]
    fn the_copy_that_readies_the_planes_uses_their_own_formats() {
        let _gpu = serial();
        let Some((device, queue)) = device() else { return };
        let plane = |format, w, h| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            })
        };
        // The converter's NV12 planes.
        let planes = [plane(wgpu::TextureFormat::R8Uint, 64, 2), plane(wgpu::TextureFormat::Rg8Uint, 32, 1)];
        let formats = |s: &[wgpu::Texture]| s.iter().map(wgpu::Texture::format).collect::<Vec<_>>();
        let scratch = crate::export::scratch_for(&device, &planes, None);
        assert_eq!(formats(&scratch), formats(&planes));
        let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let mut encoder = device.create_command_encoder(&Default::default());
        for (p, s) in planes.iter().zip(&scratch) {
            encoder.copy_texture_to_texture(p.as_image_copy(), s.as_image_copy(), wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 });
        }
        queue.submit([encoder.finish()]);
        assert!(pollster::block_on(validation.pop()).is_none(), "each copy is valid");
        // Planes of other formats get new scratch textures; the same formats keep them.
        // A wgpu texture compares equal only to itself and its clones.
        let unorm = [plane(wgpu::TextureFormat::R8Unorm, 64, 2), plane(wgpu::TextureFormat::Rg8Unorm, 32, 1)];
        let uint_scratch = scratch.clone();
        let scratch = crate::export::scratch_for(&device, &unorm, Some(scratch));
        assert_eq!(formats(&scratch), formats(&unorm));
        assert!(scratch.iter().zip(&uint_scratch).all(|(new, old)| new != old), "other formats get new textures");
        let kept = scratch.clone();
        assert_eq!(crate::export::scratch_for(&device, &unorm, Some(scratch)), kept, "the same formats keep the textures");
    }

    /// The machine's Vulkan adapter, or `None` on a machine without a Vulkan driver. CI installs a
    /// software one, so a missing adapter fails there.
    #[cfg(target_os = "linux")]
    fn vulkan_adapter() -> Option<wgpu::Adapter> {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = wgpu::Backends::VULKAN;
        let instance = wgpu::Instance::new(desc);
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()));
        assert!(adapter.is_ok() || std::env::var_os("CI").is_none(), "no Vulkan adapter on CI: {:?}", adapter.err());
        adapter.ok()
    }

    /// A DMA-BUF ring whose slot 0 holds a pipe in place of a buffer, readable so that a frame in
    /// it is ready and the import is tried.
    #[cfg(target_os = "linux")]
    fn pipe_ring(layout: DmabufLayout, device: AdapterId) -> (std::sync::Arc<SharedRing>, std::io::PipeReader) {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        let (reader, mut writer) = std::io::pipe().unwrap();
        writer.write_all(&[1]).unwrap();
        let ring = SharedRing::dmabuf(64, 1, layout, device);
        assert!(ring.set_plane(0, DmabufPlane::duplicate(reader.as_raw_fd(), 0, 256).unwrap()));
        (ring, reader)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_dmabuf_ring_on_a_compositor_not_on_vulkan_falls_back_for_the_backend() {
        let _gpu = serial();
        let (device, queue) = open(&noop_adapter(), wgpu::Features::empty());
        let (ring, _pipe) = pipe_ring(DmabufLayout { format: DmabufFormat::Bgrx, modifier: MOD_LINEAR }, AdapterId(1));
        let mut importer = Importer::new();
        importer.offer(frame(&ring, 0, 1));
        assert_eq!(importer.draw(&device, &queue, wgpu::TextureFormat::Bgra8Unorm, |_, _| None), Err(Fallback::UnsupportedBackend));
        assert_eq!(ring.fallback(), Some(Fallback::UnsupportedBackend));
        assert_eq!(crate::dmabuf_ffi::caps(&device).err(), Some(Fallback::UnsupportedBackend));
    }

    /// A frame is recorded as read only once the GPU has finished the work submitted before it, it
    /// is marked as drawn at once, and a ring of shared textures records nothing.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_dmabuf_frame_is_recorded_as_read_once_the_submitted_work_has_finished() {
        let _gpu = serial();
        let (device, queue) = open(&noop_adapter(), wgpu::Features::empty());
        let (ring, _pipe) = pipe_ring(DmabufLayout { format: DmabufFormat::Bgrx, modifier: MOD_LINEAR }, AdapterId(1));
        queue.submit([device.create_command_encoder(&Default::default()).finish()]);
        let drawn = SharedFrame::watched(std::sync::Arc::clone(&ring), 0, 4).unwrap();
        let mut watch = drawn.watch().unwrap();
        crate::import::release_dmabuf_after_submitted(&queue, &drawn);
        drop(drawn);
        assert!(!watch.dropped_undrawn(), "a drawn frame waits for its read");
        device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        assert_eq!(ring.dmabuf_released(), 4);
        let textures = SharedRing::detached(64, 1);
        crate::import::release_dmabuf_after_submitted(&queue, &SharedFrame::new(std::sync::Arc::clone(&textures), 0, 5).unwrap());
        device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        assert_eq!(textures.dmabuf_released(), 0);
    }

    /// The read is recorded only when the completion callback runs, not when the frame is drawn.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_dmabuf_frame_is_recorded_as_read_only_when_its_completion_arrives() {
        let (ring, _pipe) = pipe_ring(DmabufLayout { format: DmabufFormat::Bgrx, modifier: MOD_LINEAR }, AdapterId(1));
        let drawn = SharedFrame::watched(std::sync::Arc::clone(&ring), 0, 4).unwrap();
        let mut watch = drawn.watch().unwrap();
        let mut pending = None;
        crate::import::release_dmabuf_when(&drawn, |done| pending = Some(done));
        drop(drawn);
        assert!(!watch.dropped_undrawn(), "a drawn frame waits for its read");
        assert_eq!(ring.dmabuf_released(), 0, "nothing is read while the GPU work is pending");
        pending.take().expect("a DMA-BUF frame registers its completion").run();
        assert_eq!(ring.dmabuf_released(), 4);
        let textures = SharedRing::detached(64, 1);
        let mut registered = false;
        crate::import::release_dmabuf_when(&SharedFrame::new(std::sync::Arc::clone(&textures), 0, 5).unwrap(), |_| registered = true);
        assert!(!registered, "a ring of shared textures registers nothing");
    }

    /// On a Vulkan device: without the DMA-BUF feature the reason is the extension; with it, a ring
    /// of another device, a modifier the device cannot read, and a descriptor that is not a DMA-BUF
    /// each give their own reason.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_vulkan_compositor_imports_only_buffers_it_can_read() {
        let _gpu = serial();
        let format = wgpu::TextureFormat::Bgra8Unorm;
        let linear = DmabufLayout { format: DmabufFormat::Bgrx, modifier: MOD_LINEAR };
        let Some(adapter) = vulkan_adapter() else {
            eprintln!("no Vulkan driver on this machine: this test is skipped");
            return;
        };
        let (plain, plain_queue) = open(&adapter, wgpu::Features::empty());
        assert_eq!(crate::dmabuf_ffi::caps(&plain).err(), Some(Fallback::MissingExtension));
        let (ring, _pipe) = pipe_ring(linear, AdapterId(1));
        let mut importer = Importer::new();
        importer.offer(frame(&ring, 0, 1));
        assert_eq!(importer.draw(&plain, &plain_queue, format, |_, _| None), Err(Fallback::MissingExtension));

        let (device, queue) = open(&adapter, wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF);
        let Ok(caps) = crate::dmabuf_ffi::caps(&device) else {
            eprintln!("the Vulkan driver cannot import DMA-BUFs: the rest of this test is skipped");
            return;
        };
        let other = AdapterId(caps.device.0 ^ 1);
        let (ring, _pipe) = pipe_ring(linear, other);
        let mut importer = Importer::new();
        importer.offer(frame(&ring, 0, 1));
        assert_eq!(importer.draw(&device, &queue, format, |_, _| None), Err(Fallback::OtherAdapter));
        let unknown = DmabufLayout { format: DmabufFormat::Bgrx, modifier: MOD_INVALID };
        let (ring, _pipe) = pipe_ring(unknown, caps.device);
        importer.offer(frame(&ring, 0, 1));
        assert_eq!(importer.draw(&device, &queue, format, |_, _| None), Err(Fallback::Modifier));
        let Some(&modifier) = caps.modifiers(DmabufFormat::Bgrx).first() else {
            eprintln!("the Vulkan driver lists no modifier for BGRx: the rest of this test is skipped");
            return;
        };
        let (ring, _pipe) = pipe_ring(DmabufLayout { format: DmabufFormat::Bgrx, modifier }, caps.device);
        importer.offer(frame(&ring, 0, 1));
        // The pipe is not a DMA-BUF, so it never reaches the driver.
        assert_eq!(importer.draw(&device, &queue, format, |_, _| None), Err(Fallback::ImportFailed));
        assert_eq!(ring.fallback(), Some(Fallback::ImportFailed));
    }

    #[test]
    fn the_export_copy_needs_8_bit_one_and_two_channel_plane_formats() {
        use crate::export::plane_formats_fit;
        use wgpu::TextureFormat as F;
        assert!(plane_formats_fit(F::R8Uint, F::Rg8Uint), "the converter's planes");
        assert!(plane_formats_fit(F::R8Unorm, F::Rg8Unorm));
        assert!(plane_formats_fit(F::R8Snorm, F::Rg8Sint));
        assert!(!plane_formats_fit(F::Rgba8Unorm, F::Rg8Unorm), "a four-byte luma plane");
        assert!(!plane_formats_fit(F::R8Unorm, F::R16Float), "a two-byte chroma format of another family");
        assert!(!plane_formats_fit(F::Rg8Unorm, F::R8Unorm), "the planes swapped");
        assert!(!plane_formats_fit(F::R16Uint, F::Rg16Uint), "16-bit planes");
    }

    /// The copy into an export ring reads the planes outside wgpu's tracking, so the ticket keeps
    /// them until the queue has finished the work submitted before it is dropped.
    #[test]
    fn a_value_kept_until_done_outlives_the_submitted_work() {
        use std::sync::Arc;
        let _gpu = serial();
        let Some((device, queue)) = device() else { return };
        let value = Arc::new(());
        let src = texture(&device, 64, 1, wgpu::TextureUsages::COPY_SRC);
        let dst = texture(&device, 64, 1, wgpu::TextureUsages::COPY_DST);
        let mut encoder = device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_texture(src.as_image_copy(), dst.as_image_copy(), wgpu::Extent3d { width: 64, height: 1, depth_or_array_layers: 1 });
        queue.submit([encoder.finish()]);
        drop(crate::export::UntilDone::new(&queue, Arc::clone(&value)));
        assert_eq!(Arc::strong_count(&value), 2, "kept while the submitted work may run");
        device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        assert_eq!(Arc::strong_count(&value), 1, "dropped once the queue has finished it");
    }

    #[test]
    fn copies_from_the_same_planes_share_one_entry_that_keeps_them() {
        use std::sync::Arc;
        let _gpu = serial();
        let Some((device, queue)) = device() else { return };
        let planes = [texture(&device, 64, 2, wgpu::TextureUsages::COPY_SRC), texture(&device, 32, 1, wgpu::TextureUsages::COPY_SRC)];
        let mut kept = None;
        let first = crate::export::kept_planes(&mut kept, &queue, &planes);
        let second = crate::export::kept_planes(&mut kept, &queue, &planes);
        assert!(Arc::ptr_eq(&first, &second), "the same planes make no new entry");
        assert_eq!(first.get().map(Vec::as_slice), Some(&planes[..]), "the entry holds the planes");
        let other = [texture(&device, 64, 2, wgpu::TextureUsages::COPY_SRC), texture(&device, 32, 1, wgpu::TextureUsages::COPY_SRC)];
        let third = crate::export::kept_planes(&mut kept, &queue, &other);
        assert!(!Arc::ptr_eq(&first, &third), "other planes get a new entry");
        assert_eq!(Arc::strong_count(&first), 2, "the tickets of the old planes still hold them");
        assert!(kept.as_ref().is_some_and(|k| Arc::ptr_eq(k, &third)));
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    #[test]
    fn elsewhere_than_windows_an_export_reports_the_fallback() {
        let _gpu = serial();
        let Some((device, queue)) = device() else { return };
        assert_eq!(device_backend(&device), (Backend::Other, None));
        assert_eq!(Exporter::open(&device, &queue, 64, 2).err(), Some(Fallback::Unsupported));
        assert_eq!(Exporter::open(&device, &queue, 63, 2).err(), Some(Fallback::ImportFailed));
    }

    /// A compositor that runs on neither Direct3D 12 nor Vulkan exports nothing, for the backend;
    /// odd sides are refused first.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_linux_compositor_not_on_vulkan_exports_nothing() {
        let _gpu = serial();
        let (device, queue) = open(&noop_adapter(), wgpu::Features::empty());
        assert_eq!(device_backend(&device), (Backend::Other, None));
        assert!(crate::dmabuf_ffi::export_backend(&device).is_none());
        assert_eq!(Exporter::open(&device, &queue, 64, 2).err(), Some(Fallback::UnsupportedBackend));
        assert_eq!(Exporter::open(&device, &queue, 63, 2).err(), Some(Fallback::ImportFailed));
    }

    /// A Vulkan device opened without the DMA-BUF feature still has the extensions when the adapter
    /// has them, since wgpu enables them anyway; one without them gives the extension as the reason.
    /// With the feature, the ring opens with three DMA-BUFs whose planes hold the picture, a copy goes into a free
    /// image and its frame becomes ready once the queue has finished, without the compositor
    /// polling; or the reason the driver cannot export comes back.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_linux_vulkan_compositor_exports_dmabufs_or_says_why_not() {
        let _gpu = serial();
        let Some(adapter) = vulkan_adapter() else {
            eprintln!("no Vulkan driver on this machine: this test is skipped");
            return;
        };
        let (plain, plain_queue) = open(&adapter, wgpu::Features::empty());
        if let (Backend::Vulkan { external_memory: false, .. }, _) = device_backend(&plain) {
            assert_eq!(Exporter::open(&plain, &plain_queue, 64, 2).err(), Some(Fallback::MissingExtension));
        }
        let (device, queue) = open(&adapter, wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF);
        let (backend, adapter) = device_backend(&device);
        let mut exporter = match Exporter::open(&device, &queue, 64, 2) {
            Ok(e) => e,
            Err(reason) => {
                let expected = check_export(backend, adapter).err().unwrap_or(Fallback::Modifier);
                assert!(reason == expected || reason == Fallback::ImportFailed, "{reason:?} for {backend:?}");
                eprintln!("the Vulkan driver cannot export NV12 DMA-BUFs ({reason}): the rest of this test is skipped");
                return;
            }
        };
        let ring = std::sync::Arc::clone(exporter.ring());
        for slot in 0..SLOTS {
            let buffer = ring.buffer(slot).expect("a buffer in every slot");
            // The images hold whole 16 x 16 blocks.
            assert_eq!(buffer.image_size(), (64, 16));
            let linear = buffer.modifier() == MOD_LINEAR;
            assert!(nv12_planes_fit(64, 16, buffer.size(), buffer.offsets(), buffer.pitches(), buffer.plane_sizes(), linear));
            assert!(crate::dmabuf_ffi::is_dmabuf(buffer.fd()));
        }
        assert!(ring.buffer(SLOTS).is_none());
        let plane = |format, w, h| texture_of(&device, format, w, h);
        let planes = [plane(wgpu::TextureFormat::R8Unorm, 64, 2), plane(wgpu::TextureFormat::Rg8Unorm, 32, 1)];
        let mut encoder = device.create_command_encoder(&Default::default());
        exporter.prepare(&device, &mut encoder, &planes);
        let (commands, ticket) = exporter.copy(&device, &planes, Instant::now()).unwrap().unwrap();
        queue.submit([encoder.finish(), commands]);
        let frame = exporter.submitted(ticket).unwrap();
        assert_eq!((frame.width(), frame.height(), frame.ready()), (64, 2, 1));
        device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        assert!(frame.is_ready(), "the encoder side reads the semaphore itself");
        // A ticket of this exporter is refused by another one, which goes on as it was.
        let mut other = Exporter::open(&device, &queue, 64, 2).unwrap();
        let mut encoder = device.create_command_encoder(&Default::default());
        exporter.prepare(&device, &mut encoder, &planes);
        let (commands, ticket) = exporter.copy(&device, &planes, Instant::now()).unwrap().unwrap();
        queue.submit([encoder.finish(), commands]);
        assert_eq!(other.submitted(ticket).err(), Some(Fallback::ImportFailed));
        assert_eq!(other.ring().fallback(), None);
        drop(other);
        // A queue of another device opens no export, and planes named as another device's are refused.
        assert_eq!(Exporter::open(&device, &plain_queue, 64, 2).err(), Some(Fallback::ImportFailed));
        let mut third = Exporter::open(&device, &queue, 64, 2).unwrap();
        assert_eq!(third.copy(&plain, &planes, Instant::now()).err(), Some(Fallback::ImportFailed));
        drop(third);
        // The encoder refused the session: later frames come back with its reason.
        ring.refuse(Fallback::NoEncoder);
        assert_eq!(exporter.copy(&device, &planes, Instant::now()).err(), Some(Fallback::NoEncoder));
        // The ring outlives the export and keeps the last value.
        drop(exporter);
        device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        assert_eq!(ring.ready(), 1);
    }

    #[cfg(target_os = "linux")]
    fn texture_of(device: &wgpu::Device, format: wgpu::TextureFormat, w: u32, h: u32) -> wgpu::Texture {
        device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        })
    }

    /// Each padded texel of a plane is written once, from the nearest texel of the picture's edge,
    /// and nothing is read outside the picture.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_padding_of_a_linux_export_image_repeats_the_pictures_edge() {
        use ash::vk;
        for (src, dst) in
            [((1920u32, 1080u32), (1920u32, 1088u32)), ((960, 540), (960, 544)), ((2, 2), (16, 16)), ((30, 8), (32, 16)), ((64, 16), (64, 16))]
        {
            let regions = crate::dmabuf_ffi::padding_regions(src, dst, vk::ImageAspectFlags::PLANE_1);
            let mut written = std::collections::HashMap::new();
            for r in &regions {
                assert_eq!(r.dst_subresource.aspect_mask, vk::ImageAspectFlags::PLANE_1);
                assert_eq!(r.src_subresource.aspect_mask, vk::ImageAspectFlags::COLOR);
                for dy in 0..r.extent.height {
                    for dx in 0..r.extent.width {
                        let (sx, sy) = (r.src_offset.x as u32 + dx, r.src_offset.y as u32 + dy);
                        let (x, y) = (r.dst_offset.x as u32 + dx, r.dst_offset.y as u32 + dy);
                        assert!(sx < src.0 && sy < src.1, "{src:?}: a read outside the picture");
                        assert!(x < dst.0 && y < dst.1, "{dst:?}: a write outside the plane");
                        assert!(x >= src.0 || y >= src.1, "{src:?}: a write into the picture");
                        assert_eq!((sx, sy), (x.min(src.0 - 1), y.min(src.1 - 1)), "the nearest edge texel");
                        assert!(written.insert((x, y), ()).is_none(), "a texel written twice");
                    }
                }
            }
            assert_eq!(written.len() as u32, dst.0 * dst.1 - src.0 * src.1, "{src:?} in {dst:?}");
        }
        assert!(crate::dmabuf_ffi::padding_regions((0, 0), (16, 16), vk::ImageAspectFlags::PLANE_0).is_empty());
    }

    /// The raw copy into an export texture, on every backend, reads planes of one byte per texel
    /// for luma and two for chroma: the converter's R8 and RG8 formats. A four-byte texture of the
    /// right size is refused.
    #[test]
    fn an_export_copy_reads_only_planes_of_the_nv12_texel_sizes() {
        use crate::export::{copy_planes_fit, plane_formats_fit};
        use wgpu::TextureFormat as F;
        assert!(!plane_formats_fit(F::R8Unorm, F::Rgba8Unorm), "a four-byte chroma texture");
        assert!(!plane_formats_fit(F::Stencil8, F::Rg8Unorm), "a stencil texture");
        // `Exporter::copy` checks the formats as well as the sizes before it records any command.
        assert!(copy_planes_fit(64, 2, ((64, 2), F::R8Uint), ((32, 1), F::Rg8Uint)));
        assert!(!copy_planes_fit(64, 2, ((64, 2), F::Rgba8Unorm), ((32, 1), F::Rg8Uint)), "a four-byte luma texture of the ring's size");
        assert!(!copy_planes_fit(64, 2, ((64, 2), F::R8Uint), ((32, 1), F::Rgba8Unorm)), "a four-byte chroma texture of half the size");
        assert!(!copy_planes_fit(64, 2, ((128, 2), F::R8Uint), ((32, 1), F::Rg8Uint)), "a luma plane wider than the ring");
    }

    /// The Linux export image is one non-disjoint NV12 image too, so its barriers name the color
    /// aspect and cover both planes.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_linux_export_ownership_barriers_name_the_color_aspect_of_the_whole_image() {
        use ash::vk;
        for outside in [vk::QUEUE_FAMILY_EXTERNAL, vk::QUEUE_FAMILY_FOREIGN_EXT] {
            let [acquire, hand_back] = crate::dmabuf_ffi::export_barriers(vk::Image::null(), 3, outside);
            for barrier in [acquire, hand_back] {
                assert_eq!(barrier.subresource_range.aspect_mask, vk::ImageAspectFlags::COLOR);
                assert_eq!((barrier.subresource_range.level_count, barrier.subresource_range.layer_count), (1, 1));
            }
            assert_eq!((acquire.src_queue_family_index, acquire.dst_queue_family_index), (outside, 3));
            assert_eq!((acquire.old_layout, acquire.new_layout), (vk::ImageLayout::UNDEFINED, vk::ImageLayout::TRANSFER_DST_OPTIMAL));
            assert_eq!((hand_back.src_queue_family_index, hand_back.dst_queue_family_index), (3, outside));
            assert_eq!((hand_back.old_layout, hand_back.new_layout), (vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::GENERAL));
        }
    }

    /// The other side of a DMA-BUF is the foreign queue family on a device opened with its
    /// extension, and the external one on a device that must not name the foreign one.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_dmabuf_is_passed_to_the_foreign_queue_family_where_the_device_has_it() {
        use crate::dmabuf_ffi::{import_barrier, outside_family};
        use ash::vk;
        let dmabuf = ash::ext::external_memory_dma_buf::NAME;
        assert_eq!(outside_family(&[dmabuf, ash::ext::queue_family_foreign::NAME]), vk::QUEUE_FAMILY_FOREIGN_EXT);
        assert_eq!(outside_family(&[dmabuf]), vk::QUEUE_FAMILY_EXTERNAL);
        let outside = vk::QUEUE_FAMILY_FOREIGN_EXT;
        let acquire = import_barrier(vk::Image::null(), 3, outside, true);
        assert_eq!((acquire.src_queue_family_index, acquire.dst_queue_family_index), (outside, 3));
        assert_eq!((acquire.old_layout, acquire.new_layout), (vk::ImageLayout::GENERAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL));
        assert_eq!((acquire.src_access_mask, acquire.dst_access_mask), (vk::AccessFlags::empty(), vk::AccessFlags::SHADER_READ));
        let hand_back = import_barrier(vk::Image::null(), 3, outside, false);
        assert_eq!((hand_back.src_queue_family_index, hand_back.dst_queue_family_index), (3, outside));
        assert_eq!((hand_back.old_layout, hand_back.new_layout), (vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, vk::ImageLayout::GENERAL));
        assert_eq!((hand_back.src_access_mask, hand_back.dst_access_mask), (vk::AccessFlags::SHADER_READ, vk::AccessFlags::empty()));
    }

    /// On a Windows device that can share textures, the export ring opens and a frame's planes are
    /// copied into a free texture; anywhere else the reason comes back.
    #[cfg(windows)]
    #[test]
    fn a_windows_compositor_exports_its_frames_or_says_why_not() {
        let _gpu = serial();
        let Some((device, queue)) = device() else { return };
        let (backend, adapter) = device_backend(&device);
        let mut exporter = match Exporter::open(&device, &queue, 64, 2) {
            Ok(e) => e,
            Err(reason) => {
                // The preflight's reason when it fails; otherwise only opening the ring's
                // resources can fail.
                match check_export(backend, adapter) {
                    Err(expected) => assert_eq!(reason, expected),
                    Ok(_) => assert!(matches!(reason, Fallback::Unsupported | Fallback::ImportFailed), "{reason:?}"),
                }
                return;
            }
        };
        let plane = |format, w, h| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        };
        let planes = [plane(wgpu::TextureFormat::R8Unorm, 64, 2), plane(wgpu::TextureFormat::Rg8Unorm, 32, 1)];
        let mut encoder = device.create_command_encoder(&Default::default());
        exporter.prepare(&device, &mut encoder, &planes);
        let (commands, ticket) = exporter.copy(&device, &planes, Instant::now()).unwrap().unwrap();
        queue.submit([encoder.finish(), commands]);
        let frame = exporter.submitted(ticket).unwrap();
        assert_eq!((frame.width(), frame.height(), frame.ready()), (64, 2, 1));
        // The encoder refused the session: later frames come back with its reason.
        exporter.ring().refuse(Fallback::NoEncoder);
        assert_eq!(exporter.copy(&device, &planes, Instant::now()).err(), Some(Fallback::NoEncoder));
    }

    /// A device on wgpu's Vulkan backend, opened with those of `features` the adapter has.
    #[cfg(windows)]
    fn vulkan(features: wgpu::Features) -> Option<(wgpu::Device, wgpu::Queue)> {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = wgpu::Backends::VULKAN;
        let instance = wgpu::Instance::new(desc);
        let Ok(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())) else {
            eprintln!("no Vulkan adapter: this test is skipped");
            return None;
        };
        let desc = wgpu::DeviceDescriptor { required_features: features & adapter.features(), ..Default::default() };
        pollster::block_on(adapter.request_device(&desc)).ok()
    }

    #[cfg(windows)]
    #[test]
    fn a_vulkan_compositor_opens_rings_of_its_own_adapter() {
        let _gpu = serial();
        let Some((device, queue)) = vulkan(wgpu::Features::VULKAN_EXTERNAL_MEMORY_WIN32) else { return };
        let (Some(own), timeline) = crate::vulkan_ffi::adapter(&device).expect("a Vulkan device") else {
            eprintln!("the Vulkan driver does not report its adapter: this test is skipped");
            return;
        };
        // A ring of another adapter is refused for the adapter, not for the backend.
        let other = SharedRing::detached_on(64, 1, AdapterId(own.0 ^ 1));
        let mut importer = Importer::new();
        importer.offer(frame(&other, 0, 1));
        assert_eq!(importer.draw(&device, &queue, wgpu::TextureFormat::Bgra8Unorm, |_, _| None), Err(Fallback::OtherAdapter));
        assert_eq!(other.fallback(), Some(Fallback::OtherAdapter));
        // A ring of its own adapter gets past both checks; this one has no shared handles to open.
        let ring = SharedRing::detached_on(64, 1, own);
        let expected = if timeline && device.features().contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_WIN32) {
            Fallback::ImportFailed
        } else {
            Fallback::MissingExtension
        };
        assert_eq!(crate::vulkan_ffi::import(&device, &queue, &ring).err(), Some(expected));
        // A device opened without the extension cannot open the textures.
        let Some((plain, plain_queue)) = vulkan(wgpu::Features::empty()) else { return };
        assert_eq!(crate::vulkan_ffi::import(&plain, &plain_queue, &ring).err(), Some(Fallback::MissingExtension));
    }

    /// The export image is one non-disjoint NV12 image, so its ownership barriers name the color
    /// aspect and cover both planes.
    #[cfg(windows)]
    #[test]
    fn the_export_ownership_barriers_name_the_color_aspect_of_the_whole_image() {
        use ash::vk;
        let [acquire, hand_back] = crate::vulkan_ffi::export_barriers(vk::Image::null(), 3);
        for barrier in [acquire, hand_back] {
            assert_eq!(barrier.subresource_range.aspect_mask, vk::ImageAspectFlags::COLOR);
            assert_eq!((barrier.subresource_range.level_count, barrier.subresource_range.layer_count), (1, 1));
        }
        assert_eq!((acquire.src_queue_family_index, acquire.dst_queue_family_index), (vk::QUEUE_FAMILY_EXTERNAL, 3));
        assert_eq!((acquire.old_layout, acquire.new_layout), (vk::ImageLayout::UNDEFINED, vk::ImageLayout::TRANSFER_DST_OPTIMAL));
        assert_eq!((hand_back.src_queue_family_index, hand_back.dst_queue_family_index), (3, vk::QUEUE_FAMILY_EXTERNAL));
        assert_eq!((hand_back.old_layout, hand_back.new_layout), (vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::GENERAL));
    }

    #[cfg(windows)]
    #[test]
    fn a_direct3d_12_device_is_not_opened_as_vulkan() {
        let _gpu = serial();
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = wgpu::Backends::DX12;
        let instance = wgpu::Instance::new(desc);
        let Ok(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())) else {
            eprintln!("no Direct3D 12 adapter: this test is skipped");
            return;
        };
        let Ok((device, queue)) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())) else { return };
        assert!(crate::vulkan_ffi::adapter(&device).is_none());
        let ring = SharedRing::detached(64, 1);
        assert_eq!(crate::vulkan_ffi::import(&device, &queue, &ring).err(), Some(Fallback::UnsupportedBackend));
    }
}
