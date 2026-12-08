//! Repair and publication boundaries across real process exits.
use crate::test_support::{catalog, entity, ids, order, order_entity, read, upsert};
use crate::{PublicationState, ReplicaReader, ReplicaWriter, SnapshotBuilder, SyncState};
use market_hub_protocol::wire as w;
use std::{path::Path, sync::Arc};

fn assert_staging_removed(directory: &Path) {
    assert!(std::fs::read_dir(directory).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("building-")
    }));
}

fn build(writer: &mut ReplicaWriter, name: &str) -> SnapshotBuilder {
    let mut builder = writer.begin_snapshot().unwrap();
    builder.append(&fixture(name)).unwrap();
    builder
}

fn fixture(name: &str) -> Vec<w::Change> {
    let mut rows = catalog();
    for row in &mut rows {
        if let Some(w::change::Change::Upsert(w::Entity {
            entity: Some(w::entity::Entity::ItemType(item)),
        })) = &mut row.change
        {
            item.name = name.into();
        }
    }
    rows.extend([
        upsert(entity(w::entity::Entity::Order(order(
            &format!("{name}-ask"),
            "1",
            None,
        )))),
        upsert(entity(w::entity::Entity::Order(order(
            &format!("{name}-sale"),
            "2",
            Some(10),
        )))),
    ]);
    rows
}

fn install(writer: &mut ReplicaWriter, name: &str) {
    let snapshot = build(writer, name)
        .finish(&format!("{name}-cursor"))
        .unwrap();
    writer.install_snapshot(snapshot).unwrap();
}

fn verify(reader: &ReplicaReader, name: &str, cursor: &str, price: &str) {
    let view = reader.view().unwrap();
    let checkpoint = view.execution_snapshot().unwrap().checkpoint().unwrap();
    assert_eq!(view.cursor, cursor);
    assert_eq!(checkpoint.cursor, cursor);
    assert_eq!(checkpoint.updated_at, view.updated_at);
    assert!(checkpoint.updated_at.is_some());
    let asks = reader.read(read(1, false)).unwrap();
    assert_eq!(ids(&asks.page), [format!("{name}-ask")]);
    assert_eq!(order_entity(&asks.page.entities[0]).unwrap().price, price);
    assert_eq!(
        ids(&reader.read(read(0, true)).unwrap().page),
        [format!("{name}-sale")]
    );
    let Some(w::entity::Entity::ItemType(item)) =
        view.state.get(crate::types::EntityKind::ItemType, "gift")
    else {
        panic!("missing catalog")
    };
    assert_eq!(item.name, name);
}

#[test]
fn failed_publication_keeps_pinned_readers_on_their_original_checkpoint() {
    let directory = tempfile::tempdir().unwrap();
    let mut writer = ReplicaWriter::open(directory.path(), "repair-test").unwrap();
    install(&mut writer, "old");
    let reader = writer.reader();
    let pinned = reader.snapshot().unwrap();
    let snapshot = build(&mut writer, "new").finish("new-cursor").unwrap();
    writer.fail_publish_once = true;
    assert!(writer.install_snapshot(snapshot).is_err());
    let PublicationState::Prepared { view: pending, .. } = &writer.publication else {
        panic!("committed repair must be prepared for publication");
    };
    let pending = pending.clone();
    assert_eq!(writer.cursor().unwrap(), "new-cursor");
    verify(&reader, "old", "old-cursor", "1");
    assert!(ReplicaWriter::open(directory.path(), "repair-test").is_err());
    assert_staging_removed(directory.path());

    writer.mark(SyncState::Stale);
    assert_eq!(writer.resume_cursor().unwrap(), "new-cursor");
    assert!(Arc::ptr_eq(&pending, &reader.view().unwrap()));
    assert_eq!(reader.status().state, SyncState::Stale);
    verify(&reader, "new", "new-cursor", "1");
    verify(&pinned, "old", "old-cursor", "1");
    writer
        .apply(w::Batch {
            cursor: "live-cursor".into(),
            changes: vec![upsert(entity(w::entity::Entity::Order(order(
                "new-ask", "7", None,
            ))))],
        })
        .unwrap();
    verify(&pinned, "old", "old-cursor", "1");
    drop((pinned, pending, reader, writer));
    let restored = ReplicaWriter::open(directory.path(), "repair-test").unwrap();
    verify(&restored.reader(), "new", "live-cursor", "7");
}

