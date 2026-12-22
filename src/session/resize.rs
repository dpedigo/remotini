//! Resize bookkeeping: debounce, clamp, one request in flight, retry until Display Control is ready.
//!
//! A request in flight is answered by the graphics reset or reactivation that changes the desktop
//! away from the size it had when the request went out (to the size asked for, or to one the server
//! chose), or by any reset when only the scale or monitor layout changes. A reset at the old size
//! (after sign-in, say) leaves it waiting. A request nobody answers is sent once more.
//!
//! This is pure state with explicit clocks so it can be unit tested; the session does the I/O.

use std::time::Duration;

use ironrdp::displaycontrol::pdu::MonitorLayoutEntry;
use tokio::time::Instant;

use super::MonitorSpec;
use super::layout::{self, MonitorPlan};

/// Quiet period after the last UI request before a resize is sent.
const DEBOUNCE: Duration = Duration::from_millis(300);
/// How often to retry while Display Control is not ready yet.
const RETRY: Duration = Duration::from_millis(500);
/// How long to keep retrying before concluding the server has no Display Control.
const RETRY_LIMIT: Duration = Duration::from_secs(10);
/// How long to wait for the server to reactivate after a request before sending another.
const IN_FLIGHT_TIMEOUT: Duration = Duration::from_secs(5);

/// A normalized single-monitor size (clamped to the protocol limits, even width, scale 100..=500).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Size {
    pub width: u32,
    pub height: u32,
    pub scale: u32,
}

impl Size {
    /// The nearest size and scale Display Control accepts.
    pub fn normalized(width: u32, height: u32, scale: u32) -> Self {
        let (width, height) = MonitorLayoutEntry::adjust_display_size(width, height);
        let scale = MonitorLayoutEntry::adjust_desktop_scale_factor(scale);
        Self {
            width,
            height,
            scale,
        }
    }
}

/// A normalized request for the server: one desktop size, or a complete monitor layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Request {
    Single(Size),
    Monitors(MonitorPlan),
}

impl Request {
    /// Normalizes a single-monitor size request.
    pub fn single(width: u32, height: u32, scale: u32) -> Self {
        Self::Single(Size::normalized(width, height, scale))
    }

    /// Normalizes a monitor list. An empty list is ignored; a layout that cannot be expressed is logged
    /// and dropped.
    pub fn monitors(specs: &[MonitorSpec]) -> Option<Self> {
        if specs.is_empty() {
            tracing::debug!("ignoring an empty monitor list");
            return None;
        }
        match layout::plan(specs) {
            Ok(plan) => Some(Self::Monitors(plan)),
            Err(error) => {
                tracing::warn!(%error, "ignoring an unusable monitor layout");
                None
            }
        }
    }

    fn scale(&self) -> u32 {
        match self {
            Self::Single(size) => size.scale,
            Self::Monitors(plan) => plan.scale(),
        }
    }

    /// The desktop size this request asks for.
    fn desktop(&self) -> (u32, u32) {
        match self {
            Self::Single(size) => (size.width, size.height),
            Self::Monitors(plan) => plan.desktop(),
        }
    }
}

/// A request sent and not answered yet.
#[derive(Debug)]
struct InFlight {
    request: Request,
    /// The desktop size when it was sent.
    from: (u32, u32),
    /// When to stop waiting for the answer.
    until: Instant,
}

impl InFlight {
    /// Whether a graphics reset or reactivation to `size` answers this request.
    fn answered_by(&self, size: (u32, u32)) -> bool {
        self.request.desktop() == self.from || size != self.from
    }
}

#[derive(Debug)]
pub(super) struct Resizer {
    wanted: Option<Request>,
    /// When to look at `wanted` next.
    due: Option<Instant>,
    /// Set after a request was sent, until the server answers it or the wait times out.
    in_flight: Option<InFlight>,
    /// The last request that went out; an identical request is not sent again.
    last_sent: Option<Request>,
    /// A request that timed out once and was sent again; it is not sent a third time.
    resent: Option<Request>,
    /// The scale factor the server is currently using (updated when a reactivation applies a request).
    applied_scale: u32,
    /// The monitor layout the server is currently using, if one was advertised or requested.
    applied_plan: Option<MonitorPlan>,
    /// When the current run of "Display Control not ready" retries began.
    retrying_since: Option<Instant>,
    /// The request the retries gave up on; sent once Display Control opens (servers often open it only
    /// after logon, long after the retries end).
    parked: Option<Request>,
}

