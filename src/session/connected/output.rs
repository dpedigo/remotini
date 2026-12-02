//! Suppress Output and redraws: whether the server sends graphics, and asking it to repaint.

use std::time::Duration;

use anyhow::Context as _;
use ironrdp::core::WriteBuf;
use ironrdp::pdu::geometry::InclusiveRectangle;
use ironrdp::pdu::rdp::headers::ShareDataPdu;
use ironrdp::pdu::rdp::suppress_output::SuppressOutputPdu;
use tokio::time::Instant;

use super::Session;
use crate::session::layout;

/// How long graphics may keep arriving after Suppress Output before it is sent again.
const SUPPRESS_GRACE: Duration = Duration::from_secs(3);

/// Suppress Output: whether the server sends graphics. Whether the UI wants it to is
/// [`Desired::hidden`](crate::session::reconnect::Desired::hidden).
#[derive(Debug, Clone, Copy)]
pub(super) struct OutputState {
    /// The server accepts Suppress Output PDUs (General Capability Set).
    supported: bool,
    /// The server accepts Refresh Rect PDUs (General Capability Set), the fallback for a redraw.
    refresh_rect: bool,
    /// When the server was last told to stop sending graphics; `None` while it is told to send.
    suppressed_at: Option<Instant>,
}

impl OutputState {
    pub(super) fn new(supported: bool, refresh_rect: bool) -> Self {
        if !supported {
            tracing::info!(
                "the server does not support Suppress Output; graphics keep flowing while hidden"
            );
        }
        Self {
            supported,
            refresh_rect,
            suppressed_at: None,
        }
    }

    /// Whether graphics arriving `now` mean the server ignored the last request to stop: still
    /// arriving [`SUPPRESS_GRACE`] after it. Updates already on the way when it was sent don't count.
    pub(super) fn ignored(&self, now: Instant) -> bool {
        self.suppressed_at
            .is_some_and(|at| now.duration_since(at) >= SUPPRESS_GRACE)
    }

    fn suppressed(&self) -> bool {
        self.suppressed_at.is_some()
    }

    /// The state to tell the server for `hidden`, if it differs from what it was last told.
    fn change(&self, hidden: bool) -> Option<bool> {
        let suppress = self.supported && hidden;
        (suppress != self.suppressed()).then_some(suppress)
    }
}

impl Session<'_> {
    /// Tells the server to stop or resume sending graphics if that changed. Resuming names the whole
    /// desktop, which the server then repaints.
    pub(super) async fn apply_output_state(&mut self) -> anyhow::Result<()> {
        let Some(suppress) = self.output.change(self.desired.hidden) else {
            return Ok(());
        };
        self.send_suppress_output(suppress).await?;
        if suppress {
            tracing::info!(
                "no window shows the desktop; asked the server to stop sending graphics"
            );
        } else {
            tracing::info!("a window shows the desktop again; asked the server to resume graphics");
        }
        Ok(())
    }

    /// Asks the server again to stop sending graphics, if it was asked before.
    ///
    /// Windows ignores Suppress Output sent right after a reconnect with the graphics pipeline,
    /// even once the pipeline finished negotiating, and keeps sending graphics until the desktop
    /// is shown. The same request sent a few seconds later works.
    pub(super) async fn repeat_suppress_output(&mut self) -> anyhow::Result<()> {
        if !self.output.suppressed() || self.closing.is_some() {
            return Ok(());
        }
        self.send_suppress_output(true).await?;
        tracing::info!(
            "graphics keep arriving while hidden; asked the server again to stop sending graphics"
        );
        Ok(())
    }

    /// Sends Suppress Output: stop sending graphics, or resume and repaint the whole desktop.
    async fn send_suppress_output(&mut self, suppress: bool) -> anyhow::Result<()> {
        let (width, height) = self.desktop.size;
        let desktop_rect = (!suppress).then(|| InclusiveRectangle {
            left: 0,
            top: 0,
            right: layout::saturating_u16(width.saturating_sub(1)),
            bottom: layout::saturating_u16(height.saturating_sub(1)),
        });
        let mut buf = WriteBuf::new();
        self.stage
            .encode_static(
                &mut buf,
                ShareDataPdu::SuppressOutput(SuppressOutputPdu { desktop_rect }),
            )
            .context("Encoding a Suppress Output PDU failed")?;
        self.write(buf.filled()).await?;
        self.output.suppressed_at = suppress.then(Instant::now);
        Ok(())
    }

    /// Asks the server to repaint the whole desktop: Suppress Output off and on, or Refresh Rect.
    /// Skipped while output is suppressed or the session is closing: resuming repaints anyway, and
    /// IronRDP's toggle ends by resuming.
    pub(super) async fn request_full_redraw(&mut self) -> anyhow::Result<()> {
        if self.output.suppressed() || self.closing.is_some() {
            return Ok(());
        }
        let (width, height) = self.desktop.size;
        let frames = self
            .stage
            .request_full_redraw(
                layout::saturating_u16(width),
                layout::saturating_u16(height),
                self.output.refresh_rect,
                self.output.supported,
            )
            .context("Encoding a redraw request failed")?;
        if frames.is_empty() {
            tracing::debug!("the server supports neither Suppress Output nor Refresh Rect");
        }
        for frame in frames {
            self.write(&frame).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_state_changes_only_when_supported_and_different() {
        let mut output = OutputState::new(true, true);
        assert_eq!(output.change(false), None, "starts visible and sending");
        assert_eq!(output.change(true), Some(true));
        output.suppressed_at = Some(Instant::now());
        assert_eq!(output.change(true), None);
        assert_eq!(output.change(false), Some(false));

        assert_eq!(OutputState::new(false, false).change(true), None);
    }

    #[test]
    fn graphics_after_the_grace_mean_suppress_output_was_ignored() {
        let start = Instant::now();
        let mut output = OutputState::new(true, true);
        assert!(!output.ignored(start + SUPPRESS_GRACE), "not suppressed");
        output.suppressed_at = Some(start);
        assert!(
            !output.ignored(start + Duration::from_millis(500)),
            "still in flight"
        );
        assert!(output.ignored(start + SUPPRESS_GRACE));
    }
}