#[test]
fn directory_writer_lock_survives_repairs_and_needs_no_stale_cleanup() {
    let directory = tempfile::tempdir().unwrap();
    let mut writer = ReplicaWriter::open(directory.path(), "writer-lock").unwrap();
    let contender = std::fs::File::options()
        .read(true)
        .write(true)
        .open(directory.path().join("replica.lock"))
        .unwrap();
    for index in 0..4 {
        install(&mut writer, &format!("generation-{index}"));
        assert!(
            contender.try_lock().is_err(),
            "directory admission must stay locked across repair"
        );
    }
    let building = directory
        .path()
        .join(format!("building-stage-{}.redb", uuid::Uuid::new_v4()));
    std::fs::write(&building, b"unpublished sentinel").unwrap();
    assert!(ReplicaWriter::open(directory.path(), "writer-lock").is_err());
    assert_eq!(std::fs::read(&building).unwrap(), b"unpublished sentinel");
    drop(writer);
    assert!(
        contender.try_lock().is_ok(),
        "dropping the writer releases the OS lock"
    );
    contender.unlock().unwrap();
    assert!(directory.path().join("replica.lock").exists());
    let restored = ReplicaWriter::open(directory.path(), "writer-lock").unwrap();
    verify(
        &restored.reader(),
        "generation-3",
        "generation-3-cursor",
        "1",
    );
    assert!(!building.exists());
}

#[test]
fn concurrent_readers_observe_matching_catalog_orders_history_and_checkpoint() {
    let directory = tempfile::tempdir().unwrap();
    let mut writer = ReplicaWriter::open(directory.path(), "concurrent-replacement").unwrap();
    install(&mut writer, "generation-0");
    let reader = writer.reader();
    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    let (started, running) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let mut started = Some(started);
        let mut reads = 0;
        while matches!(
            stopped.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ) {
            let pinned = reader.snapshot().unwrap();
            let cursor = pinned.cursor().unwrap();
            let name = cursor.strip_suffix("-cursor").unwrap();
            verify(&pinned, name, &cursor, "1");
            reads += 1;
            if let Some(started) = started.take() {
                started.send(()).unwrap();
            }
        }
        reads
    });
    running.recv().unwrap();
    for index in 1..9 {
        install(&mut writer, &format!("generation-{index}"));
    }
    drop(stop);
    assert!(worker.join().unwrap() > 0);
    verify(&writer.reader(), "generation-8", "generation-8-cursor", "1");
}

fn crash_replica_at(phase: &str, directory: &Path) {
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "snapshot_recovery_tests::crash_child",
            "--test-threads=1",
        ])
        .env("MARKET_REPLICA_CRASH_PHASE", phase)
        .env("MARKET_REPLICA_CRASH_DIRECTORY", directory)
        .output()
        .unwrap();
    assert_eq!(
        child.status.code(),
        Some(86),
        "{phase}: stdout={} stderr={}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
}

#[test]
fn process_crashes_recover_a_complete_old_or_new_replica_at_every_boundary() {
    for phase in [
        "building",
        "finalized",
        "private-batch",
        "publication",
        "published",
        "live",
    ] {
        let directory = tempfile::tempdir().unwrap();
        crash_replica_at(phase, directory.path());
        let writer = ReplicaWriter::open(directory.path(), "crash-test").unwrap();
        assert_eq!(writer.reader().status().state, SyncState::Stale);
        let expected = if matches!(phase, "building" | "finalized" | "private-batch") {
            "old"
        } else {
            "new"
        };
        let cursor = writer.reader().cursor().unwrap();
        if phase == "live" {
            assert!(matches!(cursor.as_str(), "new-cursor" | "live-cursor"));
        } else {
            assert_eq!(cursor, format!("{expected}-cursor"));
        }
        verify(
            &writer.reader(),
            expected,
            &cursor,
            if cursor == "live-cursor" { "7" } else { "1" },
        );
        assert_staging_removed(directory.path());
    }
}

#[cfg(unix)]
#[test]
fn initial_promotion_crashes_reopen_either_empty_or_fully_indexed() {
    for phase in ["initial-before-rename", "initial-after-rename"] {
        let directory = tempfile::tempdir().unwrap();
        crash_replica_at(phase, directory.path());
        let mut writer = ReplicaWriter::open(directory.path(), "crash-test").unwrap();
        if phase == "initial-before-rename" {
            assert!(writer.can_install_initial().unwrap());
            assert_eq!(writer.cursor().unwrap(), "");
            assert!(writer.reader().view().is_err());
        } else {
            assert!(!writer.can_install_initial().unwrap());
            verify(&writer.reader(), "new", "new-cursor", "1");
            for sort in [
                crate::Sort::PriceAsc,
                crate::Sort::TimeDesc,
                crate::Sort::NumberAsc,
            ] {
                let sales = writer
                    .reader()
                    .read_with_options(
                        read(1, true),
                        crate::ReadOptions {
                            sort: Some(sort),
                            ..Default::default()
                        },
                    )
                    .unwrap();
                assert_eq!(ids(&sales.page), ["new-sale"]);
            }
            writer
                .apply(w::Batch {
                    cursor: "next".into(),
                    changes: vec![upsert(entity(w::entity::Entity::Order(order(
                        "after-restart",
                        "3",
                        Some(11),
                    ))))],
                })
                .unwrap();
            writer.finish_persistence().unwrap();
            assert_eq!(writer.cursor().unwrap(), "next");
        }
        assert_staging_removed(directory.path());
    }
}

