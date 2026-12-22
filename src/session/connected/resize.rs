//! Sending the desktop layouts the UI asked for to the server over Display Control. When each one is
//! due is up to [`Resizer`](crate::session::resize::Resizer).

use tokio::time::Instant;

use super::Session;
use crate::session::resize::Request;

impl Session<'_> {
    /// Sends the resize that is due, if any.
    pub(super) async fn service_resize(&mut self) -> anyhow::Result<()> {
        let now = Instant::now();
        let Some(request) = self.resizer.take_due(now, self.desktop.size) else {
            return Ok(());
        };
        match self.stage.display_control_ready() {
            None => tracing::debug!(
                "dynamic resize unavailable (no Display Control channel); dropping request"
            ),
            Some(false) => self.retry_resize(now, request),
            Some(true) => {
                let prepared = match &request {
                    Request::Single(size) => {
                        self.stage
                            .prepare_resize(size.width, size.height, Some(size.scale), None)
                    }
                    Request::Monitors(plan) => self
                        .stage
                        .prepare_monitor_layout(plan.display_control_layout()),
                };
                match prepared {
                    Some(Ok(batch)) => {
                        tracing::debug!(?request, "requesting a new desktop layout");
                        let channel_id = batch.channel_id();
                        if self.send_dvc(channel_id, batch.into_messages()).await? {
                            self.resizer.sent(now, request, self.desktop.size);
                        }
                    }
                    Some(Err(error)) => {
                        tracing::warn!(%error, "could not encode the resize request; dropping it");
                    }
                    None => self.retry_resize(now, request),
                }
            }
        }
        Ok(())
    }

    fn retry_resize(&mut self, now: Instant, request: Request) {
        if self.resizer.retry_later(now, request) {
            tracing::debug!("Display Control not ready yet; will retry the resize");
        } else {
            tracing::info!("Display Control is not open; the resize waits until it opens");
        }
    }
}
