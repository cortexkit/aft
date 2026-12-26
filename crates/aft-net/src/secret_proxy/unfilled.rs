//! What the agent and AFT's log are told about a saved key that wasn't filled in.
//!
//! The lines carry the key's name and the site, never a key, a value or an
//! approval detail. The name and the site are scrubbed like every other text of
//! the proxy, because either can spell a key that this command received.

use std::collections::{BTreeSet, HashMap};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use hyper::{Request, Response};
use secret_rules::scope::DEFAULT_PORT;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use super::diagnostics::{log_approval_refusal, scrubbed_refusal_body, Reason};
use super::{Body, State};
use crate::secret::consent::{CardNow, OpenCard};
use crate::secret::requests::ApprovalMetadata;
use crate::secret::NotFoundReason;

/// Most lines that one command's result shows.
pub(super) const SHOWN: usize = 10;
/// Most sites and keys that AFT remembers for one command.
const REMEMBERED: usize = 256;
/// Most keys that the line about one tunnel names.
const NAMED: usize = 5;
/// Longer names can't be resolved, so no request can have reached them.
const HOST_BYTES: usize = 255;
/// How long the result of an ended command waits to learn whether a notice will
/// come. Without that knowledge the line promises none.
pub(crate) const NOTICE_LIMIT: Duration = Duration::from_secs(2);

/// Why a key wasn't filled in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cause {
    /// No location could take a key where the name stands. The vault wasn't
    /// asked. A request that was sent only had the name inside a longer text.
    NoPlace,
    /// The vault answered `not_found`, with the reason if it gave one.
    NoKey(Option<NotFoundReason>),
    /// No key of the command may go to this port, or the vault says so of the
    /// one that the request names.
    Port(u16),
    /// The request was plain HTTP to this port, so AFT never asked.
    PlainHttp(u16),
    /// The person hadn't answered the card when the request ended.
    Open {
        /// The person's answer will come into the chat as a notice.
        notice: bool,
    },
    Declined,
    /// Nobody answered the card before its time was over.
    Expired,
    /// So many of the vault's questions wait for the person that it asks no more.
    TooManyOpen,
}

impl Cause {
    pub(super) fn reason(self) -> Reason {
        match self {
            Self::NoPlace => Reason::LocationMismatch,
            Self::NoKey(reason) => Reason::KeyNotFilled(reason),
            Self::Port(_) => Reason::PortNotAllowed,
            Self::PlainHttp(_) => Reason::HttpsOnly,
            Self::Open { .. } => Reason::ApprovalPendingAtDeadline,
            Self::Declined => Reason::ApprovalDeclined,
            Self::Expired => Reason::ApprovalExpired,
            Self::TooManyOpen => Reason::TooManyOpen,
        }
    }

    /// The vault's `not_found` for a request to `port`. On another port than 443
    /// the key's rule has to name the port, so that is what the person can add.
    pub(crate) fn not_found(reason: Option<NotFoundReason>, port: u16) -> Self {
        match reason {
            Some(NotFoundReason::OtherDestination) if port != DEFAULT_PORT => Self::Port(port),
            reason => Self::NoKey(reason),
        }
    }

    /// The cause that a card gives, if a line can say something about it.
    fn of_card(card: &OpenCard) -> Option<Self> {
        match card.now() {
            CardNow::Open { notice } => Some(Self::Open { notice }),
            CardNow::Declined => Some(Self::Declined),
            CardNow::Expired => Some(Self::Expired),
            CardNow::Gone => None,
        }
    }

    fn is_card(self) -> bool {
        matches!(self, Self::Open { .. } | Self::Declined | Self::Expired)
    }

    /// Whether one line speaks for both. The reason can change between two
    /// tries, for example when the person adds the key: the last one counts.
    fn same_line(self, other: Self) -> bool {
        let of_the_host =
            |cause: Self| cause.is_card() || matches!(cause, Self::NoKey(_) | Self::TooManyOpen);
        self == other || (of_the_host(self) && of_the_host(other))
    }
}

