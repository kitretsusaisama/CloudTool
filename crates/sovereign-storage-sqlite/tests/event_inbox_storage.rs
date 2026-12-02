use sovereign_core::domain::{InsertEventOutcome, NewJob, Timestamp};
use sovereign_core::ports::jobs::JobPort;
use sovereign_core::ports::StoragePort;
use sovereign_storage_sqlite::SqliteState;

#[tokio::test]
async fn event_inbox_insert_dedupe_and_attach_job() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let store = SqliteState::open(tmp.path()).await.unwrap();

    let source = "github";
    let external_id = "deliv_12345";
    let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let now = Timestamp::now();

    // 1. First insert -> New
    let r1 = store.insert_event(source, external_id, hash, now).await.unwrap();
    assert_eq!(r1, InsertEventOutcome::New);

    // 2. Second insert -> Duplicate
    let r2 = store.insert_event(source, external_id, hash, now).await.unwrap();
    match r2 {
        InsertEventOutcome::Duplicate { first_seen_at, payload_hash, job_id } => {
            assert_eq!(first_seen_at.as_secs(), now.as_secs());
            assert_eq!(payload_hash, hash);
            assert_eq!(job_id, None);
        }
        other => panic!("expected duplicate, got {:?}", other),
    }

    // 2b. A reused delivery ID with a different body is surfaced to the caller.
    let changed_hash = "1123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    match store.insert_event(source, external_id, changed_hash, now).await.unwrap() {
        InsertEventOutcome::Duplicate { payload_hash, .. } => assert_eq!(payload_hash, hash),
        other => panic!("expected duplicate with original payload hash, got {:?}", other),
    }

    // 3. Count in window
    let count = store.count_inbox_since(source, Timestamp::from(now.as_secs() - 10)).await.unwrap();
    assert_eq!(count, 1);

    // 4. Attach job (must exist first in job table due to foreign key)
    let new_job = NewJob::new("test.job", "test");
    let job = store.submit_job(new_job).await.unwrap();
    let job_id = job.id;
    let attached = store.attach_job(source, external_id, job_id).await.unwrap();
    assert!(attached);

    // 5. Attaching a second time fails (CAS on job_id IS NULL)
    let another_job = store.submit_job(NewJob::new("test.job2", "test")).await.unwrap();
    let attached_again = store.attach_job(source, external_id, another_job.id).await.unwrap();
    assert!(!attached_again);

    // 6. Verify duplicate now reports the attached job_id
    let r3 = store.insert_event(source, external_id, hash, now).await.unwrap();
    match r3 {
        InsertEventOutcome::Duplicate { job_id: Some(id), .. } => {
            assert_eq!(id, job_id);
        }
        other => panic!("expected duplicate with job_id, got {:?}", other),
    }

    // 7. Prune cutoff removes rows
    let pruned = store.prune_inbox_before(Timestamp::from(now.as_secs() + 10)).await.unwrap();
    assert_eq!(pruned, 1);
    let after_prune = store.count_inbox_since(source, Timestamp::from(0)).await.unwrap();
    assert_eq!(after_prune, 0);
}
