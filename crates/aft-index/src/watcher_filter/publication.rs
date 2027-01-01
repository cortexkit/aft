use super::*;

pub(super) struct PendingCookie {
    path: PathBuf,
    reporting_breaks: Option<u64>,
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

    pub(super) fn publish_cookie(&mut self, raw_rx: &RawEventReceiver) -> Option<FilterTurn> {
        // A cookie covers only its predecessors. A later ordinary event may
        // still be queued or waiting for debounce; a pending loss can invalidate
        // even the prefix we already read.
        if self.pending_cookies.is_empty() || !self.backlog.is_empty() || raw_rx.has_untaken_loss()
        {
            return None;
        }
        let cookie = self.pending_cookies.pop_front()?;
        let counters = &self.config.counters;
        // A waiting comparison receives the break count, not a proof of
        // coverage. An unsolicited marker cannot carry that distinction.
        if counters.cookie_arrived(&cookie.path)
            || !cookie.can_publish
            || counters.reporting_breaks() != cookie.reporting_breaks
        {
            return Some(FilterTurn::Ready);
        }
        match self
            .dispatch_tx
            .try_send(WatcherDispatchEvent::CookieObserved(cookie.path))
        {
            Ok(()) => Some(FilterTurn::Ready),
            Err(TrySendError::Disconnected(_)) => Some(FilterTurn::Stopped),
            Err(TrySendError::Full(WatcherDispatchEvent::CookieObserved(path))) => {
                self.pending_cookies
                    .push_front(PendingCookie { path, ..cookie });
                None
            }
            Err(TrySendError::Full(_)) => unreachable!("only a cookie was sent"),
        }
    }
}
