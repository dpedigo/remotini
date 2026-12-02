//! Recovering from graphics pipeline failures: which failures count, and when to give up on the
//! pipeline for classic graphics.
//!
//! The pipeline fails in two ways. A protocol error inside IronRDP's pipeline client ends
//! `ActiveStage::process`; [`raised_by_graphics_pipeline`] recognises it by where the error was
//! raised. An update that fails to decode is dropped by the client, which leaves part of the
//! picture stale; [`DecodeDrops`] watches the client's count. Either becomes [`GraphicsFailed`],
//! and `run_session` connects again at once: a new connection starts with fresh decoders and a
//! new H.264 keyframe. [`GraphicsHealth`] decides when that is not enough and the session switches
//! to classic graphics.

use std::collections::VecDeque;
use std::fmt;
use std::time::Duration;

use tokio::time::Instant;

/// The graphics pipeline failed. Sits in the error chain of the session that ended because of it.
#[derive(Debug)]
pub(in crate::session) struct GraphicsFailed(pub String);

impl fmt::Display for GraphicsFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "The graphics pipeline failed: {}", self.0)
    }
}

impl std::error::Error for GraphicsFailed {}

pub(in crate::session) fn is_graphics_failure(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<GraphicsFailed>())
}

/// Whether `error` was raised inside IronRDP's graphics pipeline client (`ironrdp-egfx`).
///
/// IronRDP errors record the source location they were created at, and every error of the
/// pipeline client, including its decoding errors, is created in that crate.
pub(in crate::session) fn raised_by_graphics_pipeline(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        let location = if let Some(error) = cause.downcast_ref::<ironrdp::pdu::PduError>() {
            error.location()
        } else if let Some(error) = cause.downcast_ref::<ironrdp::core::DecodeError>() {
            error.location()
        } else {
            return false;
        };
        location.file().contains("ironrdp-egfx")
    })
}

/// A second failure this soon after the previous one switches to classic graphics.
const FALLBACK_WINDOW: Duration = Duration::from_secs(10 * 60);

/// What to do after the graphics pipeline failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::session) enum Recovery {
    /// Connect again with the pipeline.
    Refresh,
    /// Connect again with classic graphics, for the rest of the session.
    FallBack,
}

/// The session's record of pipeline failures.
#[derive(Debug, Default)]
pub(in crate::session) struct GraphicsHealth {
    last_failure: Option<Instant>,
}

impl GraphicsHealth {
    /// Records a failure at `now`. The first one, or one long after the previous, gets a new
    /// connection with the pipeline; a repeat within [`FALLBACK_WINDOW`] gets classic graphics.
    pub(in crate::session) fn on_failure(&mut self, now: Instant) -> Recovery {
        let repeated = self
            .last_failure
            .is_some_and(|last| now.saturating_duration_since(last) < FALLBACK_WINDOW);
        self.last_failure = Some(now);
        if repeated {
            Recovery::FallBack
        } else {
            Recovery::Refresh
        }
    }
}

/// How far back dropped updates are counted.
const DROP_WINDOW: Duration = Duration::from_secs(5);
/// Dropped updates within [`DROP_WINDOW`] that make the pipeline count as failed.
const DROP_LIMIT: usize = 10;
/// The least time between two redraw requests for dropped updates.
const REDRAW_INTERVAL: Duration = Duration::from_secs(5);

/// What to do about updates the pipeline could not decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::session) enum DropVerdict {
    Ignore,
    /// A few were dropped: ask the server to repaint, which replaces the stale areas.
    Redraw,
    /// Too many in a short time: the pipeline counts as failed.
    Failed,
}

/// Watches the pipeline client's count of updates it dropped because they did not decode.
#[derive(Debug, Default)]
pub(in crate::session) struct DecodeDrops {
    /// The client's count when last observed.
    seen: u64,
    /// When each recent drop was noticed, oldest first, at most [`DROP_LIMIT`].
    recent: VecDeque<Instant>,
    last_redraw: Option<Instant>,
}

impl DecodeDrops {
    /// Notes the client's current count of dropped updates.
    pub(in crate::session) fn observe(&mut self, total: u64, now: Instant) -> DropVerdict {
        let new = total.saturating_sub(self.seen);
        self.seen = total;
        if new == 0 {
            return DropVerdict::Ignore;
        }
        let new = usize::try_from(new).unwrap_or(usize::MAX).min(DROP_LIMIT);
        self.recent.extend(std::iter::repeat_n(now, new));
        while self.recent.len() > DROP_LIMIT {
            self.recent.pop_front();
        }
        while self
            .recent
            .front()
            .is_some_and(|&at| now.saturating_duration_since(at) > DROP_WINDOW)
        {
            self.recent.pop_front();
        }
        if self.recent.len() >= DROP_LIMIT {
            return DropVerdict::Failed;
        }
        if self
            .last_redraw
            .is_some_and(|at| now.saturating_duration_since(at) < REDRAW_INTERVAL)
        {
            return DropVerdict::Ignore;
        }
        self.last_redraw = Some(now);
        DropVerdict::Redraw
    }
}

