use super::*;

pub(super) struct PendingCookie {
    path: PathBuf,
    reporting_breaks: u64,
    can_publish: bool,
}

impl WatcherFilterThread {
    pub(super) fn hold_cookie(&mut self, path: PathBuf, can_publish: bool) {
        if self.pending_cookies.len() == RAW_INBOX_CAPACITY {
            // A comparison waiting for this marker will time out and check
            // the files itself rather than trust incomplete watcher coverage.
            self.config.counters.note_reporting_break();
            return;
        }
        self.pending_cookies.push_back(PendingCookie {
            path,
            reporting_breaks: self.config.counters.reporting_breaks(),
            can_publish: can_publish
                && !self
                    .backlog
                    .iter()
                    .any(|event| matches!(event, WatcherDispatchEvent::RescanRequired(_))),
        });
    }

    pub(super) fn publish_cookies(&mut self, raw_rx: &RawEventReceiver) -> bool {
        if self.pending_cookies.is_empty()
            || !self.raw_paths.is_empty()
            || !self.backlog.is_empty()
            || !raw_rx.is_caught_up()
        {
            return true;
        }
        while let Some(cookie) = self.pending_cookies.pop_front() {
            let counters = &self.config.counters;
            // A waiting comparison receives the break count, not a proof of
            // coverage. An unsolicited marker cannot carry that distinction.
            if counters.cookie_arrived(&cookie.path)
                || !cookie.can_publish
                || counters.reporting_breaks() != cookie.reporting_breaks
            {
                continue;
            }
            match self
                .dispatch_tx
                .try_send(WatcherDispatchEvent::CookieObserved(cookie.path))
            {
                Ok(()) => {}
                Err(TrySendError::Disconnected(_)) => return false,
                Err(TrySendError::Full(WatcherDispatchEvent::CookieObserved(path))) => {
                    self.pending_cookies
                        .push_front(PendingCookie { path, ..cookie });
                    break;
                }
                Err(TrySendError::Full(_)) => unreachable!("only a cookie was sent"),
            }
        }
        true
    }
}
