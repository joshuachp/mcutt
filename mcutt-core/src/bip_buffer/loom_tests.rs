//! Models of the buffer checked by loom, run them with `task cargo-loom`.
//!
//! Loom runs each one with every order of the threads, and with every value that the atomics could return.
//! The number of orders grows very fast, so the buffers are small and each thread does only a few steps.

use std::vec::Vec;

use loom::thread;
use pretty_assertions::assert_eq;

use super::*;

type HeapProducer = Producer<Arc<HeapBuffer>>;
type HeapConsumer = Consumer<Arc<HeapBuffer>>;

/// Returns the ends of a buffer with some bytes already released, and others still to read.
fn buffer(capacity: usize, released: usize, bytes: &[u8]) -> (HeapProducer, HeapConsumer) {
    let (mut producer, mut consumer) = HeapBuffer::with_capacity(capacity).into_split();

    if released > 0 {
        assert!(push(&mut producer, &[0].repeat(released)));
        consumer.release(released);
    }
    if !bytes.is_empty() {
        assert!(push(&mut producer, bytes));
    }

    (producer, consumer)
}

/// Adds a packet, returning whether there was space.
fn push(producer: &mut HeapProducer, bytes: &[u8]) -> bool {
    let Some(mut grant) = producer.allocate(bytes.len()) else {
        return false;
    };

    grant.write_bytes(bytes, "packet").unwrap();
    assert_eq!(grant.commit(), bytes.len());

    true
}

/// Reads and releases at most `max` bytes.
fn pop(consumer: &mut HeapConsumer, max: usize, received: &mut Vec<u8>) {
    let read = consumer.read();
    let len = max.min(read.len());
    received.extend_from_slice(&read[..len]);

    consumer.release(len);
}

/// Reads all the bytes left, when the producer has finished.
fn drain(consumer: &mut HeapConsumer, received: &mut Vec<u8>) {
    while !consumer.read().is_empty() {
        pop(consumer, usize::MAX, received);
    }
}

/// Sends the packets while the other thread reads `pops` times, at most `max` bytes each.
///
/// The bytes received must be the ones already in the buffer, and then the packets that had space.
fn check(
    (mut producer, mut consumer): (HeapProducer, HeapConsumer),
    initial: &[u8],
    packets: &'static [&'static [u8]],
    pops: usize,
    max: usize,
) {
    let sender = thread::spawn(move || {
        let mut sent = Vec::new();
        for packet in packets {
            if push(&mut producer, packet) {
                sent.extend_from_slice(packet);
            }
        }

        sent
    });

    let mut received = Vec::new();
    for _ in 0..pops {
        pop(&mut consumer, max, &mut received);
    }

    let mut expected = initial.to_vec();
    expected.extend(sender.join().unwrap());
    drain(&mut consumer, &mut received);

    assert_eq!(received, expected);
}

#[test]
fn commit_publishes_the_bytes() {
    loom::model(|| check(buffer(8, 0, b""), b"", &[b"ab", b"c"], 2, usize::MAX));
}

/// The packet fits only at the start, so the consumer needs the watermark to find it.
#[test]
fn wrap_while_releasing() {
    loom::model(|| check(buffer(4, 2, b"a"), b"a", &[b"b", b"c", b"d"], 2, usize::MAX));
}

/// The last bytes before the watermark are released while the producer goes back to the start.
#[test]
fn partial_release_while_wrapping() {
    loom::model(|| check(buffer(5, 2, b"ab"), b"ab", &[b"cd", b"e"], 3, 1));
}

/// There is space only for the bytes that the consumer has finished to read.
#[test]
fn reuse_released_space() {
    loom::model(|| check(buffer(4, 0, b"abcd"), b"abcd", &[b"e", b"f"], 2, 2));
}

/// The bytes at the start can't reach the ones still to read, or the buffer would look empty.
#[test]
fn one_byte_is_left_before_the_oldest() {
    loom::model(|| {
        let (mut producer, mut consumer) = buffer(4, 0, b"abcd");
        consumer.release(2);
        assert!(push(&mut producer, b"e"));

        check((producer, consumer), b"cde", &[b"f", b"g"], 2, 1);
    });
}

/// The watermark of the previous lap is the same as the position released, but it's not valid anymore.
#[test]
fn watermark_of_the_previous_lap() {
    loom::model(|| {
        let (mut producer, mut consumer) = buffer(4, 3, b"xy");
        assert_eq!(consumer.read(), b"xy");
        consumer.release(2);
        assert!(push(&mut producer, b"a"));

        check((producer, consumer), b"a", &[b"b", b"c"], 2, 1);
    });
}

#[test]
fn dropped_grant_is_not_visible() {
    loom::model(|| {
        let (mut producer, mut consumer) = buffer(4, 0, b"");

        let sender = thread::spawn(move || {
            let mut grant = producer.allocate(3).unwrap();
            grant.write_bytes(b"xyz", "packet").unwrap();
            drop(grant);

            assert!(push(&mut producer, b"ab"));
        });

        let mut received = Vec::new();
        pop(&mut consumer, usize::MAX, &mut received);
        assert!(received.is_empty() || received == b"ab");

        sender.join().unwrap();
        drain(&mut consumer, &mut received);
        assert_eq!(received, b"ab");
    });
}

/// Loom also checks that the buffer is freed, and only after both the threads have finished.
#[test]
fn ends_dropped_by_different_threads() {
    loom::model(|| {
        let (mut producer, consumer) = buffer(2, 0, b"");

        let sender = thread::spawn(move || {
            assert!(push(&mut producer, b"a"));
        });
        let receiver = thread::spawn(move || {
            let read = consumer.read();
            assert!(read.is_empty() || read == b"a");
        });

        sender.join().unwrap();
        receiver.join().unwrap();
    });
}