#[test]
fn database_repair_logs_progress_and_reopens_the_committed_replica() {
    let directory = tempfile::tempdir().unwrap();
    crash_replica_at("unclean-close", directory.path());
    let open_with_logs = || {
        let output = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(output.reopen().unwrap())
            .finish();
        let writer = tracing::subscriber::with_default(subscriber, || {
            ReplicaWriter::open(directory.path(), "crash-test").unwrap()
        });
        (writer, std::fs::read_to_string(output.path()).unwrap())
    };

    let (writer, logs) = open_with_logs();
    let progress: Vec<_> = logs
        .lines()
        .filter(|line| line.contains("replica database repair progress"))
        .collect();
    assert!(progress.len() >= 2, "{logs}");
    assert!(progress[0].contains("progress_percent=0"), "{logs}");
    assert!(
        progress.last().unwrap().contains("progress_percent=90"),
        "{logs}"
    );
    assert!(
        progress.iter().all(|line| line.contains("elapsed_ms=")),
        "{logs}"
    );
    verify(&writer.reader(), "old", "old-cursor", "1");
    drop(writer);

    let (writer, logs) = open_with_logs();
    assert!(logs.contains("replica storage validated"), "{logs}");
    assert!(!logs.contains("replica database repair progress"), "{logs}");
    verify(&writer.reader(), "old", "old-cursor", "1");
}

#[test]
#[ignore = "subprocess helper; called by the crash-recovery test"]
fn crash_child() {
    let Ok(phase) = std::env::var("MARKET_REPLICA_CRASH_PHASE") else {
        return;
    };
    let directory = std::env::var_os("MARKET_REPLICA_CRASH_DIRECTORY").unwrap();
    let mut writer = ReplicaWriter::open(Path::new(&directory), "crash-test").unwrap();
    if phase.starts_with("initial-") {
        let mut builder = writer.begin_snapshot().unwrap();
        builder.append_for_sync(&fixture("new")).unwrap();
        let snapshot = builder.prepare().unwrap();
        let check = || {
            let renamed = !snapshot.file_path().exists();
            let ready = snapshot.store.cursor()? == "new-cursor";
            if ready
                && match phase.as_str() {
                    "initial-before-rename" => !renamed,
                    "initial-after-rename" => renamed,
                    _ => false,
                }
            {
                std::process::exit(86);
            }
            Ok(())
        };
        writer
            .install_initial_snapshot(&snapshot, "new-cursor", None, &check)
            .unwrap();
        panic!("expected to exit at initial promotion");
    }
    install(&mut writer, "old");
    if phase == "unclean-close" {
        // Finish a normal redb commit, then skip the clean database close.
        writer.store.use_full_repair_for_test();
        writer.store.apply(&[], Some("old-cursor")).unwrap();
        std::process::exit(86);
    }
    let builder = build(&mut writer, "new");
    if phase == "building" {
        std::process::exit(86);
    }
    let snapshot = builder.finish("new-cursor").unwrap();
    if phase == "finalized" {
        std::process::exit(86);
    }
    if phase == "private-batch" {
        use market_hub_protocol::sync_blocks::BlockId;
        let mut snapshot = snapshot;
        let store = writer.store.clone();
        let replace = store
            .snapshot()
            .unwrap()
            .blocks(|| Ok(()))
            .unwrap()
            .into_iter()
            .map(|block| BlockId::try_from(block.id.as_ref().unwrap()).unwrap())
            .collect();
        writer
            .repair_snapshot(&mut snapshot, &replace, "new-cursor", &|| {
                let state = store.state()?;
                if matches!(state.get(crate::types::EntityKind::ItemType, "gift"),
                    Some(w::entity::Entity::ItemType(item)) if item.name == "new")
                {
                    assert_eq!(store.cursor()?, "old-cursor");
                    std::process::exit(86);
                }
                Ok(())
            })
            .unwrap();
        panic!("expected to exit after a private repair batch");
    }
    writer.fail_publish_once = phase == "publication";
    let result = writer.install_snapshot(snapshot);
    assert_eq!(result.is_err(), phase == "publication");
    if phase == "live" {
        writer
            .apply(w::Batch {
                cursor: "live-cursor".into(),
                changes: vec![upsert(entity(w::entity::Entity::Order(order(
                    "new-ask", "7", None,
                ))))],
            })
            .unwrap();
    }
    // Exit deliberately skips all Rust destructors, including redb shutdown.
    // This models a process crash, not a loss of power to the filesystem.
    std::process::exit(86);
}
