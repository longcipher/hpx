//! Fuzz the zero-I/O SSE wire parser with hostile server bytes.
//!
//! The decoder is fed data straight off the socket in attacker-chosen
//! fragments, so the same corpus exercises field/value splits at many offsets.
//! Two decoders run over each input: one with the default 512 KiB payload cap
//! (end-to-end framing) and one with a tiny cap (reaches the
//! `PayloadTooLargeError` recovery paths within a few bytes).
//!
//! Assertions, all enforced by libFuzzer:
//!
//! 1. **No panic.** Malformed UTF-8, NUL-containing ids, oversized fields and
//!    truncated lines must be tolerated or reported as `Err`, never unwind.
//! 2. **Progress.** A `next` call always consumes input or yields an event;
//!    a stuck state machine hangs the fuzzer until the timeout fires.
//! 3. **Bounded work.** Oversized inputs are skipped, so one iteration cannot
//!    turn into an allocation bomb.

#![no_main]

use std::num::NonZeroUsize;

use hpx::sse::SseDecoder;
use libfuzzer_sys::fuzz_target;

/// Upper bound on the fuzzed payload. The default decoder accepts up to
/// 512 KiB, so larger inputs only spend the campaign's time.
const MAX_INPUT: usize = 32 * 1024;

fuzz_target!(|data: &[u8]| {
    if data.is_empty() || data.len() > MAX_INPUT {
        return;
    }

    // A tiny cap makes the payload-limit branch reachable within a few
    // bytes instead of after half a megabyte of `data:` lines.
    let tiny_limit = NonZeroUsize::new(7).unwrap_or(NonZeroUsize::MIN);
    let mut decoders = [SseDecoder::new(), SseDecoder::with_limit(tiny_limit)];

    // Fragmentation points derived from the payload itself: mutating either
    // edge byte moves the split without any extra state.
    let len = data.len();
    let first = usize::from(data[0]) % len;
    let last = usize::from(data[len - 1]) % len;
    let (low, high) = if first <= last {
        (first, last)
    } else {
        (last, first)
    };

    for decoder in &mut decoders {
        for chunk in [&data[..low], &data[low..high], &data[high..]] {
            let mut rest = chunk;
            while !rest.is_empty() {
                if decoder.next(&mut rest).is_none() {
                    break;
                }
            }
        }

        // Reconnect mid-stream and replay the tail: covers the reset path
        // that carries the Last-Event-ID across connections.
        decoder.reconnect();
        let mut rest = &data[low..];
        while !rest.is_empty() {
            if decoder.next(&mut rest).is_none() {
                break;
            }
        }
    }
});