impl Resizer {
    /// `initial_plan` is the layout advertised at connect time, if any.
    pub fn new(initial_scale: u32, initial_plan: Option<MonitorPlan>) -> Self {
        Self {
            wanted: None,
            due: None,
            in_flight: None,
            last_sent: None,
            resent: None,
            applied_scale: MonitorLayoutEntry::adjust_desktop_scale_factor(initial_scale),
            applied_plan: initial_plan,
            retrying_since: None,
            parked: None,
        }
    }

    /// The monitor layout the server is using, if the last applied request (or the connect) set one.
    pub fn applied_plan(&self) -> Option<&MonitorPlan> {
        self.applied_plan.as_ref()
    }

    /// Records the latest desired request; older unsent requests are replaced and any give-up is re-armed.
    pub fn request(&mut self, now: Instant, request: Request) {
        self.wanted = Some(request);
        self.due = Some(now + DEBOUNCE);
        self.retrying_since = None;
        self.parked = None;
    }

    /// Whether a request is waiting for Display Control to open.
    pub fn has_parked(&self) -> bool {
        self.parked.is_some()
    }

    /// Display Control opened after the retries gave up: send the parked request now (unless a newer
    /// request already replaced it).
    pub fn display_control_opened(&mut self, now: Instant) {
        if let Some(request) = self.parked.take() {
            self.wanted.get_or_insert(request);
            self.due = Some(now);
        }
    }

    /// The next time [`Self::take_due`] should be called.
    pub fn deadline(&self) -> Option<Instant> {
        self.due
    }

    /// Returns the request to send now, if one is due and worth sending.
    ///
    /// The caller must either send it and call [`Self::sent`], or hand it back with [`Self::retry_later`].
    pub fn take_due(&mut self, now: Instant, current: (u32, u32)) -> Option<Request> {
        if self.due.is_none_or(|due| due > now) {
            return None;
        }
        self.due = None;
        if let Some(in_flight) = &self.in_flight {
            if in_flight.until > now {
                // Wait for the answer (or the timeout) before sending the merged latest request.
                self.due = Some(in_flight.until);
                return None;
            }
            let in_flight = self.in_flight.take().expect("checked above");
            if self.resent.as_ref() == Some(&in_flight.request) {
                tracing::debug!("resize was not answered again; allowing a new one");
            } else {
                tracing::debug!("resize was not answered in time; sending it again");
                self.last_sent = None;
                self.wanted.get_or_insert(in_flight.request.clone());
                self.resent = Some(in_flight.request);
            }
        }
        let request = self.wanted.take()?;
        let same_as_current = match &request {
            Request::Single(size) => {
                (size.width, size.height) == current
                    && size.scale == self.applied_scale
                    && self.applied_plan.is_none()
            }
            Request::Monitors(plan) => self.applied_plan.as_ref() == Some(plan),
        };
        (!same_as_current && self.last_sent.as_ref() != Some(&request)).then_some(request)
    }

    /// Display Control is not ready; keep the request and try again shortly (a newer request wins).
    ///
    /// Returns false when the retry limit is reached; the request is then parked until Display
    /// Control opens ([`Self::display_control_opened`]) or the UI asks for another layout.
    pub fn retry_later(&mut self, now: Instant, request: Request) -> bool {
        let since = *self.retrying_since.get_or_insert(now);
        if now.saturating_duration_since(since) >= RETRY_LIMIT {
            self.retrying_since = None;
            self.parked = Some(request);
            return false;
        }
        self.wanted.get_or_insert(request);
        self.due = Some(now + RETRY);
        true
    }

    /// The request went out, with the desktop at `current`; hold further requests until the
    /// server answers.
    pub fn sent(&mut self, now: Instant, request: Request, current: (u32, u32)) {
        self.last_sent = Some(request.clone());
        let until = now + IN_FLIGHT_TIMEOUT;
        self.in_flight = Some(InFlight {
            request,
            from: current,
            until,
        });
        // Looked at again when the wait ends, to send the request once more if it is unanswered.
        self.due = Some(until);
        self.retrying_since = None;
    }

