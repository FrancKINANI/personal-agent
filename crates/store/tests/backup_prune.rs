//! Backup generations expire by their date in the file name. Pruning is a
//! preview by default, never removes the newest generation, and ignores
//! anything that is not an exact `YYYY-MM-DD.padbak` regular file.

use std::path::{Path, PathBuf};

use pad_domain::KernelError;
use pad_store::backup::prune_backups;
use time::{Duration, OffsetDateTime};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pad-prune-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn generation(dir: &Path, days_ago: i64) -> PathBuf {
    let date = OffsetDateTime::now_utc().date() - Duration::days(days_ago);
    let path = dir.join(format!("{date}.padbak"));
    std::fs::write(&path, b"sealed").expect("write generation");
    path
}

fn names(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|path| {
            path.file_name()
                .expect("file name")
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

#[test]
fn a_preview_lists_expired_generations_and_deletes_nothing() {
    let dir = temp_dir("preview");
    let newest = generation(&dir, 0);
    let recent = generation(&dir, 10);
    let just_expired = generation(&dir, 31);
    let ancient = generation(&dir, 60);

    let outcome = prune_backups(&dir, 30, false).expect("preview");

    assert!(!outcome.applied);
    assert_eq!(
        names(&outcome.kept),
        names(&[recent.clone(), newest.clone()])
    );
    assert_eq!(
        names(&outcome.expired),
        names(&[ancient.clone(), just_expired.clone()])
    );
    for path in [&newest, &recent, &just_expired, &ancient] {
        assert!(
            path.exists(),
            "a preview removes nothing: {}",
            path.display()
        );
    }
}

#[test]
fn applying_removes_only_generations_older_than_the_window() {
    let dir = temp_dir("apply");
    let newest = generation(&dir, 0);
    let boundary = generation(&dir, 30);
    let expired = generation(&dir, 31);

    let outcome = prune_backups(&dir, 30, true).expect("prune");

    assert!(outcome.applied);
    assert!(newest.exists());
    assert!(boundary.exists(), "the window is inclusive");
    assert!(!expired.exists());
    assert_eq!(names(&outcome.expired), names(&[expired]));
}

#[test]
fn the_newest_generation_survives_even_when_it_is_older_than_the_window() {
    let dir = temp_dir("newest");
    let only = generation(&dir, 90);

    let outcome = prune_backups(&dir, 30, true).expect("prune");

    assert!(only.exists(), "never leave the owner without a generation");
    assert!(outcome.expired.is_empty());
    assert_eq!(names(&outcome.kept), names(&[only]));
}

#[test]
fn foreign_names_directories_and_symlinks_are_ignored() {
    let dir = temp_dir("foreign");
    generation(&dir, 0);
    let old = generation(&dir, 90);

    let notes = dir.join("notes.txt");
    std::fs::write(&notes, b"keep").expect("notes");
    let ledger = dir.join("ledger");
    std::fs::create_dir(&ledger).expect("ledger dir");
    let outside = dir.join("outside.padbak");
    std::fs::write(&outside, b"target").expect("target");
    let link = dir.join("2020-01-01.padbak");
    std::os::unix::fs::symlink(&outside, &link).expect("symlink");

    let outcome = prune_backups(&dir, 30, true).expect("prune");

    assert!(notes.exists());
    assert!(ledger.is_dir());
    assert!(outside.exists());
    assert!(
        link.symlink_metadata().is_ok(),
        "a symlink is never followed"
    );
    assert!(!old.exists(), "the dated generation expires normally");
    assert_eq!(names(&outcome.expired), names(&[old]));
}

#[test]
fn a_zero_window_or_a_file_is_refused() {
    let dir = temp_dir("refuse");
    generation(&dir, 31);

    match prune_backups(&dir, 0, false) {
        Err(KernelError::DependencyUnavailable(reason)) => {
            assert!(reason.contains("retention window"), "{reason}");
        }
        other => panic!("expected a window refusal, got {other:?}"),
    }

    let file = dir.join("not-a-directory");
    std::fs::write(&file, b"x").expect("file");
    match prune_backups(&file, 30, false) {
        Err(KernelError::DependencyUnavailable(reason)) => {
            assert!(reason.contains("directory"), "{reason}");
        }
        other => panic!("expected a directory refusal, got {other:?}"),
    }
}
