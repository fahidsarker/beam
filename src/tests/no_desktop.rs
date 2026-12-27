//! Devices without a clipboard: servers, and desktops where nobody is logged in.

use std::fs;

use tempfile::tempdir;
use tokio::time::sleep;

use super::transfers::{into_folder, to_clipboard, write};
use super::{QUIET, TestDevice, eventually};
use crate::cli::clipboard::{self, Action};
use crate::cli::{history, receive};
use crate::clipboard::Content;
use crate::control::{Ask, Checked};

const REASON: &str = "there is no clipboard: no desktop";

#[tokio::test]
async fn only_what_needs_the_clipboard_is_refused_with_the_reason() {
    let a = TestDevice::start_plain("a", &[]).await;
    let b = TestDevice::start_plain("b", &[]).await;
    a.pair_with(&b).await;
    b.clipboard.set_available(false);

    let error = clipboard::run(&b.home, Some(Action::On)).await;
    assert_eq!(error.unwrap_err().to_string(), REASON);
    assert!(!b.node().db.switches().unwrap().clipboard);
    let error = receive::start(&b.home, to_clipboard()).await.err();
    assert_eq!(error.unwrap().to_string(), REASON);
    let approve = |clipboard| receive::approve(&b.home, None, clipboard, vec!["a".into()]);
    assert_eq!(approve(true).await.unwrap_err().to_string(), REASON);
    assert!(b.node().db.approvals().unwrap().is_empty());

    // Files arrive as always.
    let temp = tempdir().unwrap();
    let inbox = temp.path().join("inbox");
    fs::create_dir(&inbox).unwrap();
    let report = write(temp.path(), "report.pdf", "x");
    let receiving = b.receive(into_folder(&inbox)).await;
    a.send_file("b", &report).await.unwrap();
    assert!(inbox.join("report.pdf").exists());
    receiving.abort();

    // The desktop can be gone after the approval.
    b.clipboard.set_available(true);
    approve(true).await.unwrap();
    a.send("b", Content::text("before")).await.unwrap();
    b.receives("before").await;
    b.clipboard.set_available(false);
    let error = a.send("b", Content::text("after")).await.unwrap_err();
    let error = error.to_string();
    assert!(
        error.contains("no clipboard right now: no desktop"),
        "{error}"
    );
}

#[tokio::test]
async fn choosing_from_the_history_changes_nothing_without_a_clipboard() {
    let a = TestDevice::start("a", &[]).await;
    for text in ["one", "two"] {
        a.clipboard.copy(text);
        eventually("noticing the copy", || {
            a.entries().first().and_then(|entry| entry.preview.clone()) == Some(text.into())
        })
        .await;
    }
    let ids = || {
        let entries = a.entries().into_iter();
        entries.map(|entry| entry.id).collect::<Vec<_>>()
    };
    let before = ids();
    a.clipboard.set_available(false);
    let error = history::pick(&a.home, &before[1]).await.unwrap_err();
    assert_eq!(error.to_string(), REASON);
    assert_eq!(ids(), before);
}

#[tokio::test]
async fn synced_items_wait_for_the_next_desktop_session() {
    let a = TestDevice::start("a", &[]).await;
    let b = TestDevice::start("b", &[]).await;
    a.pair_with(&b).await;
    b.clipboard.set_available(false);
    let checked = b.ask::<Checked>(&Ask::Check).await.clipboard.unwrap();
    assert_eq!(checked.problem.as_deref(), Some("no desktop"));
    a.clipboard.copy("while away");
    sleep(QUIET).await;
    assert!(b.clipboard.written().is_empty());
    b.clipboard.set_available(true);
    b.receives("while away").await;
}
