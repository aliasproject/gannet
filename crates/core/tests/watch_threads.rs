//! A thousand loads in quick succession, each asking the folder watch for its folder, leave one
//! watch thread and no more threads than before. Its own test binary, so no other test's
//! threads come and go meanwhile.

use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use gannet_core::listing::{LoadEvent, LoadRequest, SortSpec, spawn_load_watching};
use gannet_core::watch::Watch;

fn threads() -> Vec<String> {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|t| std::fs::read_to_string(t.ok()?.path().join("comm")).ok())
        .map(|c| c.trim().to_string())
        .collect()
}

#[test]
fn a_thousand_loads_leave_one_watch_thread_and_no_more_threads() {
    assert!(
        std::env::var_os("GANNET_TEST_SANDBOX").is_some(),
        "run tests with scripts/test.sh"
    );
    let root = std::env::temp_dir().join(format!("gannet-watch-threads-{}", std::process::id()));
    let dirs: Vec<_> = (0..4).map(|i| root.join(format!("a/b{i}/c"))).collect();
    for d in &dirs {
        std::fs::create_dir_all(d).unwrap();
    }
    let before = threads().len();
    let w = Arc::new(Watch::threaded().unwrap());
    let (tx, rx) = mpsc::channel();
    for g in 1..=1000u64 {
        let dir = dirs[g as usize % dirs.len()].clone();
        let req = LoadRequest {
            dir,
            generation: g,
            sort: SortSpec::default(),
            show_hidden: false,
            filter: String::new(),
            first_row: 0,
            row_count: 64,
            slow_read: None,
            slow_stat: None,
            trash: None,
            recent: false,
            search: None,
            search_skips_trash: None,
            prior: None,
        };
        let tx = tx.clone();
        spawn_load_watching(req, Some(w.clone()), move |e| {
            if matches!(&e, LoadEvent::Failed { .. })
                || matches!(&e, LoadEvent::Ready(l) if l.settled)
            {
                let _ = tx.send(());
            }
        });
    }
    for _ in 0..1000 {
        rx.recv_timeout(Duration::from_secs(20)).unwrap();
    }
    // The loads' own threads end once they've said they're done.
    let end = Instant::now() + Duration::from_secs(5);
    while threads().len() > before + 1 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    let now = threads();
    assert_eq!(
        now.iter().filter(|t| *t == "gannet-watch").count(),
        1,
        "{now:?}"
    );
    assert_eq!(now.len(), before + 1, "{now:?}");
    // And it watches the newest load's folder.
    assert!(
        w.watched().first() == Some(&dirs[1000 % dirs.len()]),
        "{:?}",
        w.watched()
    );
    drop(w);
    let _ = std::fs::remove_dir_all(&root);
}
