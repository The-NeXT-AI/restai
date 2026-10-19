use super::*;
#[tokio::test]
async fn cancelled_os_io_keeps_shared_slot_and_does_not_write_after_lock_wait() {
    let path = std::env::temp_dir().join(format!("restai-fs-cancel-{}", std::process::id()));
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _cleanup = Cleanup(path.clone());
    std::fs::write(&path, "original").unwrap();
    let mut config = ScriptConfig::default();
    config.filesystem.write_files = vec![path.to_string_lossy().into_owned()];
    config.filesystem.max_concurrent = 1;
    let caps = Capabilities::open(&config, Path::new(".")).unwrap();
    let name = path.to_string_lossy().into_owned();
    let grant = caps.files[&name].clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _lock = grant.file.lock().unwrap();
        ready_tx.send(()).unwrap();
        let _ = release_rx.recv();
    });
    ready_rx.recv().unwrap();
    let cancel = CancellationToken::new();
    let fs = Filesystem {
        caps: caps.clone(),
        enabled: Arc::new(AtomicBool::new(true)),
        cancel: cancel.clone(),
        limit: 1024,
        operations: AtomicUsize::new(0),
        max_operations: 64,
    };
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(20),
            fs.call("write".into(), name.clone(), b"changed".to_vec())
        )
        .await
        .is_err()
    );
    cancel.cancel();
    assert_eq!(caps.slots.available_permits(), 0);
    let second = Filesystem {
        caps: caps.clone(),
        enabled: Arc::new(AtomicBool::new(true)),
        cancel: CancellationToken::new(),
        limit: 1024,
        operations: AtomicUsize::new(0),
        max_operations: 64,
    };
    assert!(
        second
            .call("write".into(), name, b"changed".to_vec())
            .await
            .is_err()
    );
    release_tx.send(()).unwrap();
    holder.join().unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while caps.slots.available_permits() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(std::fs::read_to_string(path).unwrap(), "original");
}
