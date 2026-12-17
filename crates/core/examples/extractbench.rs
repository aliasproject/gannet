//! Times extracting one archive through the operations engine, as the window would, in its jail.
//! usage: extractbench ARCHIVE  (the folder it unpacks to must not exist; it's removed after)

use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

use gannet_core::ops::{Engine, Event, Request};
use gannet_core::trash::TrashConfig;

fn main() {
    let archive = PathBuf::from(std::env::args().nth(1).expect("archive"));
    let folder = archive.parent().expect("a folder").to_path_buf();
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    let mut trash = TrashConfig::new(&folder, 0);
    trash.mount_of = Arc::new(|_| None);
    let e = Engine::new(
        trash,
        Arc::new(move |ev| {
            let _ = tx.lock().unwrap().send(ev);
        }),
    );
    let t = Instant::now();
    e.start(Request::Extract {
        archives: vec![archive],
    });
    let created = loop {
        match rx.recv().unwrap() {
            Event::Finished(o) => {
                assert_eq!(o.errors, 0);
                break o.created;
            }
            Event::Error { message, .. } => panic!("{message}"),
            Event::Conflict(c) => panic!("unexpected conflict: {:?}", c.target),
            Event::Expands(q) => panic!("asked about {:?}", q.archive),
            Event::Progress(_) => {}
        }
    };
    println!("{:.1}", t.elapsed().as_secs_f64() * 1000.0);
    for c in created {
        std::fs::remove_dir_all(c).unwrap();
    }
}
