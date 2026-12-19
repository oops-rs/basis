//! Drive the service directly so that the exact polling order is known.
use std::sync::Mutex;

use basis_a2a::{
    HostError, HostedProgress, HostedStart, TaskHost,
    a2a::{SendMessageRequest, SendMessageResponse},
};
use futures::stream::BoxStream;
use tokio::sync::Notify;

use super::{
    A2aService, Arc, BoxFuture, HostedStanding, Principal, ServeConfig, error_code, identity, send,
};

#[derive(Default)]
struct Host {
    starts: Mutex<Vec<(String, Option<String>)>>,
    release: Notify,
}

impl TaskHost for Host {
    fn start(&self, request: HostedStart) -> BoxFuture<'_, Result<String, HostError>> {
        Box::pin(async move {
            self.starts
                .lock()
                .unwrap()
                .push((request.prompt.clone(), request.continues));
            match request.prompt.as_str() {
                "slow" => self.release.notified().await,
                "refuse" => return Err(HostError::Refused("test refusal".into())),
                _ => {}
            }
            Ok(request.prompt)
        })
    }

    fn standing(&self, _: &str) -> BoxFuture<'_, Result<HostedStanding, HostError>> {
        Box::pin(async { Ok(HostedStanding::Completed { parts: vec![] }) })
    }

    fn cancel(&self, _: &str) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async { Ok(()) })
    }

    fn settled(&self, _: &str) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async { Ok(()) })
    }

    fn progress(&self, _: &str) -> BoxStream<'static, HostedProgress> {
        Box::pin(futures::stream::empty())
    }
}

fn open(dir: &tempfile::TempDir, host: &Arc<Host>, quota: usize) -> A2aService {
    A2aService::open(
        ServeConfig::hosted(identity(), dir.path(), host.clone()).with_live_task_quota(quota),
    )
    .unwrap()
}

fn request(text: &str, context: Option<&str>) -> SendMessageRequest {
    serde_json::from_value(send(text, context, true)).unwrap()
}

#[tokio::test]
async fn concurrent_followups_continue_in_acceptance_order_even_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(Host::default());
    let service = open(&dir, &host, 2);
    let caller = Principal::new("alice").unwrap();
    let SendMessageResponse::Task(initial) = service
        .send_message(&caller, request("initial", None))
        .await
        .unwrap()
    else {
        panic!("task")
    };
    let context = Some(initial.context_id.as_str());
    let mut slow = Box::pin(service.send_message(&caller, request("slow", context)));
    assert!(futures::poll!(&mut slow).is_pending());
    let refreshed = caller.clone().with_attribute("request", "refreshed");
    let mut next = Box::pin(service.send_message(&refreshed, request("next", context)));
    assert!(futures::poll!(&mut next).is_pending());
    assert_eq!(host.starts.lock().unwrap().len(), 2);
    host.release.notify_one();
    slow.await.unwrap();
    next.await.unwrap();
    service.shutdown().await;
    drop(service);
    let reopened = open(&dir, &host, 2);
    reopened
        .send_message(&caller, request("last", context))
        .await
        .unwrap();
    reopened.shutdown().await;
    assert_eq!(
        *host.starts.lock().unwrap(),
        [
            ("initial".into(), None),
            ("slow".into(), Some("initial".into())),
            ("next".into(), Some("slow".into())),
            ("last".into(), Some("next".into())),
        ]
    );
}

#[tokio::test]
async fn independent_sends_do_not_wait_for_a_slow_start() {
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(Host::default());
    let service = open(&dir, &host, 2);
    let alice = Principal::new("alice").unwrap();
    let bob = Principal::new("bob").unwrap();
    let mut slow = Box::pin(service.send_message(&alice, request("slow", None)));
    assert!(futures::poll!(&mut slow).is_pending());
    for (caller, text) in [(&bob, "bob"), (&alice, "another context")] {
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            service.send_message(caller, request(text, None)),
        )
        .await
        .expect("no dependency on the blocked host")
        .unwrap();
    }
    host.release.notify_one();
    slow.await.unwrap();
    service.shutdown().await;
}

#[tokio::test]
async fn the_last_slot_is_reserved_until_published_or_abandoned() {
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(Host::default());
    let service = open(&dir, &host, 1);
    let caller = Principal::new("alice").unwrap();
    let mut slow = Box::pin(service.send_message(&caller, request("slow", None)));
    assert!(futures::poll!(&mut slow).is_pending());
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        service.send_message(&caller, request("over quota", None)),
    )
    .await
    .expect("the reservation already took the last place")
    .unwrap_err();
    assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION);
    assert_eq!(host.starts.lock().unwrap().len(), 1);
    drop(slow);
    assert!(
        service
            .send_message(&caller, request("refuse", None))
            .await
            .is_err()
    );
    service
        .send_message(&caller, request("after refusal", None))
        .await
        .unwrap();
    service.shutdown().await;
}
