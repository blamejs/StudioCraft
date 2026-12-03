//! Audio feed benchmark: the work an application capture's thread does for each packet, turning
//! 10 ms of 48 kHz stereo samples into pipeline blocks while the mixer takes them, and the work of
//! dropping or inserting a run of frames in a block for a device too fast or slow to follow.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::hint::black_box;
use std::sync::Arc;

use criterion::{Criterion, criterion_group, criterion_main};
use studiocraft_media::audio::{BLOCK_FRAMES, MAX_ADJUST_FRAMES, Reblocker, SAMPLE_RATE};
use studiocraft_media::clock::MasterClock;
use studiocraft_plugin::AudioOut;
use studiocraft_sources::AudioFeed;

fn feed(c: &mut Criterion) {
    let audio = Arc::new(AudioOut::default());
    let mut feed = AudioFeed::new(SAMPLE_RATE, 2, Arc::clone(&audio), MasterClock::new());
    let packet: Vec<f32> = (0..480 * 2).map(|i| (i % 200) as f32 / 400.0 - 0.25).collect();
    c.bench_function("AudioFeed push, 480-frame stereo packet", |b| {
        b.iter(|| {
            feed.push(black_box(&packet));
            while let Some(block) = audio.pop() {
                black_box(&block);
            }
        })
    });
}

/// One block's worth of samples through a reblocker, with and without a run of frames dropped or
/// inserted at the block's quietest point: a device feed's work for one mixer period.
fn adjust(c: &mut Criterion) {
    let block: Vec<f32> = (0..BLOCK_FRAMES * 2).map(|i| (i % 200) as f32 / 400.0 - 0.25).collect();
    let run = MAX_ADJUST_FRAMES as i32;
    for (name, frames) in [("no run", 0), ("a run dropped", -run), ("a run inserted", run)] {
        let mut r = Reblocker::new(SAMPLE_RATE, 2);
        c.bench_function(&format!("Reblocker push, 1024-frame block, {name}"), |b| {
            b.iter(|| {
                r.adjust(frames);
                r.push(black_box(&block), |out| {
                    black_box(out);
                });
            })
        });
    }
}

criterion_group!(benches, feed, adjust);
criterion_main!(benches);
