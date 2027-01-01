use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::Work;
use crate::data_layer::meaning::Round;
use crate::data_layer::vectors::FillPriority;
use crate::shared_timer::Timer;

#[derive(Default)]
pub(super) struct CodeFill {
    changed: Arc<BTreeSet<Vec<u8>>>,
    paused: Option<Pause>,
}

struct Pause {
    revision: u64,
    deadline: Instant,
    until_ms: u64,
    checked_view: Option<String>,
    _timer: Option<Timer>,
}

impl CodeFill {
    pub(super) fn note_paths(&mut self, paths: &[Vec<u8>]) {
        Arc::make_mut(&mut self.changed).extend(paths.iter().cloned());
        if let Some(pause) = &mut self.paused {
            pause.checked_view = None;
        }
    }

    fn active_pause(&self, revision: Option<u64>) -> Option<&Pause> {
        self.paused
            .as_ref()
            .filter(|pause| Some(pause.revision) == revision && Instant::now() < pause.deadline)
    }
}

impl Work {
    fn wake_code_fill_at(self: &Arc<Self>, deadline: Instant) -> Option<Timer> {
        self.checkout_retry_timer(deadline, |work| work.start_fill())
    }

    pub(super) fn log_battery_pause(&self, work: &'static str, wait: Duration) {
        tracing::info!(path = %self.checkout.root().display(), work, retry_after_ms = wait.as_millis() as u64,
            "background meaning indexing paused on battery");
    }

    pub(super) fn battery_pause_until_ms(&self) -> Option<u64> {
        let revision = self.meaning.revision();
        self.battery_fill
            .lock()
            .active_pause(revision)
            .map(|pause| pause.until_ms)
    }

    pub(super) fn park_for_battery(&self) -> bool {
        let revision = self.meaning.revision();
        let fill = self.battery_fill.lock();
        let Some(checked) = fill
            .active_pause(revision)
            .and_then(|pause| pause.checked_view.as_ref())
        else {
            return false;
        };
        self.checkout
            .view()
            .is_some_and(|view| view.text_generation() == *checked)
    }

    pub(super) fn code_fill_round(self: &Arc<Self>) -> Round {
        let revision = self.meaning.revision();
        let (changed, paused) = {
            let fill = self.battery_fill.lock();
            (
                Arc::clone(&fill.changed),
                fill.active_pause(revision).is_some(),
            )
        };
        let view = self.checkout.view().map(|view| view.text_generation());
        let round = self.meaning.round(
            &self.checkout,
            Some(FillPriority {
                changed: &changed,
                battery_paused: paused,
            }),
        );
        let Some(revision) = revision.filter(|revision| self.meaning.revision() == Some(*revision))
        else {
            return round;
        };
        let mut fill = self.battery_fill.lock();
        let same_edits = Arc::ptr_eq(&fill.changed, &changed);
        match &round {
            Round::OnBattery(pause) => {
                let wait = pause.retry_delay(Duration::ZERO);
                let deadline = Instant::now() + wait;
                self.log_battery_pause("code", wait);
                fill.paused = Some(Pause {
                    revision,
                    deadline,
                    until_ms: pause.paused_until_ms,
                    checked_view: same_edits.then_some(view).flatten(),
                    _timer: self.wake_code_fill_at(deadline),
                });
            }
            Round::BatteryWaiting if same_edits => {
                if let Some(pause) = &mut fill.paused {
                    pause.checked_view = view;
                }
            }
            Round::Done => {
                fill.paused = None;
                if same_edits {
                    fill.changed = Arc::default();
                }
            }
            _ => {}
        }
        round
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data_layer::meaning_query::DataSemantic;
    use crate::data_layer::runtime::publication_fixture::PublicationFixture;
    use crate::data_layer::status::SemanticIndexStatus;
    use crate::synapse_embed::route_fixture::{Computer, Daemon, Reply};
    use serde_json::json;
    use std::sync::atomic::Ordering;
    use std::sync::Mutex;

    #[test]
    fn on_battery_cold_code_waits_but_an_edit_runs_before_the_scheduled_retry() {
        let fixture = PublicationFixture::new(Duration::from_secs(60), Duration::from_secs(60));
        let checkout = fixture.checkout_handle();
        let work = &checkout.work;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&calls);
        let daemon = Daemon::with_computer(Arc::new(Mutex::new(Computer {
            module_version: "0.1.0-alpha.13",
            replies: Some(Arc::new(move |request| {
                if request["method"] != "embed.batch" {
                    return None;
                }
                let mut seen = seen.lock().unwrap();
                seen.push(request["params"].clone());
                (seen.len() == 1).then(|| {
                    Reply::Error(json!({
                        "code":"on_battery", "message":"CPU on battery",
                        "detail":{"class":"transient", "details":{"retry_after_ms":900_000}}
                    }))
                })
            })),
            ..Computer::with_model()
        })));
        let mut config = daemon.config(0);
        config.route_project_root = Some(fixture.root().to_path_buf());
        checkout.configure_meaning(Some(&config));
        super::super::wait_until(|| {
            !work.filling.load(Ordering::Acquire) && calls.lock().unwrap().len() == 1
        });

        let status = DataSemantic::of_checkout(&checkout).unwrap().status();
        assert!(matches!(status, SemanticIndexStatus::Building { stage, .. }
            if stage == aft_base::semantic_status::BATTERY_PAUSE_STATE));
        assert!(calls.lock().unwrap()[0]["can_wait"] == true);
        assert!(work.fill_retry.lock().unwrap().at.is_none());
        assert!(crate::synapse_embed::lane_pause_for_root(fixture.root()).is_none());
        for _ in 0..3 {
            work.start_fill();
            assert!(!work.filling.load(Ordering::Acquire));
        }

        fixture.add("urgent", 1);
        work.start_fill();
        super::super::wait_until(|| {
            !work.filling.load(Ordering::Acquire) && calls.lock().unwrap().len() == 2
        });
        {
            let calls = calls.lock().unwrap();
            assert!(calls[1].get("can_wait").is_none());
            let items = calls[1]["items"].as_array().unwrap();
            assert!(items
                .iter()
                .all(|item| item["text"].as_str().unwrap().contains("urgent0")));
        }
        {
            let mut fill = work.battery_fill.lock();
            let pause = fill
                .paused
                .as_mut()
                .expect("only the urgent edit was filled");
            assert!(pause.deadline > Instant::now() + Duration::from_secs(890));
            assert!(Timer::registered_for_test(
                pause._timer.as_ref().unwrap().registration_for_test()
            ));
            // Move the deadline rather than waiting fifteen minutes. The real
            // one-shot timer and retry callback still resume the fill.
            pause.deadline = Instant::now();
            pause._timer = work.wake_code_fill_at(pause.deadline);
        }
        super::super::wait_until(|| !work.filling.load(Ordering::Acquire) && work.meaning.filled());
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        assert_eq!(
            calls[2], calls[0],
            "the timer retried the same cold batch once"
        );
        assert!(work.battery_pause_until_ms().is_none());
    }
}