/// Why AFT stopped a request without asking for the key, and what helps.
const NO_PLACE: [&str; 2] = [
    "it isn't in a place where AFT fills keys in.",
    "The request wasn't sent. Put it alone after `Authorization: Bearer` or `token`, or make it the whole value of a header, a query parameter or a JSON string.",
];
/// Why a request that only talks about the key was sent without it.
const INSIDE_LONGER_TEXT: &str = "it stood inside longer text.";

/// Why a request or a tunnel to this port got no key.
pub(super) const PORT_NOT_ALLOWED: &str = "the key isn't allowed for this port.";
/// The same for a tunnel when several keys could have been meant.
const PORT_NOT_ALLOWED_KEYS: &str = "the keys aren't allowed for this port.";
/// Why a plain-HTTP request got no key. Adding its port to the key wouldn't help.
pub(super) const HTTPS_ONLY: &str = "AFT fills keys in only over HTTPS.";

const NOT_ANSWERED_YET: &str = "the person hasn't answered the card yet.";
const DECLINED: &str = "the person declined.";
const NOT_ANSWERED_IN_TIME: &str = "nobody answered the card in time.";
/// The vault's limit counts for each chat and in all, and its refusal doesn't
/// say which of the two was reached.
pub(super) const TOO_MANY_OPEN: &str =
    "too many questions about saved keys and logins are still open.";

/// Why the vault didn't give the key. A vault that says no reason can mean any
/// of them, so that sentence covers the name and the site.
pub(super) fn no_key_sentence(reason: Option<NotFoundReason>) -> &'static str {
    match reason {
        None => "the vault has no key with this name that you may use there.",
        Some(NotFoundReason::UnknownName) => "the vault has no key with this name for you.",
        Some(NotFoundReason::OtherDestination) => "the key isn't allowed for this site.",
        Some(NotFoundReason::NoFonso) => {
            "this command belongs to no Fonso, so nobody can be asked."
        }
        Some(NotFoundReason::ComputerRemoved) => crate::local_secret::refusal::COMPUTER_REMOVED,
    }
}

/// The agent's line about one key and one site.
pub(crate) fn line(label: &str, host: &str, cause: Cause, sent: bool) -> String {
    let (site, why) = match cause {
        Cause::NoPlace if sent => (host.to_owned(), INSIDE_LONGER_TEXT),
        Cause::NoPlace => (host.to_owned(), NO_PLACE[0]),
        Cause::NoKey(reason) => (host.to_owned(), no_key_sentence(reason)),
        Cause::Port(port) => (format!("{host}:{port}"), PORT_NOT_ALLOWED),
        Cause::PlainHttp(port) => (format!("{host}:{port}"), HTTPS_ONLY),
        Cause::Open { .. } => (host.to_owned(), NOT_ANSWERED_YET),
        Cause::Declined => (host.to_owned(), DECLINED),
        Cause::Expired => (host.to_owned(), NOT_ANSWERED_IN_TIME),
        Cause::TooManyOpen => (host.to_owned(), TOO_MANY_OPEN),
    };
    let ending = match (sent, cause) {
        (true, _) => "The request went out with the key's name as plain text.",
        (false, Cause::NoPlace) => NO_PLACE[1],
        (false, Cause::NoKey(None)) => {
            "The request wasn't sent. Ask the person to check the name and the sites the key is allowed for."
        }
        (false, Cause::NoKey(Some(NotFoundReason::UnknownName))) => {
            "The request wasn't sent. Ask the person to check the name."
        }
        (false, Cause::NoKey(Some(NotFoundReason::OtherDestination))) => {
            "The request wasn't sent. Ask the person to save the key for this site too, under another name."
        }
        (false, Cause::Port(_)) => {
            "The request wasn't sent. Ask the person to save the key for this port too, under another name."
        }
        (false, Cause::Open { notice: true }) => {
            "The request wasn't sent. You get a notice when they answer. If they allow it, run the command again."
        }
        (false, Cause::Open { notice: false }) => {
            "The request wasn't sent. Once they allow it, run the command again."
        }
        (
            false,
            Cause::NoKey(Some(NotFoundReason::NoFonso | NotFoundReason::ComputerRemoved))
            | Cause::PlainHttp(_)
            | Cause::Expired,
        ) => "The request wasn't sent.",
        (false, Cause::TooManyOpen) => {
            "The request wasn't sent. Ask the person to answer or decline them, then try again."
        }
        // The vault raises no new card in the first minute after a no.
        (false, Cause::Declined) => {
            "The request wasn't sent. They can be asked again a minute after their answer."
        }
    };
    format!("The saved key `{label}` wasn't filled in for {site}: {why} {ending}")
}

