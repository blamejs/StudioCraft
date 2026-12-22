//! Chunking messages neither allocates nor frees memory once each chunk stream has sent its first
//! message. The counter counts only this test's thread, so the test harness's own allocations on
//! its main thread are not counted.

use std::alloc::System;
use std::io;

use alloc_count::{AllocCounter, AllocSnapshot};
use craft_rtmp::{ChunkWriter, MessageHeader, csid, msg_type};

#[global_allocator]
static GLOBAL: AllocCounter<System> = AllocCounter(System);

#[test]
fn chunking_allocates_nothing_in_steady_state() {
    let video = vec![0x41u8; 12_500];
    let audio = vec![0x21u8; 426];
    let mut w = ChunkWriter::new();
    w.set_chunk_size(4096).unwrap();
    let send = |t: u32, w: &mut ChunkWriter| {
        let v = MessageHeader { csid: csid::VIDEO, type_id: msg_type::VIDEO, stream_id: 1, timestamp: t };
        w.write_message(&mut io::sink(), &v, &[&[0x27, 1, 0, 0, 0], &video]).unwrap();
        let a = MessageHeader { csid: csid::AUDIO, type_id: msg_type::AUDIO, stream_id: 1, timestamp: t };
        w.write_message(&mut io::sink(), &a, &[&[0xAF, 1], &audio]).unwrap();
    };
    // The first message on each chunk stream records its state.
    send(0, &mut w);
    let snapshot = AllocSnapshot::now();
    for f in 1..600u32 {
        // Past the 24-bit limit too, where the extended timestamp is written.
        let t = if f == 300 { 0x0100_0000 } else { f * 16 + if f > 300 { 0x0100_0000 } else { 0 } };
        send(t, &mut w);
    }
    let stats = snapshot.elapsed();
    assert_eq!((stats.alloc_calls, stats.dealloc_calls, stats.realloc_calls), (0, 0, 0), "{stats:?}");
}
