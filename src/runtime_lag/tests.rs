use super::*;
use std::sync::{Arc, Mutex};

/// A worker held by a blocking call is a stall the clients see as a hand-off
/// that gets no answer: the watchdog must report its length.
#[test]
fn a_blocked_worker_is_reported_with_its_length() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let lags = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&lags);
    runtime.block_on(async move {
        let sink = Arc::clone(&seen);
        let watcher = tokio::spawn(watch(
            Duration::from_millis(10),
            Duration::from_millis(100),
            move |lag| sink.lock().unwrap().push(lag),
        ));
        tokio::time::sleep(Duration::from_millis(50)).await;
        // The only worker blocks: nothing else on this runtime can run.
        tokio::spawn(async { std::thread::sleep(Duration::from_millis(400)) })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        watcher.abort();
    });
    let lags = lags.lock().unwrap();
    assert_eq!(lags.len(), 1, "one stall, one report: {lags:?}");
    assert!(
        lags[0] >= Duration::from_millis(300) && lags[0] < Duration::from_secs(2),
        "{:?}",
        lags[0]
    );
}

/// An idle runtime says nothing.
#[test]
fn a_prompt_runtime_is_not_reported() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let reports = Arc::new(Mutex::new(0usize));
    let seen = Arc::clone(&reports);
    runtime.block_on(async move {
        let sink = Arc::clone(&seen);
        let watcher = tokio::spawn(watch(
            Duration::from_millis(10),
            Duration::from_secs(5),
            move |_| *sink.lock().unwrap() += 1,
        ));
        tokio::time::sleep(Duration::from_millis(200)).await;
        watcher.abort();
    });
    assert_eq!(*reports.lock().unwrap(), 0);
}