/// The line about a tunnel that AFT didn't open. AFT only passes its bytes on, so the
/// line can't say whether a request in it named a key.
fn tunnel_line(labels: &[String], host: &str, port: u16) -> String {
    let named: Vec<_> = labels
        .iter()
        .take(NAMED)
        .map(|label| format!("`{label}`"))
        .collect();
    let (keys, why, one) = match (named.as_slice(), labels.len() - named.len()) {
        ([key], _) => (format!("key {key}"), PORT_NOT_ALLOWED, "the key"),
        ([first @ .., last], 0) => (
            format!("keys {} and {last}", first.join(", ")),
            PORT_NOT_ALLOWED_KEYS,
            "one of the keys",
        ),
        (_, more) => (
            format!("keys {} and {more} more", named.join(", ")),
            PORT_NOT_ALLOWED_KEYS,
            "one of the keys",
        ),
    };
    format!("The saved {keys} can't be filled in for {host}:{port}: {why} AFT can't see this connection: if the request named {one}, it went out with the key's name as plain text.")
}

/// The log's line about the same event. The caller scrubs `label` and `host`;
/// quoting keeps them on one line. `sent` is `None` for a tunnel.
pub(crate) fn log_line(
    source: &str,
    label: &str,
    host: &str,
    cause: Cause,
    sent: Option<bool>,
) -> String {
    let verb = if sent == Some(false) {
        "refused"
    } else {
        "passed on"
    };
    let detail = match cause {
        Cause::NoKey(None) | Cause::Open { .. } | Cause::Declined | Cause::Expired => String::new(),
        Cause::NoKey(Some(reason)) => format!(" vault_reason={}", reason.code()),
        Cause::Port(port) | Cause::PlainHttp(port) => format!(" port={port}"),
        Cause::NoPlace | Cause::TooManyOpen => String::new(),
    };
    let sent = sent.map_or("unknown".to_owned(), |sent| sent.to_string());
    format!(
        "{source} {verb} reason={} label={label:?} host={host:?}{detail} sent={sent}",
        cause.reason().code()
    )
}

#[derive(Debug, PartialEq, Eq)]
enum Entry {
    Request {
        label: String,
        host: String,
        cause: Cause,
        /// A request with the name in its body went out.
        sent: bool,
        /// A request with the name in a header or the target was refused.
        refused: bool,
        /// The card that was still open when the request ended. It can be
        /// answered before the command ends, so the line asks it again.
        card: Option<OpenCard>,
    },
    Tunnel {
        host: String,
        port: u16,
    },
}

/// The keys that one command's requests named and didn't get.
#[derive(Default)]
pub(super) struct Unfilled {
    entries: Vec<Entry>,
    /// There were more sites or keys than AFT remembers.
    more: bool,
    /// Keys that were filled in for some site.
    filled: BTreeSet<String>,
    /// The same with their sites, so that the log names each pair once.
    filled_sites: BTreeSet<(String, String)>,
    /// The final lines, made while the command's keys could still be scrubbed.
    closed: Option<Vec<String>>,
}

impl Unfilled {
    /// Remember a request. Returns whether the log should name it: every event
    /// once, or each time if there is no room to remember it.
    fn request(
        &mut self,
        label: &str,
        host: &str,
        cause: Cause,
        was_sent: bool,
        card: Option<OpenCard>,
    ) -> bool {
        let known = self.entries.iter_mut().find_map(|entry| match entry {
            Entry::Request {
                label: l,
                host: h,
                cause: c,
                sent,
                refused,
                card,
            } if l == label && h == host && c.same_line(cause) => Some((c, sent, refused, card)),
            _ => None,
        });
        if let Some((known, sent, refused, known_card)) = known {
            if known.is_card() != cause.is_card() {
                // What happened to the earlier request says nothing about
                // the new cause.
                (*sent, *refused) = (false, false);
            }
            let seen = if was_sent { sent } else { refused };
            let new_cause = *known_card != card || *known != cause;
            (*known, *known_card) = (cause, card);
            return !std::mem::replace(seen, true) || new_cause;
        }
        self.add(Entry::Request {
            label: label.to_owned(),
            host: host.to_owned(),
            cause,
            sent: was_sent,
            refused: !was_sent,
            card,
        });
        true
    }