    /// The server reset graphics or finished a reactivation, leaving the desktop at `size`; send
    /// any request that arrived meanwhile.
    pub fn reactivated(&mut self, now: Instant, size: (u32, u32)) {
        match self.in_flight.take() {
            Some(in_flight) if in_flight.answered_by(size) => {
                self.applied_scale = in_flight.request.scale();
                self.applied_plan = match &in_flight.request {
                    Request::Single(_) => None,
                    Request::Monitors(plan) => Some(plan.clone()),
                };
                self.resent = None;
            }
            Some(in_flight) => {
                tracing::debug!(
                    ?size,
                    "the desktop was reset at its old size; still waiting for the resize"
                );
                self.in_flight = Some(in_flight);
            }
            None => {}
        }
        if self.wanted.is_some() {
            self.due = Some(now + DEBOUNCE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(request: &Request) -> Size {
        match request {
            Request::Single(size) => *size,
            Request::Monitors(_) => panic!("expected a single-monitor request"),
        }
    }

    fn spec(x: i32, width: u32) -> MonitorSpec {
        MonitorSpec {
            x,
            y: 0,
            width,
            height: 1080,
            scale: 100,
        }
    }

    fn monitors(widths: &[u32]) -> Request {
        let mut x = 0;
        let specs: Vec<_> = widths
            .iter()
            .map(|&width| {
                let spec = spec(x, width);
                x += i32::try_from(width).unwrap();
                spec
            })
            .collect();
        Request::monitors(&specs).unwrap()
    }

    fn resizer() -> Resizer {
        Resizer::new(100, None)
    }

    #[test]
    fn debounces_and_merges() {
        let t0 = Instant::now();
        let mut r = resizer();
        r.request(t0, Request::single(1000, 700, 100));
        r.request(
            t0 + Duration::from_millis(100),
            Request::single(1001, 701, 100),
        );
        assert_eq!(
            r.take_due(t0 + Duration::from_millis(350), (800, 600)),
            None
        );
        let req = r
            .take_due(t0 + Duration::from_millis(450), (800, 600))
            .unwrap();
        let req = size(&req);
        assert_eq!((req.width, req.height), (1000, 701));
    }

    #[test]
    fn skips_current_size_and_clamps() {
        let t0 = Instant::now();
        let mut r = resizer();
        r.request(t0, Request::single(800, 600, 100));
        assert_eq!(r.take_due(t0 + DEBOUNCE, (800, 600)), None);
        r.request(t0, Request::single(10, 99_999, 900));
        let req = r.take_due(t0 + DEBOUNCE, (800, 600)).unwrap();
        assert_eq!(
            req,
            Request::Single(Size {
                width: 200,
                height: 8192,
                scale: 500
            })
        );
    }

    #[test]
    fn one_in_flight_until_reactivated() {
        let t0 = Instant::now();
        let mut r = resizer();
        r.request(t0, Request::single(1000, 700, 100));
        let t1 = t0 + DEBOUNCE;
        let first = r.take_due(t1, (800, 600)).unwrap();
        r.sent(t1, first, (800, 600));
        r.request(t1, Request::single(1200, 800, 100));
        assert_eq!(r.take_due(t1 + DEBOUNCE, (800, 600)), None);
        assert_eq!(r.deadline(), Some(t1 + IN_FLIGHT_TIMEOUT));
        r.reactivated(t1 + Duration::from_secs(1), (1000, 700));
        let t2 = t1 + Duration::from_secs(2);
        assert_eq!(size(&r.take_due(t2, (1000, 700)).unwrap()).width, 1200);
    }

    #[test]
    fn an_unanswered_request_is_sent_once_more() {
        let t0 = Instant::now();
        let mut r = resizer();
        r.request(t0, Request::single(1000, 700, 100));
        let t1 = t0 + DEBOUNCE;
        let first = r.take_due(t1, (800, 600)).unwrap();
        r.sent(t1, first.clone(), (800, 600));
        // The server never answered: the request goes out again when the wait ends.
        let t2 = t1 + IN_FLIGHT_TIMEOUT;
        assert_eq!(r.deadline(), Some(t2));
        assert_eq!(r.take_due(t2, (800, 600)), Some(first.clone()));
        r.sent(t2, first, (800, 600));
        // Unanswered again: not a third time, and the same size from the UI is not sent either.
        let t3 = t2 + IN_FLIGHT_TIMEOUT;
        assert_eq!(r.take_due(t3, (800, 600)), None);
        r.request(t3, Request::single(1000, 700, 100));
        assert_eq!(r.take_due(t3 + DEBOUNCE, (800, 600)), None);
        // A different size is.
        r.request(t3, Request::single(900, 700, 100));
        assert_eq!(
            size(&r.take_due(t3 + DEBOUNCE, (800, 600)).unwrap()).width,
            900
        );
    }

    #[test]
    fn a_reset_at_the_old_size_does_not_answer_a_resize() {
        let t0 = Instant::now();
        let mut r = resizer();
        r.request(t0, Request::single(1000, 700, 100));
        let t1 = t0 + DEBOUNCE;
        let first = r.take_due(t1, (800, 600)).unwrap();
        r.sent(t1, first, (800, 600));
        r.request(t1, Request::single(1200, 800, 100));
        // A reset unrelated to the request (after sign-in, say): still waiting.
        r.reactivated(t1 + Duration::from_millis(100), (800, 600));
        assert_eq!(r.take_due(t1 + Duration::from_secs(1), (800, 600)), None);
        // The real answer lets the next request go.
        r.reactivated(t1 + Duration::from_secs(2), (1000, 700));
        let t2 = t1 + Duration::from_secs(3);
        assert_eq!(size(&r.take_due(t2, (1000, 700)).unwrap()).width, 1200);
    }

    #[test]
    fn a_size_the_server_chose_answers_a_resize() {
        let t0 = Instant::now();
        let mut r = resizer();
        r.request(t0, Request::single(1000, 700, 100));
        let t1 = t0 + DEBOUNCE;
        let first = r.take_due(t1, (800, 600)).unwrap();
        r.sent(t1, first, (800, 600));
        r.reactivated(t1 + Duration::from_millis(100), (1024, 768));
        // Answered: nothing is sent again when the wait would have ended, nor for the same size.
        assert_eq!(r.take_due(t1 + IN_FLIGHT_TIMEOUT, (1024, 768)), None);
        r.request(t1 + IN_FLIGHT_TIMEOUT, Request::single(1000, 700, 100));
        assert_eq!(
            r.take_due(t1 + IN_FLIGHT_TIMEOUT + DEBOUNCE, (1024, 768)),
            None
        );
    }

    #[test]
    fn scale_applies_only_after_reactivation() {
        let t0 = Instant::now();
        let mut r = resizer();
        r.request(t0, Request::single(800, 600, 200));
        let t1 = t0 + DEBOUNCE;
        let req = r.take_due(t1, (800, 600)).unwrap();
        assert_eq!(size(&req).scale, 200, "same size, new scale is still sent");
        r.sent(t1, req, (800, 600));
        r.reactivated(t1, (800, 600));
        r.request(t1, Request::single(800, 600, 200));
        assert_eq!(r.take_due(t1 + DEBOUNCE, (800, 600)), None);
    }

    #[test]
    fn parked_request_is_sent_when_display_control_opens() {
        let start = Instant::now();
        let mut resizer = resizer();
        resizer.request(start, Request::single(1920, 1080, 100));
        let mut now = start + DEBOUNCE;
        let mut request = resizer.take_due(now, (1280, 720)).expect("due");
        while resizer.retry_later(now, request.clone()) {
            now += RETRY;
            request = resizer.take_due(now, (1280, 720)).expect("retry due");
        }
        assert!(resizer.has_parked());
        assert_eq!(resizer.deadline(), None);

        let later = now + Duration::from_secs(30);
        resizer.display_control_opened(later);
        assert!(!resizer.has_parked());
        let sent = resizer
            .take_due(later, (1280, 720))
            .expect("parked request is due");
        let sent = size(&sent);
        assert_eq!((sent.width, sent.height), (1920, 1080));
    }

    #[test]
    fn retries_then_gives_up_and_rearms() {
        let t0 = Instant::now();
        let mut r = resizer();
        r.request(t0, Request::single(1000, 700, 100));
        let mut now = t0 + DEBOUNCE;
        let req = r.take_due(now, (800, 600)).unwrap();
        assert!(r.retry_later(now, req.clone()));
        assert_eq!(r.deadline(), Some(now + RETRY));
        now += RETRY;
        assert_eq!(r.take_due(now, (800, 600)), Some(req.clone()));
        assert!(r.retry_later(now, req));
        now += RETRY_LIMIT;
        let req = r.take_due(now, (800, 600)).unwrap();
        assert!(!r.retry_later(now, req), "gave up");
        assert_eq!(r.deadline(), None);
        r.request(now, Request::single(1000, 700, 100));
        assert!(r.take_due(now + DEBOUNCE, (800, 600)).is_some());
    }

    #[test]
    fn monitors_debounce_and_merge_newest() {
        let t0 = Instant::now();
        let mut r = resizer();
        r.request(t0, monitors(&[1920, 1920]));
        r.request(
            t0 + Duration::from_millis(100),
            monitors(&[1280, 1920, 800]),
        );
        assert_eq!(
            r.take_due(t0 + Duration::from_millis(350), (800, 600)),
            None
        );
        let req = r
            .take_due(t0 + Duration::from_millis(450), (800, 600))
            .unwrap();
        assert_eq!(req, monitors(&[1280, 1920, 800]));
    }

    #[test]
    fn monitors_dedupe_against_last_sent_and_applied() {
        let t0 = Instant::now();
        let mut r = Resizer::new(100, Some(layout::plan(&[spec(0, 1920)]).unwrap()));
        // Same as what was advertised at connect: nothing to send.
        r.request(t0, monitors(&[1920]));
        assert_eq!(r.take_due(t0 + DEBOUNCE, (1920, 1080)), None);

        r.request(t0, monitors(&[1920, 1920]));
        let t1 = t0 + DEBOUNCE;
        let first = r.take_due(t1, (1920, 1080)).unwrap();
        r.sent(t1, first.clone(), (1920, 1080));
        // Unanswered twice, then the identical layout again: not resent.
        let resend = t1 + IN_FLIGHT_TIMEOUT;
        assert_eq!(r.take_due(resend, (1920, 1080)), Some(first.clone()));
        r.sent(resend, first, (1920, 1080));
        let t2 = resend + IN_FLIGHT_TIMEOUT + DEBOUNCE;
        r.request(t2 - DEBOUNCE, monitors(&[1920, 1920]));
        assert_eq!(r.take_due(t2, (1920, 1080)), None);
        // Same overall size but a different arrangement is sent.
        r.request(t2, monitors(&[1280, 2560]));
        assert!(r.take_due(t2 + DEBOUNCE, (1920, 1080)).is_some());
    }

    #[test]
    fn monitors_one_in_flight_until_reactivated() {
        let t0 = Instant::now();
        let mut r = resizer();
        r.request(t0, monitors(&[1920, 1920]));
        let t1 = t0 + DEBOUNCE;
        let first = r.take_due(t1, (1920, 1080)).unwrap();
        r.sent(t1, first.clone(), (1920, 1080));
        r.request(t1, monitors(&[1920, 1280]));
        assert_eq!(r.take_due(t1 + DEBOUNCE, (1920, 1080)), None);
        assert_eq!(r.deadline(), Some(t1 + IN_FLIGHT_TIMEOUT));
        assert_eq!(r.applied_plan(), None);
        r.reactivated(t1 + Duration::from_secs(1), (3840, 1080));
        let Request::Monitors(applied) = first else {
            panic!("expected monitors");
        };
        assert_eq!(r.applied_plan(), Some(&applied));
        let t2 = t1 + Duration::from_secs(2);
        assert_eq!(
            r.take_due(t2, (3840, 1080)).unwrap(),
            monitors(&[1920, 1280])
        );
    }

    #[test]
    fn single_request_replaces_the_applied_layout() {
        let t0 = Instant::now();
        let mut r = Resizer::new(
            100,
            Some(layout::plan(&[spec(0, 1920), spec(1920, 1920)]).unwrap()),
        );
        // Same total size as the current desktop, but the layout was multi-monitor: still sent.
        r.request(t0, Request::single(3840, 1080, 100));
        let req = r.take_due(t0 + DEBOUNCE, (3840, 1080)).unwrap();
        r.sent(t0 + DEBOUNCE, req, (3840, 1080));
        r.reactivated(t0 + DEBOUNCE, (3840, 1080));
        assert_eq!(r.applied_plan(), None);
    }

    #[test]
    fn empty_or_invalid_monitor_lists_are_ignored() {
        assert_eq!(Request::monitors(&[]), None);
        assert_eq!(Request::monitors(&[spec(0, 100)]), None);
    }
}