#[cfg(test)]
mod tests {
    use ironrdp::dvc::DvcProcessor as _;
    use ironrdp_egfx::client::{GraphicsPipelineClient, GraphicsPipelineHandler};

    use super::*;

    struct NoHandler;
    impl GraphicsPipelineHandler for NoHandler {}

    /// A real error from IronRDP's pipeline client, as `ActiveStage::process` reports it.
    fn pipeline_error() -> anyhow::Error {
        let mut client = GraphicsPipelineClient::new(Box::new(NoHandler), None);
        // Not a ZGFX segment: the first byte must be a segmented or single-segment descriptor.
        let Err(error) = client.process(1, &[0x00, 0x01, 0x02]) else {
            panic!("the pipeline client accepted malformed data");
        };
        let error =
            <ironrdp::session::SessionError as ironrdp::session::SessionErrorExt>::pdu(error);
        anyhow::Error::new(error).context("Processing data from the server failed")
    }

    #[test]
    fn recognises_pipeline_errors_by_where_they_were_raised() {
        assert!(raised_by_graphics_pipeline(&pipeline_error()));
        let elsewhere = ironrdp::pdu::pdu_other_err!("not the pipeline");
        let elsewhere =
            <ironrdp::session::SessionError as ironrdp::session::SessionErrorExt>::pdu(elsewhere);
        assert!(!raised_by_graphics_pipeline(&anyhow::Error::new(elsewhere)));
        assert!(!raised_by_graphics_pipeline(&anyhow::anyhow!("other")));
    }

    #[test]
    fn a_failure_is_not_a_network_drop() {
        let error = anyhow::Error::new(GraphicsFailed("test".into()));
        assert!(is_graphics_failure(&error));
        assert!(!crate::session::reconnect::is_network_drop(&error));
        assert!(!is_graphics_failure(&pipeline_error()));
    }

    #[test]
    fn a_repeat_within_the_window_falls_back() {
        let t0 = Instant::now();
        let mut health = GraphicsHealth::default();
        assert_eq!(health.on_failure(t0), Recovery::Refresh);
        assert_eq!(
            health.on_failure(t0 + FALLBACK_WINDOW + Duration::from_secs(1)),
            Recovery::Refresh,
            "long after the previous failure"
        );
        assert_eq!(
            health.on_failure(t0 + FALLBACK_WINDOW + Duration::from_secs(60)),
            Recovery::FallBack
        );
    }

    #[test]
    fn a_few_drops_ask_for_a_redraw_at_most_every_interval() {
        let t0 = Instant::now();
        let mut drops = DecodeDrops::default();
        assert_eq!(drops.observe(0, t0), DropVerdict::Ignore);
        assert_eq!(drops.observe(1, t0), DropVerdict::Redraw);
        assert_eq!(drops.observe(1, t0), DropVerdict::Ignore, "no new drops");
        assert_eq!(
            drops.observe(2, t0 + Duration::from_secs(1)),
            DropVerdict::Ignore,
            "redrawn recently"
        );
        assert_eq!(
            drops.observe(3, t0 + REDRAW_INTERVAL + Duration::from_secs(1)),
            DropVerdict::Redraw
        );
    }

    #[test]
    fn many_drops_in_a_short_time_fail() {
        let t0 = Instant::now();
        let mut drops = DecodeDrops::default();
        for n in 1..DROP_LIMIT as u64 {
            assert_ne!(
                drops.observe(n, t0 + Duration::from_millis(n * 33)),
                DropVerdict::Failed
            );
        }
        assert_eq!(
            drops.observe(DROP_LIMIT as u64, t0 + Duration::from_millis(400)),
            DropVerdict::Failed
        );
        let mut burst = DecodeDrops::default();
        assert_eq!(
            burst.observe(500, t0),
            DropVerdict::Failed,
            "one large jump"
        );
    }

    #[test]
    fn drops_spread_out_never_fail() {
        let t0 = Instant::now();
        let mut drops = DecodeDrops::default();
        for n in 1..=100u64 {
            let verdict = drops.observe(n, t0 + DROP_WINDOW * u32::try_from(n).unwrap() / 2);
            assert_ne!(verdict, DropVerdict::Failed, "drop {n}");
        }
    }
}
