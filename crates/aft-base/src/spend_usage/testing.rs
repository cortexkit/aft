use super::queue::{drive, request_body, Delivery, Queue, Route};
use std::cell::RefCell;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

thread_local! {
    static RECORDER: RefCell<Option<Arc<Queue>>> = const { RefCell::new(None) };
}

pub(super) fn current() -> Option<Arc<Queue>> {
    RECORDER.with(|slot| slot.borrow().clone())
}

pub struct Recorder(Arc<Queue>);

impl Recorder {
    pub fn pop_body(&self) -> Option<Vec<u8>> {
        self.0.pop().map(|event| request_body(&event))
    }

    pub fn start_stub<F, Fut>(
        &self,
        runtime: &tokio::runtime::Handle,
        push: F,
    ) -> tokio::task::JoinHandle<()>
    where
        F: FnMut(Vec<u8>) -> Fut + Send + 'static,
        Fut: Future<Output = bool> + Send,
    {
        struct Stub<F>(F);
        impl<F, Fut> Route for Stub<F>
        where
            F: FnMut(Vec<u8>) -> Fut + Send,
            Fut: Future<Output = bool> + Send,
        {
            async fn push(&mut self, body: Vec<u8>) -> Delivery {
                if (self.0)(body).await {
                    Delivery::Sent
                } else {
                    Delivery::Retry
                }
            }
        }
        runtime.spawn(drive(self.0.clone(), Stub(push), Duration::from_secs(60)))
    }
}

pub fn with_recorder<T>(work: impl FnOnce(&Recorder) -> T) -> T {
    struct Restore(Option<Arc<Queue>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            RECORDER.with(|slot| slot.replace(self.0.take()));
        }
    }
    let recorder = Recorder(Arc::new(Queue::new(16)));
    let _restore = Restore(RECORDER.with(|slot| slot.replace(Some(recorder.0.clone()))));
    work(&recorder)
}
