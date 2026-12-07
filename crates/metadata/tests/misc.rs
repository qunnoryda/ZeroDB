//! Rate limiter timing and Lucene escaping. No network.

use std::time::{Duration, Instant};

use metadata::RateLimiter;
use metadata::musicbrainz::{escape_lucene, phrase, recording_query};

#[test]
fn limiter_enforces_window() {
    // 2 per 100 ms: six acquisitions need at least two full windows.
    let rl = RateLimiter::new(2, Duration::from_millis(100));
    let start = Instant::now();
    for _ in 0..6 {
        rl.acquire();
    }
    let elapsed = start.elapsed();
    assert!(elapsed >= Duration::from_millis(200), "took {elapsed:?}");
    assert!(elapsed < Duration::from_secs(2), "took {elapsed:?}");
}

#[test]
fn limiter_under_capacity_does_not_wait() {
    let rl = RateLimiter::new(5, Duration::from_secs(10));
    let start = Instant::now();
    for _ in 0..5 {
        rl.acquire();
    }
    assert!(start.elapsed() < Duration::from_millis(500));
}

#[test]
fn limiter_is_shared_across_threads() {
    use std::sync::Arc;
    let rl = Arc::new(RateLimiter::new(1, Duration::from_millis(50)));
    let start = Instant::now();
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let rl = Arc::clone(&rl);
            std::thread::spawn(move || rl.acquire())
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    // Four acquisitions at 1 per 50 ms: at least three gaps.
    assert!(start.elapsed() >= Duration::from_millis(150));
}

#[test]
fn block_for_pauses_all_callers() {
    let rl = RateLimiter::new(100, Duration::from_secs(1));
    rl.block_for(Duration::from_millis(150));
    let start = Instant::now();
    rl.acquire();
    assert!(start.elapsed() >= Duration::from_millis(120));
}

#[test]
fn escape_all_specials() {
    assert_eq!(
        escape_lucene("AC/DC (live) [1]: a+b && c! ~2 *x? \"q\" \\ -y {z} ^w |v"),
        r#"AC\/DC \(live\) \[1\]\: a\+b \&\& c\! \~2 \*x\? \"q\" \\ \-y \{z\} \^w \|v"#
    );
}

#[test]
fn phrase_escapes_only_quote_and_backslash() {
    assert_eq!(phrase(r#"Say "hi" \ now"#), r#""Say \"hi\" \\ now""#);
    assert_eq!(phrase("Hey Jude"), "\"Hey Jude\"");
}

#[test]
fn recording_query_shape_and_injection_guard() {
    assert_eq!(
        recording_query("Hey Jude", "The Beatles", Some(431_000)),
        r#"recording:"Hey Jude" AND artist:"The Beatles" AND dur:[421000 TO 441000]"#
    );
    assert_eq!(
        recording_query("Hey Jude", "The Beatles", None),
        r#"recording:"Hey Jude" AND artist:"The Beatles""#
    );
    // A title trying to break out of the phrase stays inside it.
    assert_eq!(
        recording_query(r#"x" OR artist:*"#, "y", None),
        r#"recording:"x\" OR artist:*" AND artist:"y""#
    );
}