    fn tunnel(&mut self, host: &str, port: u16) -> bool {
        let entry = Entry::Tunnel {
            host: host.to_owned(),
            port,
        };
        if self.entries.contains(&entry) {
            return false;
        }
        self.add(entry);
        true
    }

    fn add(&mut self, entry: Entry) {
        if self.closed.is_some() {
            return;
        }
        if self.entries.len() < REMEMBERED {
            self.entries.push(entry);
        } else {
            self.more = true;
        }
    }

    /// A request got this key, so an earlier try without it no longer matters.
    /// Returns whether the log should name it, by the same rule as `request`.
    fn filled(&mut self, filled_label: &str, filled_host: &str) -> bool {
        self.filled.insert(filled_label.to_owned());
        self.entries.retain(|entry| {
            !matches!(entry, Entry::Request { label, host, .. }
                if label == filled_label && host == filled_host)
        });
        let site = (filled_label.to_owned(), filled_host.to_owned());
        if self.filled_sites.len() < REMEMBERED {
            self.filled_sites.insert(site)
        } else {
            !self.filled_sites.contains(&site)
        }
    }

    /// Whether a request that only talks about the key adds nothing: a line says
    /// so already, or this site got the key.
    fn mention_is_known(&self, label: &str, host: &str) -> bool {
        self.filled_sites
            .contains(&(label.to_owned(), host.to_owned()))
            || self.entries.iter().any(|entry| {
                matches!(entry, Entry::Request { label: known, cause: Cause::NoPlace, sent: true, .. }
                    if known == label)
            })
    }

    /// The vault released the key for a later try, so an earlier card no longer
    /// says why the site didn't get it.
    fn released(&mut self, released_label: &str, released_host: &str) {
        self.entries.retain(|entry| {
            !matches!(entry, Entry::Request { label, host, cause, .. }
                if label == released_label && host == released_host && cause.is_card())
        });
    }

    fn cards(&self) -> Vec<OpenCard> {
        if self.closed.is_some() {
            return Vec::new();
        }
        self.entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Request { card, .. } => card.clone(),
                Entry::Tunnel { .. } => None,
            })
            .collect()
    }

    #[cfg(all(test, unix))]
    pub(super) fn remembered(&self) -> usize {
        self.entries.len()
    }

    fn missing<'a>(&'a self, labels: &'a [String]) -> impl Iterator<Item = &'a String> {
        labels
            .iter()
            .filter(|label| !self.filled.contains(label.as_str()))
    }

    fn lines(&self, labels: &[String], scrub: impl Fn(&str) -> String) -> Vec<String> {
        if let Some(lines) = &self.closed {
            return lines.clone();
        }
        let missing: Vec<_> = self.missing(labels).map(|label| scrub(label)).collect();
        let all: Vec<_> = self
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Request {
                    card: Some(card), ..
                } => Some((entry, Some(Cause::of_card(card)?))),
                Entry::Request { cause, .. } => Some((entry, Some(*cause))),
                Entry::Tunnel { .. } => (!missing.is_empty()).then_some((entry, None)),
            })
            .collect();
        let mut lines: Vec<_> = all
            .iter()
            .take(SHOWN)
            .map(|(entry, now)| match entry {
                // One key and site get one line. If one request was sent and
                // another refused, tell about the refused one: it needed the
                // key, and its line says what to do.
                Entry::Request {
                    label,
                    host,
                    cause,
                    refused,
                    ..
                } => {
                    let cause = now.unwrap_or(*cause);
                    line(&scrub(label), &scrub(host), cause, !refused)
                }
                Entry::Tunnel { host, port } => tunnel_line(&missing, &scrub(host), *port),
            })
            .collect();
        let rest = all.len() - lines.len();
        if self.more {
            lines.push(format!(
                "AFT left out at least {} more lines like these.",
                rest.max(1)
            ));
        } else if rest > 0 {
            lines.push(format!("AFT left out {rest} more lines like these."));
        }
        lines
    }
}

impl State {
    /// Text from the request, safe for the log and the agent.
    pub(super) fn safe_text(&self, value: &str) -> String {
        self.scrub(value.as_bytes())
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .unwrap_or_else(|| "[redacted]".into())
    }

    fn log_unfilled(&self, label: &str, host: &str, cause: Cause, sent: Option<bool>) {
        let line = log_line(
            "secret proxy",
            &self.safe_text(label),
            &self.safe_text(host),
            cause,
            sent,
        );
        #[cfg(any(test, feature = "test-support"))]
        self.test_refusals.lock().push(line.clone());
        aft_base::slog_warn!("{line}");
    }

    /// A request named this key and didn't get it. `sent` says whether the
    /// request reached the site.
    pub(super) fn key_unfilled(&self, label: &str, host: &str, cause: Cause, sent: bool) {
        if self.unfilled.lock().request(label, host, cause, sent, None) {
            self.log_unfilled(label, host, cause, Some(sent));
        }
    }

    /// A request was refused and logged because of its card. Remember it if
    /// that is the person's answer or the lack of one.
    pub(super) fn approval_refused(&self, label: &str, host: &str, reason: Reason) {
        let cause = match reason {
            Reason::ApprovalDeclined => Cause::Declined,
            Reason::ApprovalExpired => Cause::Expired,
            _ => return,
        };
        self.unfilled
            .lock()
            .request(label, host, cause, false, None);
    }

    /// A request ended while its key still waited for a person.
    fn left_open(&self, label: &str, host: &str, approval: &ApprovalMetadata, log: bool) {
        // The vault reports the answer to its own card, but not in every case,
        // so the line for such a card promises no notice.
        let card = if approval.filed_by_vault {
            None
        } else {
            let id = approval.request_id.as_deref().unwrap_or_default();
            match OpenCard::find(&self.config.authorization_scope, id) {
                Some(card) => Some(card),
                None => return,
            }
        };
        let (cause, outcome) = match card.as_ref().map(Cause::of_card) {
            Some(None) => return,
            Some(Some(cause @ Cause::Declined)) => (cause, "declined"),
            Some(Some(cause @ Cause::Expired)) => (cause, "expired"),
            _ => (Cause::Open { notice: false }, "pending_at_deadline"),
        };
        let new = self
            .unfilled
            .lock()
            .request(label, host, cause, false, card);
        if new && log {
            log_approval_refusal(
                self,
                cause.reason(),
                label,
                host,
                Some(approval),
                Some(outcome),
                None,
            );
        }
    }

    pub(super) fn key_filled(&self, label: &str, host: &str) {
        if !self.unfilled.lock().filled(label, host) {
            return;
        }
        let line = format!(
            "secret proxy filled in label={:?} host={:?}",
            self.safe_text(label),
            self.safe_text(host)
        );
        #[cfg(any(test, feature = "test-support"))]
        self.test_fills.lock().push(line.clone());
        aft_base::slog_info!("{line}");
    }

    pub(super) fn key_released(&self, label: &str, host: &str) {
        self.unfilled.lock().released(label, host);
    }

    /// The command sent bytes through a tunnel that AFT can't look into.
    pub(super) fn tunnel_used(&self, host: &str, port: u16) {
        let label = {
            let mut unfilled = self.unfilled.lock();
            let missing: Vec<_> = unfilled
                .missing(&self.config.scanned_labels)
                .take(NAMED)
                .cloned()
                .collect();
            if missing.is_empty() || !unfilled.tunnel(host, port) {
                return;
            }
            missing.join(",")
        };
        self.log_unfilled(&label, host, Cause::Port(port), None);
    }

    /// A request with the key's name inside a longer text reached the site.
    pub(super) fn key_mentioned(&self, label: &str, host: &str) {
        if !self.unfilled.lock().mention_is_known(label, host) {
            self.key_unfilled(label, host, Cause::NoPlace, true);
        }
    }

    pub(super) fn unfilled_lines(&self) -> Vec<String> {
        self.unfilled
            .lock()
            .lines(&self.config.scanned_labels, |text| self.safe_text(text))
    }

    /// Drop the command's keys. The lines outlive them, so they are finished
    /// first, while a name that spells a key can still be recognized.
    pub(super) fn forget_keys(&self) {
        let cards = self.unfilled.lock().cards();
        let end = Instant::now() + NOTICE_LIMIT;
        for card in cards {
            card.wait_until_told(end.saturating_duration_since(Instant::now()));
        }
        let lines = self.unfilled_lines();
        self.unfilled.lock().closed = Some(lines);
        self.patterns.lock().clear();
    }
}

/// The keys of one request that have no answer yet.
///
/// If the command hangs up or is ended while a person is asked, the request is
/// dropped where it waits. No refusal is made then, so this is the only place
/// that can tell the agent and the log.
pub(super) struct Unsettled<'a> {
    state: &'a State,
    host: &'a str,
    pub(super) labels: Vec<String>,
    /// The cards that the keys wait for.
    pub(super) approvals: std::sync::Mutex<HashMap<String, ApprovalMetadata>>,
    /// The key that the request's refusal names. That refusal is logged too.
    pub(super) refused: Option<String>,
}

impl<'a> Unsettled<'a> {
    pub(super) fn new(state: &'a State, host: &'a str, labels: Vec<String>) -> Self {
        Self {
            state,
            host,
            labels,
            approvals: Default::default(),
            refused: None,
        }
    }
}

impl Drop for Unsettled<'_> {
    fn drop(&mut self) {
        let approvals = self
            .approvals
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for label in &self.labels {
            if let Some(approval) = approvals.get(label) {
                let log = self.refused.as_ref() != Some(label);
                self.state.left_open(label, self.host, approval, log);
            }
        }
    }
}

/// A plain-HTTP request never goes through this proxy. If it names a saved key
/// in a header or its target, say why the key can't be filled in there, instead
/// of the general refusal of such requests.
pub(super) fn refuse_plain_http<B>(request: &Request<B>, state: &State) -> Option<Response<Body>> {
    let uri = request.uri();
    if uri.scheme_str() != Some("http") {
        return None;
    }
    let authority = uri.authority()?;
    let host = secret_rules::target::canonical_host(authority.host())
        .ok()
        .filter(|host| host.len() <= HOST_BYTES)?;
    let port = authority.port_u16().unwrap_or(80);
    let target = uri.path_and_query().map_or("/", |target| target.as_str());
    let named: Vec<_> = state
        .config
        .scanned_labels
        .iter()
        .filter(|label| named_in_head(target, request.headers(), label))
        .collect();
    let first = named.first()?;
    for label in &named {
        state.key_unfilled(label, &host, Cause::PlainHttp(port), false);
    }
    let body = scrubbed_refusal_body(state, Reason::HttpsOnly, first, &host).ok()?;
    Some(super::refusal(body))
}

/// Whether a header value or the request target names the key.
pub(super) fn named_in_head(target: &str, headers: &hyper::HeaderMap, label: &str) -> bool {
    super::audit::mentions(target.as_bytes(), label)
        || headers
            .values()
            .any(|value| super::audit::mentions(value.as_bytes(), label))
}

/// Calls `used` once, when the first bytes are written to the wrapped stream.
pub(super) struct OnFirstWrite<S, F> {
    inner: S,
    used: Option<F>,
}

impl<S, F> OnFirstWrite<S, F> {
    pub(super) fn new(inner: S, used: F) -> Self {
        Self {
            inner,
            used: Some(used),
        }
    }
}

impl<S: AsyncRead + Unpin, F: Unpin> AsyncRead for OnFirstWrite<S, F> {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(context, buffer)
    }
}

impl<S: AsyncWrite + Unpin, F: FnOnce() + Unpin> AsyncWrite for OnFirstWrite<S, F> {
    fn poll_write(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let written = Pin::new(&mut this.inner).poll_write(context, bytes);
        if matches!(written, Poll::Ready(Ok(1..))) {
            if let Some(used) = this.used.take() {
                used();
            }
        }
        written
    }

    fn poll_flush(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(context)
    }

    fn poll_shutdown(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(context)
    }
}
